use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{G3Error, Result};
use crate::firmware::{device_id_matches_firmware, hex_lower, FirmwareImage};
use crate::hid::HidTransport;

/// 1-byte HID Report ID (`0x00`) + 64-byte HID payload.
pub const G3_REPORT_SIZE: usize = 65;

/// 1 KiB firmware transfer block (16 × 64-byte HID data reports).
pub const G3_BLOCK_SIZE: usize = 1024;

pub const G3_CMD_PREPARE: u8 = 0x00;
pub const G3_CMD_START: u8 = 0x02;
pub const G3_CMD_BLOCK_LEGACY: u8 = 0x04;
pub const G3_CMD_BLOCK_V2: u8 = 0x08;
pub const G3_CMD_PROBE: u8 = 0xA0;
pub const G3_RESP_PROBE_V2: u8 = 0xA1;

/// Result of an `A0` read-only device handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub is_v2: bool,
    pub device_id: String,
    pub raw_response_hex: Option<String>,
}

/// High-level flashing stage for progress UIs and event emitters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashStage {
    Probing,
    Erasing,
    Writing,
    Rebooting,
    Done,
    Error,
}

/// Incremental progress update emitted during flashing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashProgress {
    pub stage: FlashStage,
    pub block_current: usize,
    pub block_total: usize,
    pub bytes_confirmed: usize,
    pub bytes_total: usize,
    pub percent: f32,
    pub message: String,
    pub log_line: Option<String>,
}

/// Options controlling `G3Flasher::flash`.
#[derive(Debug, Clone, Default)]
pub struct FlashOptions {
    /// Expected model ID from prior discovery (aborts if hardware changed).
    pub expected_device_id: Option<String>,
    /// Bypass strict device ID <-> firmware model matching (dangerous; default false).
    pub force: bool,
    /// Perform live A0 probe, compatibility check, and full block framing without erasing/writing.
    pub dry_run: bool,
}

/// Summary returned after a completed flash (or dry run).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashSummary {
    pub device_id: String,
    pub v2_mode: bool,
    pub pipelined: bool,
    pub dry_run: bool,
    pub blocks_total: usize,
    pub bytes_sent: usize,
    pub bytes_confirmed: usize,
    pub elapsed_ms: u64,
}

/// Build a 65-byte Godox G3 HID command report:
/// `[0x00, 0xAA, 0x55, cmd, payload..., 0x00..., BE32(sum(frame[1..61]))]`.
pub fn build_g3_frame(cmd: u8, payload: &[u8]) -> Result<[u8; G3_REPORT_SIZE]> {
    if payload.len() > 57 {
        return Err(G3Error::Protocol(format!(
            "G3 command payload length {} exceeds maximum 57 bytes",
            payload.len()
        )));
    }
    let mut buf = [0u8; G3_REPORT_SIZE];
    buf[0] = 0x00;
    buf[1] = 0xAA;
    buf[2] = 0x55;
    buf[3] = cmd;
    buf[4..4 + payload.len()].copy_from_slice(payload);

    let csum: u32 = buf[1..61].iter().map(|&b| b as u32).sum();
    buf[61..65].copy_from_slice(&csum.to_be_bytes());
    Ok(buf)
}

/// Parse and verify a G3 HID response frame (supports both 64-byte raw and 65-byte ReportID-prefixed reports).
pub fn parse_g3_response(raw: &[u8]) -> Option<(u8, [u8; 57])> {
    let body: &[u8] = if raw.len() >= 65 && raw[0] == 0x00 && raw[1] == 0xAA && raw[2] == 0x55 {
        &raw[1..65]
    } else if raw.len() >= 64 && raw[0] == 0xAA && raw[1] == 0x55 {
        &raw[..64]
    } else {
        return None;
    };

    let expected: u32 = body[..60].iter().map(|&b| b as u32).sum();
    let actual = u32::from_be_bytes(body[60..64].try_into().ok()?);
    if actual != expected {
        return None;
    }

    let mut payload = [0u8; 57];
    payload.copy_from_slice(&body[3..60]);
    Some((body[2], payload))
}

/// Pad a trailing chunk (< 1024 bytes) with `0xFF` bytes to form a full 1 KiB block.
pub fn pad_g3_block(chunk: &[u8]) -> Result<[u8; G3_BLOCK_SIZE]> {
    if chunk.len() > G3_BLOCK_SIZE {
        return Err(G3Error::Protocol(format!(
            "Block length {} exceeds {} bytes",
            chunk.len(),
            G3_BLOCK_SIZE
        )));
    }
    let mut block = [0xFFu8; G3_BLOCK_SIZE];
    block[..chunk.len()].copy_from_slice(chunk);
    Ok(block)
}

