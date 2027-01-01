use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use g3_core::{
    device_id_matches_firmware, discover_devices, probe_device, FirmwareImage, FirmwareSummary,
    FlashOptions, FlashProgress, FlashStage, G3Flasher, HidApiTransport, HidDeviceInfo,
    ProbeResult,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const NEGATIVE_PROBE_TTL: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone)]
struct CachedProbe {
    probed_at: Instant,
    result: ProbeResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedDeviceSnapshot {
    pub connected: bool,
    pub flashing: bool,
    pub is_v2: bool,
    pub device_id: String,
    pub display_model: String,
    pub path: String,
    pub vid_pid: String,
    pub manufacturer: String,
    pub product: String,
    pub serial_number: String,
    pub error: Option<String>,
}

impl ConnectedDeviceSnapshot {
    fn unplugged(flashing: bool) -> Self {
        Self {
            connected: false,
            flashing,
            is_v2: false,
            device_id: String::new(),
            display_model: String::new(),
            path: String::new(),
            vid_pid: String::new(),
            manufacturer: String::new(),
            product: String::new(),
            serial_number: String::new(),
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatedFirmwareResponse {
    pub path: String,
    pub summary: FirmwareSummary,
    pub compatibility: CompatibilityState,
    pub compatibility_message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityState {
    NoDevice,
    Compatible,
    Mismatch,
    UnsupportedDevice,
}

/// Fast, in-memory-only state. Never held across any I/O, sleep, or HID calls.
struct SnapshotState {
    flashing: bool,
    invalidate_probe_cache: bool,
    last_snapshot: ConnectedDeviceSnapshot,
    cancel_flag: Arc<AtomicBool>,
}

pub struct SharedState {
    snapshot: Arc<Mutex<SnapshotState>>,
    /// Serializes `hidapi` access exclusively between background `g3-usb-poller`
    /// and `g3-flash-worker` threads. Never touched by the main thread or IPC handlers.
    usb_gate: Arc<Mutex<()>>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            snapshot: Arc::new(Mutex::new(SnapshotState {
                flashing: false,
                invalidate_probe_cache: false,
                last_snapshot: ConnectedDeviceSnapshot::unplugged(false),
                cancel_flag: Arc::new(AtomicBool::new(false)),
            })),
            usb_gate: Arc::new(Mutex::new(())),
        }
    }
}

struct FlashGuard {
    snapshot: Arc<Mutex<SnapshotState>>,
    clear_cache: bool,
}

impl Drop for FlashGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.snapshot.lock() {
            guard.flashing = false;
            guard.last_snapshot.flashing = false;
            if self.clear_cache {
                guard.invalidate_probe_cache = true;
            }
        }
    }
}

fn format_display_model(device_id: &str, is_v2: bool, product: &str) -> String {
    if !is_v2 {
        return if product.is_empty() {
            "Godox G3 Legacy".to_string()
        } else {
            format!("{} (Legacy)", product)
        };
    }

    let clean = device_id.trim();
    let lower = clean.to_ascii_lowercase();
    if lower == "it32" {
        "Godox iT32".to_string()
    } else if lower.starts_with("it30pro") {
        let mount = &clean[7..];
        if mount.is_empty() {
            "Godox iT30 Pro".to_string()
        } else {
            format!("Godox iT30 Pro ({})", mount.to_ascii_uppercase())
        }
    } else if !clean.is_empty() {
        format!("Godox {}", clean)
    } else {
        "Godox G3 V2.0".to_string()
    }
}

fn evaluate_compatibility(
    fw: &FirmwareImage,
    snap: &ConnectedDeviceSnapshot,
) -> (CompatibilityState, Option<String>) {
    if !snap.connected {
        return (CompatibilityState::NoDevice, None);
    }
    if !snap.is_v2 || snap.device_id.is_empty() {
        return (
            CompatibilityState::UnsupportedDevice,
            Some("Connected device did not respond to G3 V2.0 A0 handshake".to_string()),
        );
    }
    if device_id_matches_firmware(&snap.device_id, fw) {
        (
            CompatibilityState::Compatible,
            Some(format!("Matched to connected {}", snap.display_model)),
        )
    } else {
        (
            CompatibilityState::Mismatch,
            Some(format!(
                "Firmware model '{}' does not match connected '{}'",
                fw.summary.model_hint, snap.device_id
            )),
        )
    }
}

fn probe_with_cache(
    dev: &HidDeviceInfo,
    cache: &mut HashMap<String, CachedProbe>,
) -> std::result::Result<ProbeResult, String> {
    if let Some(cached) = cache.get(&dev.path) {
        let positive = cached.result.is_v2 && !cached.result.device_id.is_empty();
        if positive || cached.probed_at.elapsed() < NEGATIVE_PROBE_TTL {
            return Ok(cached.result.clone());
        }
    }

    let mut transport = HidApiTransport::open_path(&dev.path).map_err(|e| e.to_string())?;
    let mut noop_log = |_: &str| {};
    // 3 rounds handles both immediate V2.0 (iT30 Pro) and 3-report pipelined (iT32) bootloaders.
    let result = probe_device(&mut transport, 420, 3, &mut noop_log).map_err(|e| e.to_string())?;
    cache.insert(
        dev.path.clone(),
        CachedProbe {
            probed_at: Instant::now(),
            result: result.clone(),
        },
    );
    Ok(result)
}

fn poll_once_off_main_thread(cache: &mut HashMap<String, CachedProbe>) -> ConnectedDeviceSnapshot {
    let devices = match discover_devices() {
        Ok(list) => list,
        Err(e) => {
            let mut snap = ConnectedDeviceSnapshot::unplugged(false);
            snap.error = Some(e.to_string());
            return snap;
        }
    };

    // Evict stale cache entries for unplugged paths so replugging probes immediately.
    cache.retain(|cached_path, _| devices.iter().any(|d| &d.path == cached_path));

    let Some(dev) = devices.into_iter().next() else {
        return ConnectedDeviceSnapshot::unplugged(false);
    };

    match probe_with_cache(&dev, cache) {
        Ok(probe) => ConnectedDeviceSnapshot {
            connected: true,
            flashing: false,
            is_v2: probe.is_v2,
            display_model: format_display_model(&probe.device_id, probe.is_v2, &dev.product),
            device_id: probe.device_id,
            path: dev.path.clone(),
            vid_pid: dev.vid_pid_hex(),
            manufacturer: dev.manufacturer.clone(),
            product: dev.product.clone(),
            serial_number: dev.serial_number.clone(),
            error: None,
        },
        Err(err) => ConnectedDeviceSnapshot {
            connected: true,
            flashing: false,
            is_v2: false,
            device_id: String::new(),
            display_model: if dev.product.is_empty() {
                "Godox G3 HID".to_string()
            } else {
                dev.product.clone()
            },
            path: dev.path.clone(),
            vid_pid: dev.vid_pid_hex(),
            manufacturer: dev.manufacturer.clone(),
            product: dev.product.clone(),
            serial_number: dev.serial_number.clone(),
            error: Some(err),
        },
    }
}

/// Dedicated background thread for macOS IOKit `hidapi` enumeration & `0xA0` probing.
///
/// Running `hidapi` strictly off the AppKit/WebKit main thread avoids macOS `hid_enumerate`
/// pumping `CFRunLoop` re-entrantly into WebKit IPC handlers.
fn spawn_usb_poller<R: Runtime>(
    app: AppHandle<R>,
    snapshot: Arc<Mutex<SnapshotState>>,
    usb_gate: Arc<Mutex<()>>,
) {
    let _ = std::thread::Builder::new()
        .name("g3-usb-poller".to_string())
        .spawn(move || {
            let mut probe_cache: HashMap<String, CachedProbe> = HashMap::new();
            let mut last_emitted: Option<ConnectedDeviceSnapshot> = None;

            loop {
                let (is_flashing, should_clear_cache) = match snapshot.lock() {
                    Ok(mut guard) => {
                        let clear = guard.invalidate_probe_cache;
                        guard.invalidate_probe_cache = false;
                        (guard.flashing, clear)
                    }
                    Err(poisoned) => {
                        let mut guard = poisoned.into_inner();
                        let clear = guard.invalidate_probe_cache;
                        guard.invalidate_probe_cache = false;
                        (guard.flashing, clear)
                    }
                };

                if should_clear_cache {
                    probe_cache.clear();
                }

                if is_flashing {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }

                let next_snap = {
                    let _usb_lock = match usb_gate.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    poll_once_off_main_thread(&mut probe_cache)
                };

                let committed = match snapshot.lock() {
                    Ok(mut guard) => {
                        if guard.flashing {
                            None
                        } else {
                            guard.last_snapshot = next_snap.clone();
                            Some(next_snap)
                        }
                    }
                    Err(poisoned) => {
                        let mut guard = poisoned.into_inner();
                        if guard.flashing {
                            None
                        } else {
                            guard.last_snapshot = next_snap.clone();
                            Some(next_snap)
                        }
                    }
                };

                if let Some(snap) = committed {
                    if last_emitted.as_ref() != Some(&snap) {
                        last_emitted = Some(snap.clone());
                        let _ = app.emit("device-status", &snap);
                    }
                }

                std::thread::sleep(POLL_INTERVAL);
            }
        });
}

#[tauri::command]
async fn poll_device(state: State<'_, SharedState>) -> std::result::Result<ConnectedDeviceSnapshot, String> {
    let guard = match state.snapshot.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut snap = guard.last_snapshot.clone();
    snap.flashing = guard.flashing;
    Ok(snap)
}

#[tauri::command]
async fn validate_firmware(
    path: String,
    state: State<'_, SharedState>,
) -> std::result::Result<ValidatedFirmwareResponse, String> {
    let file_path = PathBuf::from(&path);
    let fw = tauri::async_runtime::spawn_blocking(move || FirmwareImage::from_file(&file_path))
        .await
        .map_err(|e| format!("Validation worker failed: {e}"))?
        .map_err(|e| e.to_string())?;

    let snap = match state.snapshot.lock() {
        Ok(g) => g.last_snapshot.clone(),
        Err(poisoned) => poisoned.into_inner().last_snapshot.clone(),
    };
    let (compatibility, compatibility_message) = evaluate_compatibility(&fw, &snap);

    Ok(ValidatedFirmwareResponse {
        path,
        summary: fw.summary,
        compatibility,
        compatibility_message,
    })
}

#[tauri::command]
async fn start_flash<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, SharedState>,
    firmware_path: String,
    dry_run: bool,
) -> std::result::Result<(), String> {
    let file_path = PathBuf::from(&firmware_path);
    let fw = tauri::async_runtime::spawn_blocking(move || FirmwareImage::from_file(&file_path))
        .await
        .map_err(|e| format!("Firmware load worker failed: {e}"))?
        .map_err(|e| e.to_string())?;

    let (device_path, expected_id, cancel_flag, snapshot_arc, usb_gate_arc) = {
        let mut guard = state
            .snapshot
            .lock()
            .map_err(|_| "Internal state lock poisoned".to_string())?;

        if guard.flashing {
            return Err("A flash operation is already in progress".to_string());
        }

        let (device_path, expected_id) = {
            let snap = &guard.last_snapshot;
            if !snap.connected {
                return Err("No Godox G3 flash connected in upgrade mode".to_string());
            }
            if !snap.is_v2 || snap.device_id.is_empty() {
                return Err("Connected device did not complete G3 V2.0 A0 handshake".to_string());
            }
            if !device_id_matches_firmware(&snap.device_id, &fw) {
                return Err(format!(
                    "Firmware '{}' does not match connected '{}'",
                    fw.summary.filename, snap.device_id
                ));
            }
            (snap.path.clone(), snap.device_id.clone())
        };

        guard.flashing = true;
        guard.last_snapshot.flashing = true;
        guard.cancel_flag = Arc::new(AtomicBool::new(false));
        (
            device_path,
            expected_id,
            Arc::clone(&guard.cancel_flag),
            Arc::clone(&state.snapshot),
            Arc::clone(&state.usb_gate),
        )
    };

    std::thread::Builder::new()
        .name("g3-flash-worker".to_string())
        .spawn(move || {
            let _guard = FlashGuard {
                snapshot: snapshot_arc,
                clear_cache: !dry_run,
            };
            // Wait for any in-flight poller cycle to release HID before opening device.
            let _usb_lock = match usb_gate_arc.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };

            let mut last_progress = FlashProgress {
                stage: FlashStage::Probing,
                block_current: 0,
                block_total: fw.summary.block_count,
                bytes_confirmed: 0,
                bytes_total: fw.summary.payload_size,
                percent: 0.0,
                message: String::new(),
                log_line: None,
            };

            let emit_error = |msg: String, prev: &FlashProgress| {
                let _ = app.emit(
                    "flash-progress",
                    FlashProgress {
                        stage: FlashStage::Error,
                        block_current: prev.block_current,
                        block_total: fw.summary.block_count,
                        bytes_confirmed: prev.bytes_confirmed,
                        bytes_total: fw.summary.payload_size,
                        percent: prev.percent,
                        message: msg.clone(),
                        log_line: Some(format!("ERROR: {msg}")),
                    },
                );
            };

            let mut transport = match HidApiTransport::open_path(&device_path) {
                Ok(t) => t,
                Err(e) => {
                    emit_error(e.to_string(), &last_progress);
                    return;
                }
            };

            let opts = FlashOptions {
                expected_device_id: Some(expected_id),
                force: false,
                dry_run,
            };

            let result = G3Flasher::new(&mut transport).flash(
                &fw,
                &opts,
                &mut |progress| {
                    last_progress = progress.clone();
                    let _ = app.emit("flash-progress", &progress);
                },
                &cancel_flag,
            );

            if let Err(err) = result {
                emit_error(err.to_string(), &last_progress);
            }
        })
        .map_err(|e| format!("Failed to spawn flash worker thread: {e}"))?;

    Ok(())
}

