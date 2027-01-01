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
  return new Date().toTimeString().slice(0, 8);
}

function stageIndex(stage: FlashStage): number {
  switch (stage) {
    case "probing":
    case "erasing":
      return 0;
    case "writing":
      return 1;
    case "rebooting":
    case "done":
      return 2;
    case "error":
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
      message: dryRun ? "Probing hardware (dry run)…" : "Verifying G3 V2.0 handshake…",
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

  const shortModel = device.display_model.replace(/^Godox\s+/i, "") || device.device_id;
  const progressFraction = Math.min(1, Math.max(0, (progress?.percent ?? 0) / 100));
  const currentStep = progress ? stageIndex(progress.stage) : -1;

  const ledColor = isFlashing
    ? "var(--led-warn)"
    : device.connected && device.is_v2
      ? "var(--led-ok)"
      : device.error
        ? "var(--led-err)"
        : "var(--ink-tertiary)";

  const primaryLabel = (() => {
    if (isFlashing) {
      if (progress?.stage === "erasing") return dryRun ? "Simulating Erase…" : "Erasing Flash…";
      if (progress?.stage === "writing") {
        return dryRun
          ? `Checking ${progress.block_current} / ${progress.block_total}…`
          : `Writing ${progress.block_current} / ${progress.block_total}…`;
      }
      if (progress?.stage === "rebooting") return dryRun ? "Finishing Dry Run…" : "Finalizing…";
      return "Probing…";
    }
    if (dryRun) {
      return canFlash ? `Dry Run on ${shortModel}` : "Run Dry Run";
    }
    return canFlash ? `Flash ${shortModel}` : "Flash Firmware";
  })();

  const hasCompatibilityWarning =
    firmware !== null &&
    (firmware.compatibility === "mismatch" || firmware.compatibility === "unsupported_device");

  return (
    <div className="flex h-full flex-col">
      {/* Native macOS Overlay Titlebar */}
      <header
        data-tauri-drag-region
        className="flex h-[38px] shrink-0 items-center justify-center px-20"
      >
        <span
          data-tauri-drag-region
          className="text-[12.5px] font-semibold tracking-[-0.015em]"
          style={{ color: "var(--ink-secondary)" }}
        >
          Godox G3 Flasher
        </span>
      </header>

      {/* Hardware Connection Strip — hairline bounded, zero nested card box */}
      <section
        aria-label="Connected flash status"
        className="flex shrink-0 items-center gap-3 border-y px-5 py-3"
        style={{
          backgroundColor: "var(--bg-elevated)",
          borderColor: "var(--hairline)",
        }}
      >
        <span
          className="status-led"
          aria-hidden="true"
          style={{
            backgroundColor: ledColor,
            boxShadow:
              device.connected && device.is_v2 && !isFlashing
                ? "0 0 0 3px color-mix(in srgb, var(--led-ok) 18%, transparent)"
                : undefined,
          }}
        />

        {device.connected ? (
          <div className="flex min-w-0 flex-1 items-baseline justify-between gap-3">
            <div className="min-w-0">
              <p className="truncate text-[13.5px] font-semibold tracking-[-0.015em]">
                {device.display_model}
              </p>
              {device.error && (
                <p className="mt-0.5 truncate text-[11px]" style={{ color: "var(--led-err)" }}>
                  {device.error}
                </p>
              )}
            </div>
            <span
              className="mono shrink-0 text-[11px]"
              style={{ color: "var(--ink-secondary)" }}
            >
              {device.is_v2 ? "G3 V2.0" : "Legacy"} · {device.vid_pid}
            </span>
          </div>
        ) : (
          <div className="min-w-0 flex-1">
            <p className="text-[13px] font-medium tracking-[-0.01em]">No flash connected</p>
            <p className="mt-0.5 truncate text-[11.5px]" style={{ color: "var(--ink-secondary)" }}>
              Power off, hold upgrade button, and connect USB-C
            </p>
          </div>
        )}
      </section>

      {/* Main Workspace */}
      <main className="flex min-h-0 flex-1 flex-col justify-between overflow-y-auto px-5 py-4">
        <div className="flex flex-col gap-3.5">
          {/* Firmware Drop Well / Manifest */}
          <section aria-label="Firmware selection">
            {firmware ? (
              <div
                onClick={handleBrowse}
                role="button"
                tabIndex={isFlashing ? -1 : 0}
                onKeyDown={(e) => {
                  if (!isFlashing && (e.key === "Enter" || e.key === " ")) {
                    e.preventDefault();
                    void handleBrowse();
                  }
                }}
                className="rounded-lg border transition-colors"
                style={{
                  backgroundColor: isDragOver ? "var(--accent-wash)" : "var(--bg-elevated)",
                  borderColor: isDragOver
                    ? "var(--accent)"
                    : hasCompatibilityWarning
                      ? "var(--led-err)"
                      : "var(--hairline)",
                  opacity: isFlashing ? 0.65 : 1,
                  cursor: isFlashing ? "not-allowed" : "pointer",
                }}
              >
                {/* File header */}
                <div className="flex items-center justify-between gap-2 px-3.5 py-2.5">
                  <div className="min-w-0">
                    <p className="truncate text-[13px] font-semibold tracking-[-0.01em]">
                      {firmware.summary.filename}
                    </p>
                  </div>
                  {!isFlashing && (
                    <button
                      type="button"
                      onClick={handleClearFirmware}
                      aria-label="Clear selected firmware"
                      className="tactile shrink-0 rounded px-1.5 py-0.5 text-[11px] font-medium"
                      style={{ color: "var(--ink-secondary)" }}
                    >
                      Clear
                    </button>
                  )}
                </div>

                {/* Spec Grid */}
                <div
                  className="grid grid-cols-3 border-t px-3.5 py-2.5"
                  style={{ borderColor: "var(--hairline)" }}
                >
                  <div>
                    <p
                      className="text-[10px] font-medium tracking-[0.04em] uppercase"
                      style={{ color: "var(--ink-tertiary)" }}
                    >
                      Integrity
                    </p>
                    <p className="mt-0.5 flex items-center gap-1.5 text-[12px] font-medium">
                      <span
                        className="inline-block h-1.5 w-1.5 rounded-full"
                        style={{ backgroundColor: "var(--led-ok)" }}
                        aria-hidden="true"
                      />
                      <span>{firmware.summary.md5_verified ? "MD5 Verified" : "Raw Binary"}</span>
                    </p>
                  </div>

                  <div>
                    <p
                      className="text-[10px] font-medium tracking-[0.04em] uppercase"
                      style={{ color: "var(--ink-tertiary)" }}
                    >
                      Payload
                    </p>
                    <p className="mono mt-0.5 text-[12px] font-medium">
                      {formatBytes(firmware.summary.payload_size)}
                    </p>
                  </div>

                  <div>
                    <p
                      className="text-[10px] font-medium tracking-[0.04em] uppercase"
                      style={{ color: "var(--ink-tertiary)" }}
                    >
                      Target
                    </p>
                    <p
                      className="mono mt-0.5 truncate text-[12px] font-medium"
                      style={{
                        color: hasCompatibilityWarning
                          ? "var(--led-err)"
                          : firmware.compatibility === "compatible"
                            ? "var(--led-ok)"
                            : "var(--ink-primary)",
                      }}
                    >
                      {firmware.summary.model_hint}
                    </p>
                  </div>
                </div>

                {/* Checksum / Footer line */}
                <div
                  className="flex items-center justify-between gap-2 border-t px-3.5 py-2 text-[11px]"
                  style={{ borderColor: "var(--hairline)", color: "var(--ink-tertiary)" }}
                >
                  <span className="mono truncate select-text">
                    MD5 {firmware.summary.md5_hex.slice(0, 16)}…
                  </span>
                  <span className="mono shrink-0">
                    {firmware.summary.block_count} blocks
                    {firmware.summary.footer_size > 0
                      ? ` · ${firmware.summary.footer_size}B trailer`
                      : ""}
                  </span>
                </div>

                {/* Surface compatibility message ONLY on mismatch / unsupported */}
                {hasCompatibilityWarning && firmware.compatibility_message && (
                  <div
                    className="border-t px-3.5 py-2 text-[11.5px] font-medium"
                    style={{
                      borderColor: "var(--hairline)",
                      backgroundColor: "var(--err-wash)",
                      color: "var(--led-err)",
                    }}
                  >
                    {firmware.compatibility_message}
                  </div>
                )}
              </div>
            ) : (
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
                className="drop-well tactile flex min-h-[156px] flex-col items-center justify-center rounded-lg border border-dashed px-5 py-5 text-center outline-none focus-visible:ring-2"
                style={{
                  backgroundColor: isDragOver ? "var(--accent-wash)" : "var(--bg-well)",
                  borderColor: isDragOver
                    ? "var(--accent)"
                    : firmwareError
                      ? "var(--led-err)"
                      : "var(--hairline-strong)",
                  cursor: isFlashing ? "not-allowed" : "pointer",
                }}
              >
                <p className="text-[13.5px] font-medium tracking-[-0.01em]">
                  {isDragOver ? "Release to inspect firmware" : "Drop a .bin firmware file here"}
                </p>
                <p className="mt-1 text-[11.5px]" style={{ color: "var(--ink-secondary)" }}>
                  Godox iT32 or iT30 Pro · max 1 MB
                </p>

                <span className="mac-btn-secondary mt-3.5 inline-flex h-7 items-center rounded-md px-3 text-[12px] font-medium">
                  Choose File…
                </span>

                {firmwareError && (
                  <p
                    className="mt-3 max-w-full rounded px-2.5 py-1 text-[11.5px] font-medium"
                    style={{ backgroundColor: "var(--err-wash)", color: "var(--led-err)" }}
                  >
                    {firmwareError}
                  </p>
                )}
              </div>
            )}
          </section>

          {/* Precision Progress Readout — appears cleanly when active, done, or errored */}
          {progress && (
            <section
              aria-label="Flashing progress"
              className="flex flex-col gap-2 rounded-lg border px-3.5 py-3"
              style={{
                backgroundColor: "var(--bg-elevated)",
                borderColor:
                  progress.stage === "error" ? "var(--led-err)" : "var(--hairline)",
              }}
            >
              <div className="flex items-center justify-between text-[11.5px]">
                <div className="flex items-center gap-1.5 font-medium">
                  {["Erase", "Write", "Done"].map((label, idx) => {
                    const active = currentStep === idx && progress.stage !== "done";
                    const complete =
                      progress.stage === "done" || (currentStep > idx && progress.stage !== "error");
                    return (
                      <span key={label} className="inline-flex items-center gap-1.5">
                        {idx > 0 && (
                          <span style={{ color: "var(--ink-tertiary)" }} aria-hidden="true">
                            /
                          </span>
                        )}
                        <span
                          className={label === "Write" ? "mono" : undefined}
                          style={{
                            color:
                              progress.stage === "error" && active
                                ? "var(--led-err)"
                                : active
                                  ? "var(--ink-primary)"
                                  : complete
                                    ? "var(--led-ok)"
                                    : "var(--ink-tertiary)",
                          }}
                        >
                          {label === "Write" &&
                          (progress.stage === "writing" || progress.block_current > 0)
                            ? `Write ${progress.block_current}/${progress.block_total}`
                            : label}
                        </span>
                      </span>
                    );
                  })}
                </div>
                <span
                  className="mono text-[11.5px] font-medium"
                  style={{ color: "var(--ink-secondary)" }}
                >
                  {Math.round(progress.percent)}%
                </span>
              </div>

              <div
                role="progressbar"
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={Math.round(progress.percent)}
                className="h-[3px] w-full overflow-hidden rounded-full"
                style={{ backgroundColor: "var(--bg-control)" }}
              >
                <div
                  className="progress-bar-fill h-full w-full rounded-full"
                  style={{
                    transform: `scaleX(${progressFraction})`,
                    backgroundColor:
                      progress.stage === "error"
                        ? "var(--led-err)"
                        : progress.stage === "done"
                          ? "var(--led-ok)"
                          : "var(--accent)",
                  }}
                />
              </div>

              <p
                className="text-[11.5px] leading-snug"
                style={{
                  color:
                    progress.stage === "error"
                      ? "var(--led-err)"
                      : progress.stage === "done"
                        ? "var(--led-ok)"
                        : "var(--ink-secondary)",
                }}
              >
                {progress.message}
              </p>
            </section>
          )}
        </div>

        {/* Controls + Collapsible Protocol Log */}
        <div className="mt-4 flex flex-col gap-3">
          {/* Action Block */}
          <section className="flex flex-col gap-2.5">
            <div className="flex items-center justify-between">
              <span
                id="dry-run-label"
                className="flex cursor-pointer items-baseline gap-2"
                onClick={() => {
                  if (!isFlashing) setDryRun((v) => !v);
                }}
              >
                <span className="text-[12.5px] font-medium">Dry Run</span>
                <span className="text-[11px]" style={{ color: "var(--ink-tertiary)" }}>
                  Verify without erasing
                </span>
              </span>

              <button
                type="button"
                role="switch"
                aria-checked={dryRun}
                aria-labelledby="dry-run-label"
                disabled={isFlashing}
                onClick={() => setDryRun((v) => !v)}
                className="relative inline-flex h-[18px] w-[32px] shrink-0 cursor-pointer items-center rounded-full border p-[2px] disabled:cursor-not-allowed disabled:opacity-45"
                style={{
                  backgroundColor: dryRun ? "var(--accent)" : "var(--bg-control)",
                  borderColor: dryRun ? "transparent" : "var(--hairline-strong)",
                  transition:
                    "background-color 160ms var(--ease-out), border-color 160ms var(--ease-out)",
                }}
              >
                <span
                  aria-hidden="true"
                  className="pointer-events-none block h-[12px] w-[12px] rounded-full bg-white shadow-xs"
                  style={{
                    transform: dryRun ? "translateX(14px)" : "translateX(0px)",
                    transition: "transform 160ms var(--ease-out)",
                  }}
                />
              </button>
            </div>

            <button
              type="button"
              disabled={!canFlash}
              onClick={handleFlash}
              className={`tactile flex h-9 w-full items-center justify-center gap-2 rounded-lg text-[13px] font-medium tracking-[-0.01em] disabled:cursor-not-allowed disabled:opacity-40 ${
                dryRun ? "mac-btn-secondary" : "mac-btn-primary"
              }`}
            >
              {isFlashing && (
                <svg
                  className="spinner h-3.5 w-3.5"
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
              <span>{primaryLabel}</span>
            </button>
          </section>

          {/* Collapsible Raw Protocol Log (closed by default, hairline separated) */}
          <details
            className="log-drawer border-t pt-2.5"
            style={{ borderColor: "var(--hairline)" }}
          >
            <summary
              className="text-[11.5px] font-medium"
              style={{ color: "var(--ink-secondary)" }}
            >
              <svg
                className="chevron h-3 w-3 shrink-0"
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
              <span className="mono ml-auto text-[10.5px]" style={{ color: "var(--ink-tertiary)" }}>
                {logs.length}
              </span>
            </summary>

            <div className="mt-2 flex flex-col gap-1.5">
              <div
                className="log-console mono h-[84px] overflow-y-auto rounded-md border px-2.5 py-1.5 text-[10.5px] leading-[1.45]"
                style={{ borderColor: "var(--hairline)" }}
              >
                {logs.length === 0 ? (
                  <span style={{ color: "var(--ink-tertiary)" }}>No protocol events yet.</span>
                ) : (
                  logs.map((line, i) => (
                    <div key={i} className="break-all" style={{ color: "var(--ink-secondary)" }}>
                      {line}
                    </div>
                  ))
                )}
                <div ref={logEndRef} />
              </div>

              {logs.length > 0 && (
                <div className="flex justify-end gap-3">
                  <button
                    type="button"
                    onClick={() => setLogs([])}
                    className="tactile text-[11px] font-medium"
                    style={{ color: "var(--ink-tertiary)" }}
                  >
                    Clear
                  </button>
                  <button
                    type="button"
                    onClick={handleCopyLogs}
                    className="tactile text-[11px] font-medium"
                    style={{ color: "var(--accent)" }}
                  >
                    {copiedLogs ? "Copied" : "Copy"}
                  </button>
                </div>
              )}
            </div>
          </details>
        </div>
      </main>
    </div>
  );
}
