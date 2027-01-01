import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open } from "@tauri-apps/plugin-dialog";
import type {
  ConnectedDeviceSnapshot,
  FlashProgress,
  FlashStage,
  ValidatedFirmwareResponse,
} from "./types";

const INITIAL_DEVICE: ConnectedDeviceSnapshot = {
  connected: false,
  flashing: false,
  is_v2: false,
  device_id: "",
  display_model: "",
  path: "",
  vid_pid: "",
  manufacturer: "",
  product: "",
  serial_number: "",
  error: null,
};

function formatBytes(bytes: number): string {
  if (bytes >= 1024) {
    return `${(bytes / 1024).toFixed(1)} KB`;
  }
  return `${bytes} B`;
}

function formatTimestamp(): string {
  const d = new Date();
  return d.toTimeString().slice(0, 8);
}

function stageStepIndex(stage: FlashStage | null): number {
  switch (stage) {
    case "probing":
    case "erasing":
      return 0;
    case "writing":
      return 1;
    case "rebooting":
    case "done":
      return 2;
    default:
      return -1;
  }
}

export default function App() {
  const [device, setDevice] = useState<ConnectedDeviceSnapshot>(INITIAL_DEVICE);
  const [firmware, setFirmware] = useState<ValidatedFirmwareResponse | null>(null);
  const [firmwareError, setFirmwareError] = useState<string | null>(null);
  const [isDragOver, setIsDragOver] = useState(false);
  const [dryRun, setDryRun] = useState(false);
  const [isFlashing, setIsFlashing] = useState(false);
  const [progress, setProgress] = useState<FlashProgress | null>(null);
  const [logs, setLogs] = useState<string[]>([]);
  const [copiedLogs, setCopiedLogs] = useState(false);

  const pollInFlight = useRef(false);
  const isFlashingRef = useRef(false);
  const firmwarePathRef = useRef<string | null>(null);
  const lastDeviceSigRef = useRef<string>("");
  const logEndRef = useRef<HTMLDivElement | null>(null);

  isFlashingRef.current = isFlashing;
  firmwarePathRef.current = firmware?.path ?? null;

  const appendLog = useCallback((line: string) => {
    const stamped = `[${formatTimestamp()}] ${line}`;
    setLogs((prev) => {
      const next = prev.length >= 250 ? prev.slice(-249) : prev;
      return [...next, stamped];
    });
  }, []);

  const validatePath = useCallback(
    async (filePath: string) => {
      if (isFlashingRef.current) return;
      try {
        const res = await invoke<ValidatedFirmwareResponse>("validate_firmware", {
          path: filePath,
        });
        setFirmware(res);
        setFirmwareError(null);
        setProgress(null);
        appendLog(
          `Loaded ${res.summary.filename} (${res.summary.payload_size} B, ${res.summary.block_count} blocks, MD5 ${res.summary.md5_hex.slice(0, 12)}…)`,
        );
      } catch (err) {
        const msg = typeof err === "string" ? err : String(err);
        setFirmware(null);
        setFirmwareError(msg);
        setProgress(null);
        appendLog(`Validation failed: ${msg}`);
      }
    },
    [appendLog],
  );

  // Live USB HID status: push events from background poller + 500ms snapshot sync
  useEffect(() => {
    let active = true;
    let unlistenStatus: (() => void) | undefined;

    const applySnapshot = async (snap: ConnectedDeviceSnapshot) => {
      if (!active) return;
      setDevice(snap);

      // Re-evaluate firmware compatibility whenever device connection/identity changes
      const sig = `${snap.connected}:${snap.is_v2}:${snap.device_id}:${snap.path}`;
      if (sig !== lastDeviceSigRef.current) {
        lastDeviceSigRef.current = sig;
        if (snap.connected && snap.is_v2 && snap.device_id) {
          appendLog(`Connected ${snap.display_model} [${snap.device_id}] (${snap.vid_pid})`);
        } else if (snap.connected && snap.error) {
          appendLog(`HID detected (${snap.vid_pid}) — ${snap.error}`);
        }
        if (firmwarePathRef.current && !isFlashingRef.current) {
          try {
            const refreshed = await invoke<ValidatedFirmwareResponse>("validate_firmware", {
              path: firmwarePathRef.current,
            });
            if (active) setFirmware(refreshed);
          } catch {
            // Keep existing state if file vanished
          }
        }
      }
    };

    const poll = async () => {
      if (!active || pollInFlight.current) return;
      pollInFlight.current = true;
      try {
        const snap = await invoke<ConnectedDeviceSnapshot>("poll_device");
        await applySnapshot(snap);
      } catch {
        // Ignore transient poll errors
      } finally {
        pollInFlight.current = false;
      }
    };

    listen<ConnectedDeviceSnapshot>("device-status", (event) => {
      if (active) {
        void applySnapshot(event.payload);
      }
    })
      .then((fn) => {
        if (!active) {
          fn();
        } else {
          unlistenStatus = fn;
        }
      })
      .catch(() => {});

    void poll();
    const timer = window.setInterval(poll, 500);
    return () => {
      active = false;
      window.clearInterval(timer);
      unlistenStatus?.();
    };
  }, [appendLog]);

  // Listen to native Tauri drag-and-drop events
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    getCurrentWebview()
      .onDragDropEvent((event) => {
        if (disposed) return;
        if (isFlashingRef.current) {
          setIsDragOver(false);
          return;
        }
        if (event.payload.type === "enter" || event.payload.type === "over") {
          setIsDragOver(true);
        } else if (event.payload.type === "leave") {
          setIsDragOver(false);
        } else if (event.payload.type === "drop") {
          setIsDragOver(false);
          const first = event.payload.paths[0];
          if (first) {
            void validatePath(first);
          }
        }
      })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlisten = fn;
        }
      })
      .catch(() => {});

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [validatePath]);

  // Listen to background Rust `flash-progress` events
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    listen<FlashProgress>("flash-progress", (event) => {
      if (disposed) return;
      const p = event.payload;
      setProgress(p);
      if (p.log_line) {
        appendLog(p.log_line);
      }
      if (p.stage === "done" || p.stage === "error") {
        setIsFlashing(false);
      }
    })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlisten = fn;
        }
      })
      .catch(() => {});

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [appendLog]);

  // Auto-scroll protocol log drawer
  useEffect(() => {
    logEndRef.current?.scrollIntoView({ block: "end" });
  }, [logs]);

  const handleBrowse = async () => {
    if (isFlashing) return;
    try {
      const selected = await open({
        multiple: false,
        title: "Select Godox G3 Firmware (.bin)",
        filters: [{ name: "Godox Firmware", extensions: ["bin"] }],
      });
      const chosen =
        typeof selected === "string"
          ? selected
          : Array.isArray(selected) && typeof selected[0] === "string"
            ? selected[0]
            : null;
      if (chosen && chosen.length > 0) {
        await validatePath(chosen);
      }
    } catch (err) {
      appendLog(`File picker error: ${String(err)}`);
    }
  };

  const handleClearFirmware = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (isFlashing) return;
    setFirmware(null);
    setFirmwareError(null);
    setProgress(null);
  };

  const handleFlash = async () => {
    if (!firmware || isFlashing) return;
    setIsFlashing(true);
    setProgress({
      stage: "probing",
      block_current: 0,
      block_total: firmware.summary.block_count,
      bytes_confirmed: 0,
      bytes_total: firmware.summary.payload_size,
      percent: 2,
      message: dryRun ? "Starting dry run..." : "Starting G3 V2.0 handshake...",
      log_line: null,
    });

    try {
      await invoke("start_flash", {
        firmwarePath: firmware.path,
        dryRun,
      });
    } catch (err) {
      const msg = typeof err === "string" ? err : String(err);
      setIsFlashing(false);
      setProgress({
        stage: "error",
        block_current: 0,
        block_total: firmware.summary.block_count,
        bytes_confirmed: 0,
        bytes_total: firmware.summary.payload_size,
        percent: 0,
        message: msg,
        log_line: null,
      });
      appendLog(`Failed to start flash: ${msg}`);
    }
  };

  const handleCopyLogs = async () => {
    try {
      await navigator.clipboard.writeText(logs.join("\n"));
      setCopiedLogs(true);
      window.setTimeout(() => setCopiedLogs(false), 1400);
    } catch {
      // Ignore clipboard permission errors
    }
  };

  const canFlash =
    !isFlashing &&
    device.connected &&
    device.is_v2 &&
    device.device_id.length > 0 &&
    firmware !== null &&
    firmware.compatibility === "compatible";

  const activeStep = stageStepIndex(progress?.stage ?? null);
  const progressFraction = Math.min(1, Math.max(0, (progress?.percent ?? 0) / 100));

  const buttonLabel = (() => {
    if (isFlashing) {
      if (progress?.stage === "erasing") return dryRun ? "Simulating Erase…" : "Erasing Flash…";
      if (progress?.stage === "writing") {
        return dryRun
          ? `Validating ${progress.block_current}/${progress.block_total}…`
          : `Writing ${progress.block_current}/${progress.block_total}…`;
      }
      if (progress?.stage === "rebooting") return dryRun ? "Finishing Dry Run…" : "Rebooting…";
      return "Probing Device…";
    }
    return dryRun ? "Run Dry Run (No Write)" : "Flash Firmware";
  })();

  return (
    <div className="flex h-full flex-col">
      {/* Native macOS Overlay titlebar drag strip */}
      <header
        data-tauri-drag-region
        className="flex h-[34px] shrink-0 items-center justify-center px-20"
      >
        <span
          data-tauri-drag-region
          className="text-[12.5px] font-medium tracking-[-0.01em]"
          style={{ color: "var(--text-secondary)" }}
        >
          Godox G3 Flasher
        </span>
      </header>

      <main className="flex min-h-0 flex-1 flex-col gap-2.5 overflow-y-auto px-5 pb-3.5 pt-0.5">
        {/* 1. Live USB HID Device Status Card */}
        <section
          aria-label="Connected flash status"
          className="mac-card flex shrink-0 items-center gap-3 rounded-xl px-3.5 py-2.5"
        >
          <span
            className="relative flex h-2.5 w-2.5 shrink-0 items-center justify-center"
            aria-hidden="true"
          >
            <span
              className="h-2.5 w-2.5 rounded-full"
              style={{
                backgroundColor: isFlashing
                  ? "var(--warn)"
                  : device.connected && device.is_v2
                    ? "var(--ok)"
                    : device.error
                      ? "var(--err)"
                      : "var(--text-tertiary)",
              }}
            />
          </span>

          {device.connected ? (
            <div className="min-w-0 flex-1">
              <div className="flex items-center justify-between gap-2">
                <span className="truncate text-[13.5px] font-semibold tracking-[-0.01em]">
                  {device.display_model}
                </span>
                <span
                  className="shrink-0 rounded-md px-1.5 py-0.5 font-mono text-[10.5px] font-medium"
                  style={{
                    backgroundColor: device.is_v2 ? "var(--ok-bg)" : "var(--warn-bg)",
                    color: device.is_v2 ? "var(--ok)" : "var(--warn)",
                  }}
                >
                  {device.is_v2 ? "G3 V2.0" : "Legacy"}
                </span>
              </div>
              <p
                className="mt-0.5 truncate font-mono text-[11px]"
                style={{ color: device.error ? "var(--err)" : "var(--text-secondary)" }}
              >
                {device.error
                  ? device.error
                  : `${device.device_id || device.product} · USB ${device.vid_pid}`}
              </p>
            </div>
          ) : (
            <div className="min-w-0 flex-1">
              <p className="truncate text-[12.5px] font-medium">No Flash Detected</p>
              <p
                className="mt-0.5 truncate text-[11.5px]"
                style={{ color: "var(--text-secondary)" }}
              >
                Power off flash, hold upgrade button &amp; connect USB-C
              </p>
            </div>
          )}
        </section>

        {/* 2. Drag-and-Drop Firmware Dropzone + Validation Badge */}
        <section aria-label="Firmware selection" className="flex flex-col">
          <div
            role="button"
            tabIndex={isFlashing ? -1 : 0}
            data-locked={isFlashing ? "true" : "false"}
            onClick={handleBrowse}
            onKeyDown={(e) => {
              if (!isFlashing && (e.key === "Enter" || e.key === " ")) {
                e.preventDefault();
                void handleBrowse();
              }
            }}
            className="dropzone-idle pressable relative flex min-h-[118px] flex-col justify-center rounded-xl border border-dashed px-4 py-2.5 text-left outline-none focus-visible:ring-2"
            style={{
              backgroundColor: isDragOver ? "var(--accent-soft)" : "var(--bg-surface)",
              borderColor: isDragOver
                ? "var(--accent)"
                : firmwareError
                  ? "var(--err)"
                  : firmware?.compatibility === "mismatch"
                    ? "var(--warn)"
                    : "var(--border-strong)",
              opacity: isFlashing ? 0.65 : 1,
              cursor: isFlashing ? "not-allowed" : "pointer",
            }}
          >
            {firmware ? (
              <div className="flex flex-col gap-2">
                <div className="flex items-start justify-between gap-2">
                  <div className="min-w-0">
                    <p className="truncate text-[13.5px] font-semibold tracking-[-0.01em]">
                      {firmware.summary.filename}
                    </p>
                    <p
                      className="mt-0.5 font-mono text-[11px] tabular-nums"
                      style={{ color: "var(--text-secondary)" }}
                    >
                      {formatBytes(firmware.summary.payload_size)} · {firmware.summary.block_count}{" "}
                      blocks
                      {firmware.summary.footer_size > 0
                        ? ` · ${firmware.summary.footer_size} B footer`
                        : ""}
                    </p>
                  </div>
                  {!isFlashing && (
                    <button
                      type="button"
                      onClick={handleClearFirmware}
                      aria-label="Clear selected firmware"
                      className="pressable rounded-md px-1.5 py-0.5 text-[11px] font-medium"
                      style={{
                        backgroundColor: "var(--bg-subtle)",
                        color: "var(--text-secondary)",
                      }}
                    >
                      Clear
                    </button>
                  )}
                </div>

                {/* Validation Badge */}
                <div className="flex flex-wrap items-center gap-1.5">
                  <span
                    className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[11px] font-medium"
                    style={{
                      backgroundColor: "var(--ok-bg)",
                      color: "var(--ok)",
                    }}
                  >
                    <svg className="h-3 w-3" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                      <path
                        d="M3.5 8.5L6.5 11.5L12.5 4.5"
                        stroke="currentColor"
                        strokeWidth="1.8"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      />
                    </svg>
                    {firmware.summary.md5_verified
                      ? "MD5 Verified · V2.0 Container"
                      : "Valid Raw G3 Binary"}
                  </span>

                  <span
                    className="rounded-md px-1.5 py-0.5 font-mono text-[10.5px]"
                    style={{
                      backgroundColor: "var(--bg-subtle)",
                      color: "var(--text-secondary)",
                    }}
                  >
                    {firmware.summary.model_hint}
                  </span>
                </div>

                <div
                  className="flex items-center justify-between gap-2 text-[11px]"
                  style={{ color: "var(--text-tertiary)" }}
                >
                  <span className="truncate font-mono select-text">
                    MD5 {firmware.summary.md5_hex}
                  </span>
                </div>

                {firmware.compatibility_message && (
                  <p
                    className="rounded-lg px-2.5 py-1.5 text-[11.5px] font-medium"
                    style={{
                      backgroundColor:
                        firmware.compatibility === "compatible"
                          ? "var(--ok-bg)"
                          : firmware.compatibility === "mismatch"
                            ? "var(--err-bg)"
                            : "var(--warn-bg)",
                      color:
                        firmware.compatibility === "compatible"
                          ? "var(--ok)"
                          : firmware.compatibility === "mismatch"
                            ? "var(--err)"
                            : "var(--warn)",
                    }}
                  >
                    {firmware.compatibility_message}
                  </p>
                )}
              </div>
            ) : (
              <div className="flex flex-col items-center justify-center py-2 text-center">
                <div
                  className="mb-2 flex h-9 w-9 items-center justify-center rounded-xl"
                  style={{
                    backgroundColor: firmwareError ? "var(--err-bg)" : "var(--bg-subtle)",
                    color: firmwareError ? "var(--err)" : "var(--text-secondary)",
                  }}
                >
                  <svg className="h-4.5 w-4.5" viewBox="0 0 20 20" fill="none" aria-hidden="true">
                    <path
                      d="M10 3.5V12.5M10 3.5L6.5 7M10 3.5L13.5 7M4 13.5V15C4 15.83 4.67 16.5 5.5 16.5H14.5C15.33 16.5 16 15.83 16 15V13.5"
                      stroke="currentColor"
                      strokeWidth="1.6"
                      strokeLinecap="round"
                      strokeLinejoin="round"
                    />
                  </svg>
                </div>
                <p className="text-[13px] font-medium">
                  {isDragOver ? "Release to load firmware" : "Drop .bin firmware here"}
                </p>
                <p className="mt-0.5 text-[11.5px]" style={{ color: "var(--text-secondary)" }}>
                  or click to choose · iT32 &amp; iT30 Pro (≤ 1 MB)
                </p>
                {firmwareError && (
                  <p
                    className="mt-2 max-w-full rounded-lg px-2.5 py-1 text-[11px] font-medium"
                    style={{ backgroundColor: "var(--err-bg)", color: "var(--err)" }}
                  >
                    {firmwareError}
                  </p>
                )}
              </div>
            )}
          </div>
        </section>

        {/* 3. Smooth Stage Progress Card */}
        <section
          aria-label="Flashing progress"
          className="mac-card flex shrink-0 flex-col gap-1.5 rounded-xl px-3.5 py-2.5"
        >
          <div className="flex items-center justify-between text-[11.5px]">
            <div className="flex items-center gap-1.5 font-medium">
              {["Erasing", "Writing", "Rebooting"].map((label, idx) => {
                const isActive = activeStep === idx && progress?.stage !== "done";
                const isComplete =
                  progress?.stage === "done" || (activeStep > idx && progress?.stage !== "error");
                return (
                  <span key={label} className="inline-flex items-center gap-1.5">
                    {idx > 0 && (
                      <span style={{ color: "var(--text-tertiary)" }} aria-hidden="true">
                        →
                      </span>
                    )}
                    <span
                      style={{
                        color:
                          progress?.stage === "error" && isActive
                            ? "var(--err)"
                            : isActive
                              ? "var(--accent)"
                              : isComplete
                                ? "var(--ok)"
                                : "var(--text-tertiary)",
                      }}
                    >
                      {label === "Writing" &&
                      progress &&
                      (progress.stage === "writing" || progress.block_current > 0)
                        ? `Writing ${progress.block_current}/${progress.block_total}`
                        : label}
                    </span>
                  </span>
                );
              })}
            </div>
            <span
              className="font-mono text-[11px] font-medium tabular-nums"
              style={{ color: "var(--text-secondary)" }}
            >
              {progress ? `${Math.round(progress.percent)}%` : "Idle"}
            </span>
          </div>

          <div
            role="progressbar"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(progress?.percent ?? 0)}
            className="h-1.5 w-full overflow-hidden rounded-full"
            style={{ backgroundColor: "var(--bg-subtle)" }}
          >
            <div
              className="progress-fill h-full w-full rounded-full"
              style={{
                transform: `scaleX(${progressFraction})`,
                backgroundColor:
                  progress?.stage === "error"
                    ? "var(--err)"
                    : progress?.stage === "done"
                      ? "var(--ok)"
                      : "var(--accent)",
              }}
            />
          </div>

          <p
            className="truncate text-[11.5px]"
            style={{
              color:
                progress?.stage === "error"
                  ? "var(--err)"
                  : progress?.stage === "done"
                    ? "var(--ok)"
                    : "var(--text-secondary)",
            }}
          >
            {progress
              ? progress.message
              : isFlashing
                ? "Do not disconnect USB-C during flashing"
                : "Ready to flash when device and firmware match"}
          </p>
        </section>

        {/* 4. Dry Run Toggle + Primary Flash Action */}
        <section className="flex shrink-0 flex-col gap-2">
          <div className="flex items-center justify-between px-0.5">
            <span
              id="dry-run-label"
              className="flex cursor-pointer flex-col"
              onClick={() => {
                if (!isFlashing) setDryRun((v) => !v);
              }}
            >
              <span className="text-[12.5px] font-medium">Dry Run</span>
              <span className="text-[11px]" style={{ color: "var(--text-secondary)" }}>
                Probe hardware &amp; verify framing without erasing flash
              </span>
            </span>
            <button
              type="button"
              role="switch"
              aria-checked={dryRun}
              aria-labelledby="dry-run-label"
              disabled={isFlashing}
              onClick={() => setDryRun((v) => !v)}
              className="relative inline-flex h-[20px] w-[34px] shrink-0 cursor-pointer items-center rounded-full border p-[2px] disabled:cursor-not-allowed disabled:opacity-45"
              style={{
                backgroundColor: dryRun ? "var(--accent)" : "var(--bg-subtle)",
                borderColor: dryRun ? "transparent" : "var(--border-strong)",
                transition: "background-color 180ms var(--ease-out), border-color 180ms var(--ease-out)",
              }}
            >
              <span
                aria-hidden="true"
                className="pointer-events-none block h-[14px] w-[14px] rounded-full bg-white shadow-xs"
                style={{
                  transform: dryRun ? "translateX(14px)" : "translateX(0px)",
                  transition: "transform 180ms var(--ease-out)",
                }}
              />
            </button>
          </div>

          <button
            type="button"
            disabled={!canFlash}
            onClick={handleFlash}
            className="pressable primary-btn flex h-10 w-full items-center justify-center gap-2 rounded-xl text-[13.5px] font-semibold tracking-[-0.01em] disabled:cursor-not-allowed disabled:opacity-40"
          >
            {isFlashing && (
              <svg
                className="spinner h-4 w-4"
                viewBox="0 0 16 16"
                fill="none"
                aria-hidden="true"
              >
                <circle
                  cx="8"
                  cy="8"
                  r="6"
                  stroke="currentColor"
                  strokeOpacity="0.28"
                  strokeWidth="2"
                />
                <path
                  d="M14 8a6 6 0 0 0-6-6"
                  stroke="currentColor"
                  strokeWidth="2"
                  strokeLinecap="round"
                />
              </svg>
            )}
            <span>{buttonLabel}</span>
          </button>
        </section>

        {/* 5. Collapsible Raw Protocol Log Drawer (closed by default) */}
        <details className="log-drawer mac-card mt-auto rounded-xl px-3 py-2">
          <summary className="text-[12px] font-medium" style={{ color: "var(--text-secondary)" }}>
            <svg
              className="chevron h-3.5 w-3.5 shrink-0"
              viewBox="0 0 16 16"
              fill="none"
              aria-hidden="true"
            >
              <path
                d="M4 6L8 10L12 6"
                stroke="currentColor"
                strokeWidth="1.6"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
            <span>Protocol Log</span>
            <span
              className="ml-auto rounded px-1.5 py-0.5 font-mono text-[10px] tabular-nums"
              style={{ backgroundColor: "var(--bg-subtle)", color: "var(--text-tertiary)" }}
            >
              {logs.length}
            </span>
          </summary>

          <div className="mt-2 flex flex-col gap-1.5">
            <div className="log-scroll h-[72px] overflow-y-auto rounded-lg px-2.5 py-1.5 font-mono text-[10.5px] leading-[1.45]">
              {logs.length === 0 ? (
                <span style={{ color: "var(--text-tertiary)" }}>
                  No protocol events recorded yet.
                </span>
              ) : (
                logs.map((line, i) => (
                  <div key={i} className="break-all" style={{ color: "var(--text-secondary)" }}>
                    {line}
                  </div>
                ))
              )}
              <div ref={logEndRef} />
            </div>

            {logs.length > 0 && (
              <div className="flex justify-end gap-2">
                <button
                  type="button"
                  onClick={() => setLogs([])}
                  className="pressable text-[10.5px] font-medium"
                  style={{ color: "var(--text-tertiary)" }}
                >
                  Clear
                </button>
                <button
                  type="button"
                  onClick={handleCopyLogs}
                  className="pressable text-[10.5px] font-medium"
                  style={{ color: "var(--accent)" }}
                >
                  {copiedLogs ? "Copied" : "Copy Log"}
                </button>
              </div>
            )}
          </div>
        </details>
      </main>
    </div>
  );
}