/// Build the 65-byte block header report for a 1024-byte block.
pub fn build_g3_block_header(
    block_idx: u32,
    total_blocks: u32,
    block_1024: &[u8; G3_BLOCK_SIZE],
    v2_mode: bool,
) -> [u8; G3_REPORT_SIZE] {
    let blk_sum: u32 = block_1024.iter().map(|&b| b as u32).sum();
    if v2_mode {
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&block_idx.to_be_bytes());
        payload[4..8].copy_from_slice(&blk_sum.to_be_bytes());
        build_g3_frame(G3_CMD_BLOCK_V2, &payload).expect("8-byte payload fits")
    } else {
        let cmd = if total_blocks > 0xFF {
            G3_CMD_BLOCK_LEGACY | (((block_idx >> 4) as u8) & 0xF0)
        } else {
            G3_CMD_BLOCK_LEGACY
        };
        let mut payload = [0u8; 5];
        payload[0] = (block_idx & 0xFF) as u8;
        payload[1..5].copy_from_slice(&blk_sum.to_be_bytes());
        build_g3_frame(cmd, &payload).expect("5-byte payload fits")
    }
}

fn parse_device_id(payload: &[u8; 57]) -> Option<String> {
    let slice = &payload[..32];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    let s = std::str::from_utf8(&slice[..end]).ok()?;
    if s.chars().any(|c| c.is_control()) {
        return None;
    }
    let alnum_count = s.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    if alnum_count < 2 {
        return None;
    }
    Some(s.trim().to_string())
}

fn drain_stale_reports(transport: &mut dyn HidTransport, max_reads: usize) -> Result<()> {
    for _ in 0..max_reads {
        let raw = transport.read_report(5)?;
        if raw.is_empty() {
            return Ok(());
        }
    }
    Err(G3Error::Transport(
        "Unable to drain stale HID reports before probe; reconnect the flash".to_string(),
    ))
}

/// Perform a read-only `0xA0` handshake to identify whether a G3 device supports V2.0
/// and extract its hardware-reported model ID (e.g. `"iT32"`, `"iT30ProS"`).
pub fn probe_device(
    transport: &mut dyn HidTransport,
    timeout_ms: u64,
    retries: usize,
    log: &mut dyn FnMut(&str),
) -> Result<ProbeResult> {
    drain_stale_reports(transport, 16)?;

    let frame = build_g3_frame(G3_CMD_PROBE, &[])?;
    let rounds = retries.max(1);
    let per_round_ms = (timeout_ms / rounds as u64).max(80);

    for rnd in 0..rounds {
        let send_n = if rnd == 0 { 2 } else { 1 };
        for _ in 0..send_n {
            log("TX cmd=0xA0 (probe)");
            transport.write_report(&frame)?;
        }

        let deadline = Instant::now() + Duration::from_millis(per_round_ms);
        while Instant::now() < deadline {
            let rem_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(10, 80) as i32;
            let raw = transport.read_report(rem_ms)?;
            if raw.is_empty() {
                continue;
            }
            if let Some((cmd, payload)) = parse_g3_response(&raw) {
                if cmd == G3_RESP_PROBE_V2 {
                    let dev_id = parse_device_id(&payload).unwrap_or_default();
                    let raw_hex = hex_lower(&raw[..raw.len().min(65)]);
                    log(&format!(
                        "RX cmd=0xA1 (G3 V2.0) device_id='{}'",
                        if dev_id.is_empty() { "<invalid>" } else { &dev_id }
                    ));
                    return Ok(ProbeResult {
                        is_v2: true,
                        device_id: dev_id,
                        raw_response_hex: Some(raw_hex),
                    });
                }
            }
        }
    }

    log("RX timeout waiting for 0xA1; device did not respond to G3 V2.0 probe");
    Ok(ProbeResult {
        is_v2: false,
        device_id: String::new(),
        raw_response_hex: None,
    })
}

/// Pre-flash 4-round `0xA0` probe that flushes the 3-report delayed-response pipeline
/// present on certain G3 V2.0 bootloaders (such as iT32) before sending `cmd=0x00`.
pub fn probe_device_for_flash(
    transport: &mut dyn HidTransport,
    timeout_ms: u64,
    log: &mut dyn FnMut(&str),
) -> Result<ProbeResult> {
    drain_stale_reports(transport, 16)?;

    let frame = build_g3_frame(G3_CMD_PROBE, &[])?;
    let budget_ms = timeout_ms.max(80);
    let per_round_ms = (budget_ms / 4).max(20);

    let mut saw_v2 = false;
    let mut invalid_id = false;
    let mut last_id = String::new();
    let mut last_hex = None;

    for round in 0..4 {
        log(&format!("TX cmd=0xA0 (pre-flash sync {}/4)", round + 1));
        transport.write_report(&frame)?;

        let deadline = Instant::now() + Duration::from_millis(per_round_ms);
        while Instant::now() < deadline {
            let raw = transport.read_report(20)?;
            if raw.is_empty() {
                continue;
            }
            let Some((cmd, payload)) = parse_g3_response(&raw) else {
                continue;
            };
            if cmd != G3_RESP_PROBE_V2 {
                continue;
            }
            saw_v2 = true;
            last_hex = Some(hex_lower(&raw[..raw.len().min(65)]));
            match parse_device_id(&payload) {
                Some(dev_id) => {
                    if !last_id.is_empty() && !dev_id.eq_ignore_ascii_case(&last_id) {
                        return Err(G3Error::Protocol(format!(
                            "Inconsistent device ID across handshake rounds ('{}' vs '{}'); aborted before erase",
                            last_id, dev_id
                        )));
                    }
                    log(&format!("RX cmd=0xA1 device_id='{}'", dev_id));
                    last_id = dev_id;
                }
                None => {
                    invalid_id = true;
                }
            }
            break;
        }
    }

    Ok(ProbeResult {
        is_v2: saw_v2,
        device_id: if invalid_id { String::new() } else { last_id },
        raw_response_hex: last_hex,
    })
}