#[tauri::command]
async fn cancel_flash(state: State<'_, SharedState>) -> std::result::Result<(), String> {
    if let Ok(guard) = state.snapshot.lock() {
        guard.cancel_flag.store(true, Ordering::Relaxed);
    }
    Ok(())
}

fn app_context<R: Runtime>() -> tauri::Context<R> {
    tauri::generate_context!()
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(SharedState::default())
        .setup(|app| {
            let state = app.state::<SharedState>();
            spawn_usb_poller(
                app.handle().clone(),
                Arc::clone(&state.snapshot),
                Arc::clone(&state.usb_gate),
            );
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            poll_device,
            validate_firmware,
            start_flash,
            cancel_flash
        ])
        .run(app_context())
        .expect("error while running Godox G3 Flasher");
}

#[cfg(test)]
mod tests {
    use super::*;
    use g3_core::pack_v2_container;
    use tauri::Listener;

    fn make_test_v2_bin(blocks: usize, embedded_name: &str) -> Vec<u8> {
        let mut payload = vec![0x5Au8; blocks * 1024];
        payload[0..4].copy_from_slice(&0x2001_0000u32.to_le_bytes());
        payload[4..8].copy_from_slice(&0x0800_4101u32.to_le_bytes());
        payload[8..12].copy_from_slice(&0x0800_4201u32.to_le_bytes());
        payload[12..16].copy_from_slice(&0x0800_4301u32.to_le_bytes());
        pack_v2_container(&payload, embedded_name).unwrap()
    }

