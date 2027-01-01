use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use clap::Parser;
use g3_core::{
    device_id_matches_firmware, discover_devices, probe_device, FirmwareFormat, FirmwareImage,
    FlashOptions, G3Flasher, HidApiTransport, HidDeviceInfo, ProbeResult,
};
use serde::Serialize;

/// Native Apple Silicon CLI for probing Godox G3 V2.0 flashes (iT32 / iT30 Pro)
/// and validating firmware `.bin` files.
#[derive(Debug, Parser)]
#[command(
    name = "g3-cli",
    version,
    about = "Read-only probe & firmware validator for Godox G3 V2.0 USB HID flashes (iT32 / iT30 Pro)"
)]
struct Cli {
    /// Discover connected Godox G3 HID devices and perform a read-only 0xA0 handshake.
    #[arg(long)]
    probe: bool,

    /// Validate a firmware `.bin` file (size <= 1 MiB, V2.0 footer magic, MD5 checksum).
    #[arg(long, value_name = "FILE")]
    validate: Option<PathBuf>,

    /// Perform a safe dry run (live A0 probe + model match + block framing, zero flash writes).
    #[arg(long, value_name = "FILE")]
    dry_run: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    json: bool,

    /// Print verbose raw protocol logs (TX/RX trace).
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Debug, Serialize)]
struct ProbedDeviceReport {
    device: HidDeviceInfo,
    probe: Option<ProbeResult>,
    error: Option<String>,
}

fn run_probe(verbose: bool) -> Result<Vec<ProbedDeviceReport>, String> {
    let devices = discover_devices().map_err(|e| e.to_string())?;
    let mut reports = Vec::with_capacity(devices.len());

    for dev in devices {
        match HidApiTransport::open_path(&dev.path) {
            Ok(mut transport) => {
                let mut log = |line: &str| {
                    if verbose {
                        eprintln!("  [proto] {line}");
                    }
                };
                // 3 rounds (2 + 1 + 1 = 4 A0 probes max) handles both immediate V2.0
                // and 3-report pipelined bootloaders (iT32).
                match probe_device(&mut transport, 480, 3, &mut log) {
                    Ok(res) => reports.push(ProbedDeviceReport {
                        device: dev,
                        probe: Some(res),
                        error: None,
                    }),
                    Err(e) => reports.push(ProbedDeviceReport {
                        device: dev,
                        probe: None,
                        error: Some(e.to_string()),
                    }),
                }
            }
            Err(e) => reports.push(ProbedDeviceReport {
                device: dev,
                probe: None,
                error: Some(e.to_string()),
            }),
        }
    }

    Ok(reports)
}

fn print_firmware_human(fw: &FirmwareImage) {
    let s = &fw.summary;
    println!("Firmware Validation: OK");
    println!("  File:          {}", s.filename);
    println!(
        "  Format:        {}",
        match s.format {
            FirmwareFormat::V2Container => "Godox G3 V2.0 Container (AA55669977882233)",
            FirmwareFormat::RawBin => "Godox G3 Raw Binary",
        }
    );
    println!("  File size:     {} bytes", s.file_size);
    println!(
        "  Payload size:  {} bytes ({} × 1 KiB blocks)",
        s.payload_size, s.block_count
    );
    if s.footer_size > 0 {
        println!("  Footer size:   {} bytes", s.footer_size);
    }
    if let Some(ref name) = s.embedded_name {
        println!("  Embedded name: {}", name);
    }
    println!("  Model hint:    {}", s.model_hint);
    println!(
        "  Payload MD5:   {} ({})",
        s.md5_hex,
        if s.md5_verified {
            "VERIFIED against container footer"
        } else {
            "computed from raw binary"
        }
    );
    if let (Some(sp), Some(reset)) = (s.arm_vector.initial_sp, s.arm_vector.reset_handler) {
        println!(
            "  ARM Vector:    {} (SP=0x{:08X}, Reset=0x{:08X})",
            if s.arm_vector.valid { "valid" } else { "non-standard" },
            sp,
            reset
        );
    }
    for warn in &s.warnings {
        println!("  Warning:       {}", warn);
    }
}