/// Tracks the per-session block ACK convention (G3 ACK parsing fix).
///
/// Real G3 V2.0 bootloaders reply to `cmd=0x08` blocks with either:
/// - `cmd=0x09` (`0x08 + 1`, e.g. iT32 / X3 Pro), or
/// - `cmd=0x05` (`0x04 + 1`, e.g. iT30 Pro across all mounts: S/C/N/F/O, and pipelined variants).
///
/// ACK payloads carry read-back firmware or status bytes rather than a block sequence number.
/// We verify frame magic + BE32 checksum (in `parse_g3_response`) and enforce consistent
/// ACK command opcode across the entire write session.
struct BlockReplies {
    v2: bool,
    command: Option<u8>,
    bank: Option<bool>,
}

impl BlockReplies {
    fn new(v2: bool) -> Self {
        Self {
            v2,
            command: None,
            bank: None,
        }
    }

    fn accept(&mut self, index: usize, cmd: u8, _payload: &[u8; 57]) -> Result<()> {
        if index == 0 {
            self.command = Some(cmd);
        }

        let valid = if self.v2 {
            self.command == Some(cmd) && matches!(cmd, 0x09 | 0x05)
        } else {
            if index >= 256 && self.bank.is_none() {
                self.bank = Some(cmd != 0x05);
            }
            let expected = if self.bank == Some(true) {
                0x05 | (((index >> 8) << 4) as u8)
            } else {
                0x05
            };
            cmd == expected
        };

        if !valid {
            return Err(G3Error::Protocol(format!(
                "Unexpected G3 ACK for block {}: cmd=0x{:02X} (expected {:?})",
                index,
                cmd,
                self.command.map(|c| format!("0x{:02X}", c))
            )));
        }
        Ok(())
    }
}

/// Godox G3 V2.0 USB HID IAP flashing state machine.
pub struct G3Flasher<'a> {
    transport: &'a mut dyn HidTransport,
}

impl<'a> G3Flasher<'a> {
    pub fn new(transport: &'a mut dyn HidTransport) -> Self {
        Self { transport }
    }

    fn drain_rx(&mut self) -> Result<()> {
        for _ in 0..8 {
            if self.transport.read_report(5)?.is_empty() {
                break;
            }
        }
        Ok(())
    }