    fn build_test_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .manage(SharedState::default())
            .invoke_handler(tauri::generate_handler![
                poll_device,
                validate_firmware,
                start_flash,
                cancel_flash
            ])
            .build(app_context())
            .expect("failed to build mock Tauri app")
    }

    #[test]
    fn compatibility_evaluation_matches_and_rejects_models() {
        let container = make_test_v2_bin(4, "iT30ProS_V1.02.bin");
        let fw = FirmwareImage::from_bytes(&container, "iT30ProS_V1.02.bin").unwrap();

        let snap_match = ConnectedDeviceSnapshot {
            connected: true,
            flashing: false,
            is_v2: true,
            device_id: "iT30ProS".to_string(),
            display_model: "Godox iT30 Pro (S)".to_string(),
            path: "/dev/mock".to_string(),
            vid_pid: "0483:572B".to_string(),
            manufacturer: "Godox".to_string(),
            product: "Godox_IAP".to_string(),
            serial_number: String::new(),
            error: None,
        };
        let (compat, _) = evaluate_compatibility(&fw, &snap_match);
        assert_eq!(compat, CompatibilityState::Compatible);

        let mut snap_mismatch = snap_match;
        snap_mismatch.device_id = "iT32".to_string();
        snap_mismatch.display_model = "Godox iT32".to_string();
        let (compat, _) = evaluate_compatibility(&fw, &snap_mismatch);
        assert_eq!(compat, CompatibilityState::Mismatch);
    }

    fn get_or_create_main_webview(
        app: &tauri::App<tauri::test::MockRuntime>,
    ) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
        app.get_webview_window("main").unwrap_or_else(|| {
            tauri::WebviewWindowBuilder::new(app, "main", Default::default())
                .build()
                .unwrap()
        })
    }

    #[test]
    fn ipc_poll_and_validate_firmware_roundtrip() {
        let app = build_test_app();
        let webview = get_or_create_main_webview(&app);

        // Seed connected iT30ProO snapshot
        {
            let state = app.state::<SharedState>();
            let mut g = state.snapshot.lock().unwrap();
            g.last_snapshot = ConnectedDeviceSnapshot {
                connected: true,
                flashing: false,
                is_v2: true,
                device_id: "iT30ProO".to_string(),
                display_model: "Godox iT30 Pro (O)".to_string(),
                path: "/dev/mock".to_string(),
                vid_pid: "0483:572B".to_string(),
                manufacturer: "Godox".to_string(),
                product: "Godox_IAP".to_string(),
                serial_number: "5762A".to_string(),
                error: None,
            };
        }

        // 1. poll_device via IPC
        let poll_res = tauri::test::get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: "poll_device".into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "http://localhost:1420".parse().unwrap(),
                body: tauri::ipc::InvokeBody::default(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
        .unwrap();
        let snap: ConnectedDeviceSnapshot = poll_res.deserialize().unwrap();
        assert!(snap.connected);
        assert_eq!(snap.device_id, "iT30ProO");

        // 2. validate_firmware matching iT30ProO via IPC
        let tmp_ok = std::env::temp_dir().join("g3_ipc_test_iT30ProO_V1.02.bin");
        std::fs::write(&tmp_ok, make_test_v2_bin(8, "iT30ProO_V1.02.bin")).unwrap();

        let val_res = tauri::test::get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: "validate_firmware".into(),
                callback: tauri::ipc::CallbackFn(2),
                error: tauri::ipc::CallbackFn(3),
                url: "http://localhost:1420".parse().unwrap(),
                body: serde_json::json!({ "path": tmp_ok.to_string_lossy() }).into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
        .unwrap();
        let validated: ValidatedFirmwareResponse = val_res.deserialize().unwrap();
        assert_eq!(validated.compatibility, CompatibilityState::Compatible);
        assert!(validated.summary.md5_verified);
        assert_eq!(validated.summary.footer_size, 44);
        assert_eq!(validated.summary.block_count, 8);
        let _ = std::fs::remove_file(&tmp_ok);

        // 3. validate_firmware mismatched iT32 via IPC
        let tmp_bad = std::env::temp_dir().join("g3_ipc_test_iT32_V1.18.bin");
        std::fs::write(&tmp_bad, make_test_v2_bin(8, "iT32_V1.18.bin")).unwrap();
        let bad_res = tauri::test::get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: "validate_firmware".into(),
                callback: tauri::ipc::CallbackFn(4),
                error: tauri::ipc::CallbackFn(5),
                url: "http://localhost:1420".parse().unwrap(),
                body: serde_json::json!({ "path": tmp_bad.to_string_lossy() }).into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
        .unwrap();
        let mismatch: ValidatedFirmwareResponse = bad_res.deserialize().unwrap();
        assert_eq!(mismatch.compatibility, CompatibilityState::Mismatch);
        let _ = std::fs::remove_file(&tmp_bad);
    }

    /// Live hardware integration test against a connected Godox G3 V2.0 flash (e.g. iT30ProO).
    /// Run explicitly with: `cargo test -p g3-gui live_hardware_ipc_dry_run -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_hardware_ipc_dry_run() {
        let app = build_test_app();
        let webview = get_or_create_main_webview(&app);

        {
            let state = app.state::<SharedState>();
            spawn_usb_poller(
                app.handle().clone(),
                Arc::clone(&state.snapshot),
                Arc::clone(&state.usb_gate),
            );
        }

        // Wait up to 3s for real USB poller to detect connected G3 V2.0 flash
        let deadline = Instant::now() + Duration::from_secs(3);
        let snap = loop {
            let poll_res = tauri::test::get_ipc_response(
                &webview,
                tauri::webview::InvokeRequest {
                    cmd: "poll_device".into(),
                    callback: tauri::ipc::CallbackFn(10),
                    error: tauri::ipc::CallbackFn(11),
                    url: "http://localhost:1420".parse().unwrap(),
                    body: tauri::ipc::InvokeBody::default(),
                    headers: Default::default(),
                    invoke_key: tauri::test::INVOKE_KEY.to_string(),
                },
            )
            .unwrap();
            let s: ConnectedDeviceSnapshot = poll_res.deserialize().unwrap();
            if s.connected && s.is_v2 && !s.device_id.is_empty() {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for connected G3 V2.0 flash: {:?}",
                s
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        println!("Live polled device: {} ({})", snap.display_model, snap.device_id);

        // Create matching 672-block V2.0 container for the connected model
        let fw_name = format!("{}_V1.00.bin", snap.device_id);
        let tmp_fw = std::env::temp_dir().join(&fw_name);
        std::fs::write(&tmp_fw, make_test_v2_bin(672, &fw_name)).unwrap();

        // Validate via real Tauri IPC
        let val_res = tauri::test::get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: "validate_firmware".into(),
                callback: tauri::ipc::CallbackFn(12),
                error: tauri::ipc::CallbackFn(13),
                url: "http://localhost:1420".parse().unwrap(),
                body: serde_json::json!({ "path": tmp_fw.to_string_lossy() }).into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
        .unwrap();
        let validated: ValidatedFirmwareResponse = val_res.deserialize().unwrap();
        assert_eq!(validated.compatibility, CompatibilityState::Compatible);

        // Listen for flash-progress events
        let events: Arc<Mutex<Vec<FlashProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        app.listen("flash-progress", move |ev| {
            let p: FlashProgress = serde_json::from_str(ev.payload()).unwrap();
            events_cb.lock().unwrap().push(p);
        });

        // Run TWO consecutive dry runs via real camelCase IPC (`firmwarePath`, `dryRun`)
        for run_idx in 1..=2 {
            events.lock().unwrap().clear();
            let start_res = tauri::test::get_ipc_response(
                &webview,
                tauri::webview::InvokeRequest {
                    cmd: "start_flash".into(),
                    callback: tauri::ipc::CallbackFn(20 + run_idx),
                    error: tauri::ipc::CallbackFn(30 + run_idx),
                    url: "http://localhost:1420".parse().unwrap(),
                    body: serde_json::json!({
                        "firmwarePath": tmp_fw.to_string_lossy(),
                        "dryRun": true
                    })
                    .into(),
                    headers: Default::default(),
                    invoke_key: tauri::test::INVOKE_KEY.to_string(),
                },
            );
            assert!(start_res.is_ok(), "start_flash IPC failed on run {run_idx}: {:?}", start_res);

            let wait_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let done = events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|p| matches!(p.stage, FlashStage::Done | FlashStage::Error));
                if done {
                    break;
                }
                assert!(
                    Instant::now() < wait_deadline,
                    "Timed out waiting for flash-progress Done on run {run_idx}; got {} events",
                    events.lock().unwrap().len()
                );
                std::thread::sleep(Duration::from_millis(50));
            }

            let captured = events.lock().unwrap().clone();
            println!(
                "Run {run_idx}: received {} flash-progress events; final={:?}",
                captured.len(),
                captured.last().map(|p| (p.stage, p.percent, &p.message))
            );
            assert!(captured.iter().any(|p| p.stage == FlashStage::Probing));
            assert!(captured.iter().any(|p| p.stage == FlashStage::Erasing));
            assert!(captured.iter().any(|p| p.stage == FlashStage::Writing));
            assert!(captured.iter().any(|p| p.stage == FlashStage::Rebooting));
            let last = captured.last().unwrap();
            assert_eq!(last.stage, FlashStage::Done, "Expected Done, got {:?}", last);
            assert_eq!(last.percent, 100.0);

            // Confirm flashing flag released cleanly
            let poll_after = tauri::test::get_ipc_response(
                &webview,
                tauri::webview::InvokeRequest {
                    cmd: "poll_device".into(),
                    callback: tauri::ipc::CallbackFn(40 + run_idx),
                    error: tauri::ipc::CallbackFn(50 + run_idx),
                    url: "http://localhost:1420".parse().unwrap(),
                    body: tauri::ipc::InvokeBody::default(),
                    headers: Default::default(),
                    invoke_key: tauri::test::INVOKE_KEY.to_string(),
                },
            )
            .unwrap();
            let snap_after: ConnectedDeviceSnapshot = poll_after.deserialize().unwrap();
            assert!(!snap_after.flashing, "flashing lock was not released after run {run_idx}");
        }

        let _ = std::fs::remove_file(&tmp_fw);
    }
}