fn print_probe_human(reports: &[ProbedDeviceReport]) {
    if reports.is_empty() {
        println!("No Godox G3 HID devices found.");
        println!("  Hint: Power off the flash, hold its upgrade button, and plug in USB-C.");
        return;
    }

    println!("Discovered {} Godox G3 HID device(s):", reports.len());
    for (idx, r) in reports.iter().enumerate() {
        println!("\n[{}] {} (VID:PID {})", idx + 1, r.device.product, r.device.vid_pid_hex());
        println!(
            "  Manufacturer:  {}",
            if r.device.manufacturer.is_empty() {
                "<none>"
            } else {
                &r.device.manufacturer
            }
        );
        if !r.device.serial_number.is_empty() {
            println!("  Serial:        {}", r.device.serial_number);
        }
        println!("  HID Path:      {}", r.device.path);
        match (&r.probe, &r.error) {
            (Some(p), _) => {
                if p.is_v2 {
                    println!(
                        "  Protocol:      G3 V2.0 (0xA1 ACK) — Model ID: '{}'",
                        if p.device_id.is_empty() {
                            "<invalid>"
                        } else {
                            &p.device_id
                        }
                    );
                } else {
                    println!("  Protocol:      G3 Legacy (no 0xA1 response to 0xA0 probe)");
                }
            }
            (None, Some(err)) => {
                println!("  Probe error:   {}", err);
            }
            (None, None) => {}
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if !cli.probe && cli.validate.is_none() && cli.dry_run.is_none() {
        eprintln!("Nothing to do. Pass --probe, --validate <file.bin>, or --dry-run <file.bin>.");
        eprintln!("Run `g3-cli --help` for usage.");
        return ExitCode::from(2);
    }

    let mut validated_fw: Option<FirmwareImage> = None;
    let mut probed_devices: Option<Vec<ProbedDeviceReport>> = None;

    if let Some(ref path) = cli.validate {
        match FirmwareImage::from_file(path) {
            Ok(fw) => {
                if !cli.json {
                    print_firmware_human(&fw);
                }
                validated_fw = Some(fw);
            }
            Err(e) => {
                if cli.json {
                    let obj = serde_json::json!({ "valid": false, "error": e.to_string() });
                    println!("{}", serde_json::to_string_pretty(&obj).unwrap());
                } else {
                    eprintln!("Firmware Validation FAILED: {e}");
                }
                return ExitCode::FAILURE;
            }
        }
    }

    if cli.probe {
        if validated_fw.is_some() && !cli.json {
            println!();
        }
        match run_probe(cli.verbose) {
            Ok(reports) => {
                if !cli.json {
                    print_probe_human(&reports);
                }
                probed_devices = Some(reports);
            }
            Err(e) => {
                if cli.json {
                    let obj = serde_json::json!({ "error": e });
                    println!("{}", serde_json::to_string_pretty(&obj).unwrap());
                } else {
                    eprintln!("Probe FAILED: {e}");
                }
                return ExitCode::FAILURE;
            }
        }
    }

    // If both --probe and --validate were passed, report compatibility right away.
    if let (Some(ref fw), Some(ref reports)) = (&validated_fw, &probed_devices) {
        if !cli.json {
            for r in reports {
                if let Some(ref p) = r.probe {
                    if p.is_v2 && !p.device_id.is_empty() {
                        let matched = device_id_matches_firmware(&p.device_id, fw);
                        println!(
                            "\nCompatibility ({} <-> {}): {}",
                            p.device_id,
                            fw.summary.filename,
                            if matched { "MATCH" } else { "MISMATCH (blocked)" }
                        );
                    }
                }
            }
        }
    }

    if cli.json && cli.dry_run.is_none() {
        let out = serde_json::json!({
            "firmware": validated_fw.as_ref().map(|f| &f.summary),
            "devices": probed_devices,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return ExitCode::SUCCESS;
    }

    if let Some(ref path) = cli.dry_run {
        let fw = match FirmwareImage::from_file(path) {
            Ok(fw) => fw,
            Err(e) => {
                eprintln!("Firmware validation failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        let (dev, mut transport) = match HidApiTransport::open_first() {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("Failed to open Godox G3 HID device: {e}");
                return ExitCode::FAILURE;
            }
        };
        if !cli.json {
            println!("Running dry-run against {} ({})...", dev.product, dev.vid_pid_hex());
        }
        let cancel = AtomicBool::new(false);
        let opts = FlashOptions {
            dry_run: true,
            ..Default::default()
        };
        let res = G3Flasher::new(&mut transport).flash(
            &fw,
            &opts,
            &mut |p| {
                if !cli.json {
                    if let Some(line) = p.log_line {
                        if cli.verbose || p.stage != g3_core::FlashStage::Writing {
                            println!("  [{:?}] {}", p.stage, line);
                        }
                    }
                }
            },
            &cancel,
        );
        match res {
            Ok(summary) => {
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
                } else {
                    println!(
                        "Dry run succeeded for '{}' ({} blocks, {} bytes validated, 0 bytes written).",
                        summary.device_id, summary.blocks_total, summary.bytes_sent
                    );
                }
            }
            Err(e) => {
                eprintln!("Dry run failed: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    ExitCode::SUCCESS
}