    fn check_identity(cmd: u8, payload: &[u8; 57], expected_model: &str) -> Result<()> {
        if cmd != G3_RESP_PROBE_V2 {
            return Err(G3Error::Protocol(format!(
                "Expected delayed 0xA1 probe reply, got cmd=0x{:02X}",
                cmd
            )));
        }
        let got = parse_device_id(payload).unwrap_or_default();
        if !got.eq_ignore_ascii_case(expected_model) {
            return Err(G3Error::Protocol(format!(
                "Delayed handshake identity mismatch: expected '{}', got '{}'",
                expected_model, got
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn wait_ack(
        &mut self,
        step_name: &str,
        timeout_secs: f64,
        poll_ms: i32,
        return_probe: bool,
        cancel: &AtomicBool,
        mut heartbeat: impl FnMut(f64),
    ) -> Result<(u8, [u8; 57])> {
        let start = Instant::now();
        let deadline = start + Duration::from_secs_f64(timeout_secs);
        let mut last_hb = start;
        let mut last_unparsed: Vec<u8> = Vec::new();

        while Instant::now() < deadline {
            if cancel.load(Ordering::Relaxed) {
                return Err(G3Error::Cancelled(step_name.to_string()));
            }
            let now = Instant::now();
            if now.duration_since(last_hb) >= Duration::from_secs(2) {
                last_hb = now;
                heartbeat(now.duration_since(start).as_secs_f64());
            }

            let rem_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .max(10) as i32;
            let raw = self.transport.read_report(rem_ms.min(poll_ms.max(50)))?;
            if raw.is_empty() {
                continue;
            }
            match parse_g3_response(&raw) {
                None => {
                    if raw.iter().any(|&b| b != 0) {
                        last_unparsed = raw[..raw.len().min(16)].to_vec();
                    }
                }
                Some((cmd, payload)) => {
                    if cmd == G3_RESP_PROBE_V2 && !return_probe {
                        // Ignore stale probe packet in standard (non-pipelined) mode.
                        continue;
                    }
                    return Ok((cmd, payload));
                }
            }
        }

        let hint = if last_unparsed.is_empty() {
            String::new()
        } else {
            format!(" (last non-G3 prefix: {})", hex_lower(&last_unparsed))
        };
        Err(G3Error::Timeout {
            stage: step_name.to_string(),
            timeout_secs,
            hint,
        })
    }

    /// Execute a full G3 V2.0 firmware flash (or dry run) against the open HID device.
    pub fn flash(
        &mut self,
        fw: &FirmwareImage,
        opts: &FlashOptions,
        on_progress: &mut dyn FnMut(FlashProgress),
        cancel: &AtomicBool,
    ) -> Result<FlashSummary> {
        let started = Instant::now();
        let total_bytes = fw.payload.len();
        let total_blocks = fw.summary.block_count;

        let mut emit = |stage: FlashStage,
                        block_current: usize,
                        bytes_confirmed: usize,
                        percent: f32,
                        message: String,
                        log_line: Option<String>| {
            on_progress(FlashProgress {
                stage,
                block_current,
                block_total: total_blocks,
                bytes_confirmed,
                bytes_total: total_bytes,
                percent,
                message,
                log_line,
            });
        };

        emit(
            FlashStage::Probing,
            0,
            0,
            2.0,
            "Verifying G3 V2.0 hardware identity (A0 handshake)...".to_string(),
            Some("Starting pre-flash live A0 handshake".to_string()),
        );

        let mut probe_logs = Vec::new();
        let probe = probe_device_for_flash(self.transport, 420, &mut |line| {
            probe_logs.push(line.to_string());
        })?;
        for line in probe_logs {
            emit(
                FlashStage::Probing,
                0,
                0,
                3.0,
                "Verifying G3 V2.0 hardware identity...".to_string(),
                Some(line),
            );
        }

        if !probe.is_v2 {
            return Err(G3Error::Protocol(
                "Device did not respond to G3 V2.0 A0 probe (refusing to downgrade to Legacy mode)"
                    .to_string(),
            ));
        }
        if probe.device_id.is_empty() {
            return Err(G3Error::Protocol(
                "G3 V2.0 device returned an empty or invalid model ID; aborted before erase"
                    .to_string(),
            ));
        }
        if let Some(ref expected) = opts.expected_device_id {
            if !expected.is_empty() && !probe.device_id.eq_ignore_ascii_case(expected) {
                return Err(G3Error::DeviceMismatch(format!(
                    "Connected device changed: expected '{}', probed '{}'",
                    expected, probe.device_id
                )));
            }
        }
        if !opts.force && !device_id_matches_firmware(&probe.device_id, fw) {
            return Err(G3Error::DeviceMismatch(format!(
                "Firmware '{}' (model hint '{}') does not match connected G3 V2.0 device '{}'",
                fw.summary.filename, fw.summary.model_hint, probe.device_id
            )));
        }

        let device_id = probe.device_id;

        if opts.dry_run {
            emit(
                FlashStage::Erasing,
                0,
                0,
                10.0,
                format!(
                    "[Dry Run] Verified {} — skipping flash erase (cmd=0x00)",
                    device_id
                ),
                Some(format!(
                    "[DRY RUN] Live A0 verified '{}'; would send pre-sync + cmd=0x00 erase + cmd=0x02 start ({} blocks)",
                    device_id, total_blocks
                )),
            );
            thread::sleep(Duration::from_millis(120));

            // Frame and checksum every 1 KiB block, emitting throttled progress updates
            // so the UI animates smoothly without flooding WebKit IPC.
            let emit_step = (total_blocks / 24).max(1);
            for blk_idx in 0..total_blocks {
                if cancel.load(Ordering::Relaxed) {
                    return Err(G3Error::Cancelled("dry-run".to_string()));
                }
                let start_off = blk_idx * G3_BLOCK_SIZE;
                let end_off = (start_off + G3_BLOCK_SIZE).min(total_bytes);
                let block_1024 = pad_g3_block(&fw.payload[start_off..end_off])?;
                let hdr = build_g3_block_header(
                    blk_idx as u32,
                    total_blocks as u32,
                    &block_1024,
                    true,
                );

                let is_last = blk_idx + 1 == total_blocks;
                if blk_idx == 0 || is_last || (blk_idx + 1) % emit_step == 0 {
                    let pct = 15.0 + 80.0 * ((blk_idx + 1) as f32 / total_blocks.max(1) as f32);
                    let log_line = if blk_idx == 0 || is_last || blk_idx % 128 == 0 {
                        Some(format!(
                            "[DRY RUN] Block {}/{} header {}",
                            blk_idx + 1,
                            total_blocks,
                            hex_lower(&hdr[..16])
                        ))
                    } else {
                        None
                    };
                    emit(
                        FlashStage::Writing,
                        blk_idx + 1,
                        end_off,
                        pct,
                        format!(
                            "[Dry Run] Validated block {}/{} ({} bytes)",
                            blk_idx + 1,
                            total_blocks,
                            end_off
                        ),
                        log_line,
                    );
                    if !is_last {
                        thread::sleep(Duration::from_millis(18));
                    }
                }
            }

            emit(
                FlashStage::Rebooting,
                total_blocks,
                total_bytes,
                98.0,
                "[Dry Run] Skipping device reboot — 0 bytes written".to_string(),
                None,
            );
            thread::sleep(Duration::from_millis(100));

            emit(
                FlashStage::Done,
                total_blocks,
                total_bytes,
                100.0,
                format!(
                    "[Dry Run] Passed — {} verified, {}/{} blocks framed, 0 bytes written",
                    device_id, total_blocks, total_blocks
                ),
                Some(format!(
                    "[DRY RUN] Passed in {:.2}s — no bytes were written to {}",
                    started.elapsed().as_secs_f64(),
                    device_id
                )),
            );

            return Ok(FlashSummary {
                device_id,
                v2_mode: true,
                pipelined: false,
                dry_run: true,
                blocks_total: total_blocks,
                bytes_sent: total_bytes,
                bytes_confirmed: total_bytes,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }

        if cancel.load(Ordering::Relaxed) {
            return Err(G3Error::Cancelled("pre-erase".to_string()));
        }

        self.drain_rx()?;

        // 1. Pre-sync: 65-byte all-zero report + 50ms delay (matches stock G3 V2.0 bootloader).
        emit(
            FlashStage::Erasing,
            0,
            0,
            5.0,
            "Sending pre-sync report...".to_string(),
            Some("TX 65B zero pre-sync report + 50ms settle".to_string()),
        );
        self.transport.write_report(&[0u8; G3_REPORT_SIZE])?;
        thread::sleep(Duration::from_millis(50));

        // 2. cmd=0x00 Prepare / Erase with dynamic timeout for large flash chips (iT30Pro / iT32).
        let erase_timeout = (25.0 + total_blocks as f64 * 0.03).max(45.0);
        emit(
            FlashStage::Erasing,
            0,
            0,
            8.0,
            format!("Erasing {} flash (cmd=0x00)...", device_id),
            Some(format!(
                "TX cmd=0x00 (prepare/erase, timeout {:.0}s for {} blocks)",
                erase_timeout, total_blocks
            )),
        );
        let prepare_frame = build_g3_frame(G3_CMD_PREPARE, &[])?;
        self.transport.write_report(&prepare_frame)?;

        let prepare_ack = self.wait_ack(
            "erase (cmd=0x00)",
            erase_timeout,
            500,
            true,
            cancel,
            |sec| {
                emit(
                    FlashStage::Erasing,
                    0,
                    0,
                    10.0,
                    format!("Erasing flash — do not unplug ({:.0}s)...", sec),
                    Some(format!("Waiting for cmd=0x00 erase ACK ({:.0}s elapsed)", sec)),
                );
            },
        )?;

        let pipeline = prepare_ack.0 == G3_RESP_PROBE_V2;
        let prepare_ok = prepare_ack.0 == 0x01
            || (prepare_ack.0 == G3_CMD_PREPARE && prepare_ack.1[0] == 0x01);
        if pipeline {
            Self::check_identity(prepare_ack.0, &prepare_ack.1, &device_id)?;
            emit(
                FlashStage::Erasing,
                0,
                0,
                12.0,
                "Detected 3-report delayed ACK pipeline (iT32 mode)...".to_string(),
                Some("RX cmd=0xA1 on cmd=0x00; enabling delayed-ACK pipeline mode".to_string()),
            );
        } else if !prepare_ok {
            return Err(G3Error::Protocol(format!(
                "Unexpected erase ACK cmd=0x{:02X} [{}] (expected 0x01, 0x00/01, or pipelined 0xA1)",
                prepare_ack.0,
                hex_lower(&prepare_ack.1[..8])
            )));
        } else {
            emit(
                FlashStage::Erasing,
                0,
                0,
                12.0,
                "Erase acknowledged, starting transfer...".to_string(),
                Some(format!(
                    "RX erase ACK cmd=0x{:02X} [{}]",
                    prepare_ack.0,
                    hex_lower(&prepare_ack.1[..8])
                )),
            );
        }

        if cancel.load(Ordering::Relaxed) {
            return Err(G3Error::Cancelled("post-erase".to_string()));
        }

        // 3. cmd=0x02 Start transfer.
        let start_frame = build_g3_frame(G3_CMD_START, &[])?;
        self.transport.write_report(&start_frame)?;
        let start_ack = self.wait_ack(
            "start transfer (cmd=0x02)",
            12.0,
            400,
            pipeline,
            cancel,
            |_| {},
        )?;

        let start_ok =
            start_ack.0 == 0x03 || (start_ack.0 == G3_CMD_START && start_ack.1[0] == 0x01);
        if pipeline {
            if start_ack.0 != G3_RESP_PROBE_V2 {
                return Err(G3Error::Protocol(format!(
                    "Expected pipelined 0xA1 reply on start (cmd=0x02), got 0x{:02X}",
                    start_ack.0
                )));
            }
            Self::check_identity(start_ack.0, &start_ack.1, &device_id)?;
        } else if !start_ok {
            return Err(G3Error::Protocol(format!(
                "Unexpected start transfer ACK cmd=0x{:02X} [{}] (expected 0x03 or 0x02/01)",
                start_ack.0,
                hex_lower(&start_ack.1[..8])
            )));
        }

        let mut replies = BlockReplies::new(true);

        emit(
            FlashStage::Writing,
            0,
            0,
            15.0,
            format!("Writing 0/{} blocks...", total_blocks),
            Some(format!(
                "RX prepare=0x{:02X} [{}], start=0x{:02X} [{}]; streaming {} × 1 KiB blocks",
                prepare_ack.0,
                hex_lower(&prepare_ack.1[..8]),
                start_ack.0,
                hex_lower(&start_ack.1[..8]),
                total_blocks
            )),
        );

        // 4. Stream 1024-byte blocks (header + 16 × 65-byte data reports + ACK).
        let mut confirmed_bytes = 0usize;
        let mut pkt = [0u8; G3_REPORT_SIZE];

        for blk_idx in 0..total_blocks {
            if cancel.load(Ordering::Relaxed) {
                return Err(G3Error::Cancelled(format!(
                    "block {}/{} (flash was erased; re-flash required)",
                    blk_idx + 1,
                    total_blocks
                )));
            }

            let start_off = blk_idx * G3_BLOCK_SIZE;
            let end_off = (start_off + G3_BLOCK_SIZE).min(total_bytes);
            let block_1024 = pad_g3_block(&fw.payload[start_off..end_off])?;
            let hdr_frame = build_g3_block_header(
                blk_idx as u32,
                total_blocks as u32,
                &block_1024,
                true,
            );

            self.transport.write_report(&hdr_frame)?;
            for sub in 0..16 {
                pkt[0] = 0x00;
                pkt[1..65].copy_from_slice(&block_1024[sub * 64..(sub + 1) * 64]);
                self.transport.write_report(&pkt)?;
            }

            let step_label = format!("block {}/{}", blk_idx + 1, total_blocks);
            let block_ack = self.wait_ack(&step_label, 10.0, 400, pipeline, cancel, |_| {})?;

            // Pipelined 3-report delayed ACK handling (#109):
            // First 3 replies correspond to A0, prepare (0x00), and start (0x02).
            if pipeline && blk_idx < 3 {
                if blk_idx == 0 {
                    Self::check_identity(block_ack.0, &block_ack.1, &device_id)?;
                } else {
                    let expected_odd = (2 * blk_idx - 1) as u8;
                    let expected_even = (2 * blk_idx - 2) as u8;
                    let mut alt_payload = [0u8; 57];
                    alt_payload[0] = 0x01;
                    let ok = block_ack.0 == expected_odd
                        || (block_ack.0 == expected_even && block_ack.1 == alt_payload);
                    if !ok {
                        return Err(G3Error::Protocol(format!(
                            "Delayed pipeline ACK phase mismatch at block {}: cmd=0x{:02X}",
                            blk_idx, block_ack.0
                        )));
                    }
                }
            } else {
                let ack_block_index = if pipeline { blk_idx - 3 } else { blk_idx };
                replies.accept(ack_block_index, block_ack.0, &block_ack.1)?;
            }

            let confirmed_blocks = if pipeline {
                (blk_idx + 1).saturating_sub(3)
            } else {
                blk_idx + 1
            };
            confirmed_bytes = (confirmed_blocks * G3_BLOCK_SIZE).min(total_bytes);
            let pct = 15.0 + 80.0 * ((blk_idx + 1) as f32 / total_blocks.max(1) as f32);
            let log_line = if blk_idx == 0 || blk_idx + 1 == total_blocks || (blk_idx + 1) % 32 == 0 {
                Some(format!(
                    "Block {}/{} ACK cmd=0x{:02X} ({}/{} bytes confirmed)",
                    blk_idx + 1,
                    total_blocks,
                    block_ack.0,
                    confirmed_bytes,
                    total_bytes
                ))
            } else {
                None
            };

            emit(
                FlashStage::Writing,
                blk_idx + 1,
                confirmed_bytes,
                pct,
                format!("Writing {}/{} blocks...", blk_idx + 1, total_blocks),
                log_line,
            );
        }

        // 5. Finalization / device auto-reboot stage.
        if pipeline {
            let unconfirmed = total_bytes.saturating_sub(confirmed_bytes);
            emit(
                FlashStage::Rebooting,
                total_blocks,
                confirmed_bytes,
                98.0,
                "All blocks sent — waiting for flash to finish & reboot...".to_string(),
                Some(format!(
                    "All {} blocks sent (pipelined mode: final {} tail bytes pending device commit; check flash screen before re-flashing)",
                    total_blocks, unconfirmed
                )),
            );
        } else {
            emit(
                FlashStage::Rebooting,
                total_blocks,
                confirmed_bytes,
                98.0,
                "Rebooting flash...".to_string(),
                Some("All blocks acknowledged; device will reboot automatically".to_string()),
            );
        }

        emit(
            FlashStage::Done,
            total_blocks,
            confirmed_bytes,
            100.0,
            format!("{} flashed successfully — unplug USB-C & power on", device_id),
            Some(format!(
                "Flash completed in {:.2}s ({} blocks, {} bytes sent)",
                started.elapsed().as_secs_f64(),
                total_blocks,
                total_bytes
            )),
        );

        Ok(FlashSummary {
            device_id,
            v2_mode: true,
            pipelined: pipeline,
            dry_run: false,
            blocks_total: total_blocks,
            bytes_sent: total_bytes,
            bytes_confirmed: confirmed_bytes,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};

    use super::*;
    use crate::firmware::pack_v2_container;

    /// Mock transport modeling a standard G3 V2.0 device (like iT30ProS with fixed "Go..." status ACK).
    struct StandardV2Mock {
        model: String,
        fixed_status_ack: bool,
        rx: VecDeque<Vec<u8>>,
        pending: Option<(u32, u32)>,
        buf: Vec<u8>,
        blocks: HashMap<u32, Vec<u8>>,
    }

    impl StandardV2Mock {
        fn new(model: &str, fixed_status_ack: bool) -> Self {
            Self {
                model: model.to_string(),
                fixed_status_ack,
                rx: VecDeque::new(),
                pending: None,
                buf: Vec::new(),
                blocks: HashMap::new(),
            }
        }

        fn status_payload(&self) -> Vec<u8> {
            let mut p = vec![0u8; 57];
            p[..5].copy_from_slice(b"Godox");
            p
        }
    }

    impl HidTransport for StandardV2Mock {
        fn write_report(&mut self, data: &[u8]) -> Result<usize> {
            assert_eq!(data.len(), G3_REPORT_SIZE);
            if data.iter().all(|&b| b == 0) {
                return Ok(data.len());
            }
            if let Some((idx, expected_sum)) = self.pending {
                assert_eq!(data[0], 0);
                self.buf.extend_from_slice(&data[1..]);
                if self.buf.len() == G3_BLOCK_SIZE {
                    let actual_sum: u32 = self.buf.iter().map(|&b| b as u32).sum();
                    assert_eq!(actual_sum, expected_sum);
                    self.blocks.insert(idx, std::mem::take(&mut self.buf));
                    self.pending = None;
                    let ack = if self.fixed_status_ack {
                        build_g3_frame(0x05, &self.status_payload()).unwrap()
                    } else {
                        // Return readback bytes (non-zero, non-sequence) to verify ACK parsing fix.
                        build_g3_frame(0x09, &[0x46, 0x99, 0x12, 0x34]).unwrap()
                    };
                    self.rx.push_back(ack.to_vec());
                }
                return Ok(data.len());
            }

            let (cmd, payload) = parse_g3_response(data).expect("valid outgoing frame");
            match cmd {
                G3_CMD_PROBE => {
                    let mut p = self.model.as_bytes().to_vec();
                    p.push(0);
                    let resp = build_g3_frame(G3_RESP_PROBE_V2, &p).unwrap();
                    // Simulate macOS 64-byte raw response without leading 0x00 Report ID.
                    self.rx.push_back(resp[1..].to_vec());
                }
                G3_CMD_PREPARE => {
                    let p = if self.fixed_status_ack {
                        self.status_payload()
                    } else {
                        vec![]
                    };
                    self.rx.push_back(build_g3_frame(0x01, &p).unwrap().to_vec());
                }
                G3_CMD_START => {
                    let p = if self.fixed_status_ack {
                        self.status_payload()
                    } else {
                        vec![]
                    };
                    self.rx.push_back(build_g3_frame(0x03, &p).unwrap().to_vec());
                }
                G3_CMD_BLOCK_V2 => {
                    let idx = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    let sum = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                    self.pending = Some((idx, sum));
                    self.buf.clear();
                }
                other => panic!("unexpected cmd 0x{:02X}", other),
            }
            Ok(data.len())
        }

        fn read_report(&mut self, _timeout_ms: i32) -> Result<Vec<u8>> {
            Ok(self.rx.pop_front().unwrap_or_default())
        }
    }

    /// Mock transport modeling a 3-report delayed ACK bootloader (iT32).
    struct ThreeReportPipelineMock {
        events: VecDeque<Vec<u8>>,
        rx: VecDeque<Vec<u8>>,
        pending: Option<(u32, u32)>,
        buf: Vec<u8>,
        blocks: HashMap<u32, Vec<u8>>,
    }

    impl ThreeReportPipelineMock {
        fn new() -> Self {
            Self {
                events: VecDeque::new(),
                rx: VecDeque::new(),
                pending: None,
                buf: Vec::new(),
                blocks: HashMap::new(),
            }
        }

        fn push_event(&mut self, resp: [u8; G3_REPORT_SIZE]) {
            self.events.push_back(resp.to_vec());
            if self.events.len() > 3 {
                if let Some(ev) = self.events.pop_front() {
                    self.rx.push_back(ev);
                }
            }
        }
    }

    impl HidTransport for ThreeReportPipelineMock {
        fn write_report(&mut self, data: &[u8]) -> Result<usize> {
            assert_eq!(data.len(), G3_REPORT_SIZE);
            if data.iter().all(|&b| b == 0) {
                return Ok(data.len());
            }
            if let Some((idx, expected_sum)) = self.pending {
                self.buf.extend_from_slice(&data[1..]);
                if self.buf.len() == G3_BLOCK_SIZE {
                    let actual_sum: u32 = self.buf.iter().map(|&b| b as u32).sum();
                    assert_eq!(actual_sum, expected_sum);
                    self.blocks.insert(idx, std::mem::take(&mut self.buf));
                    self.pending = None;
                    self.push_event(build_g3_frame(0x09, &[]).unwrap());
                }
                return Ok(data.len());
            }

            let (cmd, payload) = parse_g3_response(data).expect("valid outgoing frame");
            match cmd {
                G3_CMD_PROBE => {
                    self.push_event(build_g3_frame(G3_RESP_PROBE_V2, b"iT32\0").unwrap());
                }
                G3_CMD_PREPARE => {
                    self.push_event(build_g3_frame(0x01, &[]).unwrap());
                }
                G3_CMD_START => {
                    self.push_event(build_g3_frame(0x03, &[]).unwrap());
                }
                G3_CMD_BLOCK_V2 => {
                    let idx = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    let sum = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                    self.pending = Some((idx, sum));
                    self.buf.clear();
                }
                other => panic!("unexpected cmd 0x{:02X}", other),
            }
            Ok(data.len())
        }

        fn read_report(&mut self, _timeout_ms: i32) -> Result<Vec<u8>> {
            Ok(self.rx.pop_front().unwrap_or_default())
        }
    }

    fn make_payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 256) as u8).collect()
    }

    #[test]
    fn frame_build_and_parse_roundtrip_64_and_65_bytes() {
        let frame = build_g3_frame(G3_CMD_PROBE, b"hi").unwrap();
        assert_eq!(frame[0], 0x00);
        assert_eq!(frame[1], 0xAA);
        assert_eq!(frame[2], 0x55);
        assert_eq!(frame[3], G3_CMD_PROBE);

        let (cmd65, pay65) = parse_g3_response(&frame).unwrap();
        assert_eq!(cmd65, G3_CMD_PROBE);
        assert_eq!(&pay65[..2], b"hi");

        let (cmd64, pay64) = parse_g3_response(&frame[1..]).unwrap();
        assert_eq!(cmd64, G3_CMD_PROBE);
        assert_eq!(&pay64[..2], b"hi");

        let mut bad = frame;
        bad[64] ^= 0x01;
        assert!(parse_g3_response(&bad).is_none());
    }

    #[test]
    fn flashes_it30pro_all_mounts_with_0x05_ack() {
        for (model, filename) in [
            ("iT30ProS", "iT30ProS_V1.02.bin"),
            ("iT30ProO", "iT30ProO_V1.02.bin"),
            ("iT30ProC", "iT30ProC_V1.02.bin"),
            ("iT30ProN", "iT30ProN_V1.02.bin"),
            ("iT30ProF", "iT30ProF_V1.02.bin"),
        ] {
            let payload = make_payload(4096);
            let container = pack_v2_container(&payload, filename).unwrap();
            let fw = FirmwareImage::from_bytes(&container, filename).unwrap();

            let mut mock = StandardV2Mock::new(model, true);
            let cancel = AtomicBool::new(false);
            let mut stages = Vec::new();
            let summary = G3Flasher::new(&mut mock)
                .flash(
                    &fw,
                    &FlashOptions::default(),
                    &mut |p| stages.push(p.stage),
                    &cancel,
                )
                .unwrap();

            assert_eq!(summary.device_id, model);
            assert!(!summary.pipelined);
            assert_eq!(summary.bytes_sent, 4096);
            assert_eq!(summary.bytes_confirmed, 4096);
            assert_eq!(mock.blocks.len(), 4);
            assert!(stages.contains(&FlashStage::Done));
        }
    }

    #[test]
    fn flashes_it32_three_report_pipeline() {
        let payload = make_payload(4096);
        let fw = FirmwareImage::from_bytes(&payload, "iT32_V1.18.bin").unwrap();

        let mut mock = ThreeReportPipelineMock::new();
        let cancel = AtomicBool::new(false);
        let summary = G3Flasher::new(&mut mock)
            .flash(&fw, &FlashOptions::default(), &mut |_| {}, &cancel)
            .unwrap();

        assert_eq!(summary.device_id, "iT32");
        assert!(summary.pipelined);
        assert_eq!(summary.bytes_sent, 4096);
        assert_eq!(summary.bytes_confirmed, 1024);
        let mut written = Vec::new();
        for i in 0..4u32 {
            written.extend_from_slice(&mock.blocks[&i]);
        }
        assert_eq!(written, payload);
    }

    #[test]
    fn probe_device_detects_three_report_pipeline_it32() {
        let mut mock = ThreeReportPipelineMock::new();
        let mut logs = Vec::new();
        let res = probe_device(&mut mock, 450, 3, &mut |l| logs.push(l.to_string())).unwrap();
        assert!(res.is_v2);
        assert_eq!(res.device_id, "iT32");
    }

    #[test]
    fn dry_run_probes_without_erasing_or_writing() {
        let payload = make_payload(2048);
        let fw = FirmwareImage::from_bytes(&payload, "iT32_V1.18.bin").unwrap();

        let mut mock = StandardV2Mock::new("iT32", false);
        let cancel = AtomicBool::new(false);
        let summary = G3Flasher::new(&mut mock)
            .flash(
                &fw,
                &FlashOptions {
                    dry_run: true,
                    ..Default::default()
                },
                &mut |_| {},
                &cancel,
            )
            .unwrap();

        assert!(summary.dry_run);
        assert!(mock.blocks.is_empty());
    }
}
