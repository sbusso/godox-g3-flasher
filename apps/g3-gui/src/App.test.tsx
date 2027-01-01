import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, act, cleanup } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import App from "./App";
import type {
  ConnectedDeviceSnapshot,
  FlashProgress,
  ValidatedFirmwareResponse,
} from "./types";

type EventHandler<T> = (event: { payload: T }) => void;

const listeners = new Map<string, EventHandler<unknown>[]>();
const invokeMock = vi.fn();
const openDialogMock = vi.fn();
const dragDropHandlers: EventHandler<{ type: string; paths?: string[] }>[] = [];

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (eventName: string, cb: EventHandler<unknown>) => {
    const arr = listeners.get(eventName) ?? [];
    arr.push(cb);
    listeners.set(eventName, arr);
    return () => {
      const list = listeners.get(eventName) ?? [];
      const idx = list.indexOf(cb);
      if (idx >= 0) list.splice(idx, 1);
    };
  }),
}));

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: vi.fn(async (cb: EventHandler<{ type: string; paths?: string[] }>) => {
      dragDropHandlers.push(cb);
      return () => {
        const idx = dragDropHandlers.indexOf(cb);
        if (idx >= 0) dragDropHandlers.splice(idx, 1);
      };
    }),
  }),
}));

vi.mock("@tauri-apps/plugin-dialog", () => ({
  open: (...args: unknown[]) => openDialogMock(...args),
}));

function emitTauriEvent<T>(eventName: string, payload: T) {
  const arr = listeners.get(eventName) ?? [];
  for (const cb of [...arr]) {
    cb({ payload });
  }
}

const UNPLUGGED: ConnectedDeviceSnapshot = {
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

const CONNECTED_IT30PROO: ConnectedDeviceSnapshot = {
  connected: true,
  flashing: false,
  is_v2: true,
  device_id: "iT30ProO",
  display_model: "Godox iT30 Pro (O)",
  path: "DevSrvsID:4300978078",
  vid_pid: "0483:572B",
  manufacturer: "Godox",
  product: "Godox_IAP",
  serial_number: "5762A",
  error: null,
};

const VALID_IT30PROO_FW: ValidatedFirmwareResponse = {
  path: "/tmp/iT30ProO_V1.02.bin",
  summary: {
    filename: "iT30ProO_V1.02.bin",
    format: "v2_container",
    file_size: 688172,
    payload_size: 688128,
    footer_size: 44,
    block_count: 672,
    embedded_name: "iT30ProO_V1.02.bin",
    model_hint: "iT30ProO",
    md5_hex: "0123456789abcdef0123456789abcdef",
    md5_verified: true,
    arm_vector: {
      initial_sp: 0x20010000,
      reset_handler: 0x08004101,
      inferred_base: 0x08004000,
      valid: true,
    },
    warnings: [],
  },
  compatibility: "compatible",
  compatibility_message: "Matched to connected Godox iT30 Pro (O)",
};

describe("Godox G3 Flasher UI", () => {
  beforeEach(() => {
    listeners.clear();
    dragDropHandlers.length = 0;
    invokeMock.mockReset();
    openDialogMock.mockReset();
    Element.prototype.scrollIntoView = vi.fn();
  });

  afterEach(() => {
    cleanup();
  });

  it("shows unplugged upgrade hint, hides idle progress bar, and keeps Flash disabled", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "poll_device") return UNPLUGGED;
      throw new Error(`Unexpected command: ${cmd}`);
    });

    render(<App />);

    expect(await screen.findByText("No flash connected")).toBeTruthy();
    expect(
      screen.getByText(/Power off, hold upgrade button, and connect USB-C/i),
    ).toBeTruthy();
    expect(screen.queryByRole("progressbar")).toBeNull();
    const flashBtn = screen.getByRole("button", { name: /Flash Firmware/i });
    expect((flashBtn as HTMLButtonElement).disabled).toBe(true);
  });

  it("validates firmware via picker, toggles Dry Run, runs Dry Run with progress & UI lock, and populates log drawer", async () => {
    const user = userEvent.setup();
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "poll_device") return CONNECTED_IT30PROO;
      if (cmd === "validate_firmware") {
        expect(args).toEqual({ path: "/tmp/iT30ProO_V1.02.bin" });
        return VALID_IT30PROO_FW;
      }
      if (cmd === "start_flash") {
        return undefined;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });
    openDialogMock.mockResolvedValue("/tmp/iT30ProO_V1.02.bin");

    render(<App />);

    // 1. Live device detected in top hardware strip
    expect(await screen.findByText("Godox iT30 Pro (O)")).toBeTruthy();
    expect(screen.getByText(/G3 V2\.0 · 0483:572B/)).toBeTruthy();

    // 2. Click drop well -> native macOS picker -> manifest renders
    await user.click(screen.getByText(/Choose File…/i));

    expect(await screen.findByText("iT30ProO_V1.02.bin")).toBeTruthy();
    expect(screen.getByText("MD5 Verified")).toBeTruthy();
    expect(screen.getByText("672.0 KB")).toBeTruthy();

    // Contextual primary button names the connected device
    expect(screen.getByRole("button", { name: /Flash iT30 Pro \(O\)/i })).toBeTruthy();

    // 3. Toggle Dry Run ON and verify button switches cleanly
    const dryRunSwitch = screen.getByRole("switch", { name: /Dry Run/i });
    expect(dryRunSwitch.getAttribute("aria-checked")).toBe("false");
    await user.click(dryRunSwitch);
    expect(dryRunSwitch.getAttribute("aria-checked")).toBe("true");

    const runDryBtn = screen.getByRole("button", { name: /Dry Run on iT30 Pro \(O\)/i });
    expect((runDryBtn as HTMLButtonElement).disabled).toBe(false);

    // 4. Click Dry Run -> verifies exact camelCase IPC args & UI lock
    await user.click(runDryBtn);

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("start_flash", {
        firmwarePath: "/tmp/iT30ProO_V1.02.bin",
        dryRun: true,
      });
    });

    expect((dryRunSwitch as HTMLButtonElement).disabled).toBe(true);

    // 5. Simulate Rust backend emitting flash-progress events
    await act(async () => {
      emitTauriEvent<FlashProgress>("flash-progress", {
        stage: "writing",
        block_current: 336,
        block_total: 672,
        bytes_confirmed: 344064,
        bytes_total: 688128,
        percent: 55,
        message: "[Dry Run] Validated block 336/672 (344064 bytes)",
        log_line: "[DRY RUN] Block 336/672 header 00aa5508",
      });
    });

    expect(screen.getByText("Write 336/672")).toBeTruthy();
    expect(screen.getByText("55%")).toBeTruthy();

    await act(async () => {
      emitTauriEvent<FlashProgress>("flash-progress", {
        stage: "done",
        block_current: 672,
        block_total: 672,
        bytes_confirmed: 688128,
        bytes_total: 688128,
        percent: 100,
        message: "[Dry Run] Passed — iT30ProO verified, 672/672 blocks framed, 0 bytes written",
        log_line: "[DRY RUN] Passed in 0.75s — no bytes were written to iT30ProO",
      });
    });

    expect(screen.getByText("100%")).toBeTruthy();
    expect(screen.getByText(/\[Dry Run\] Passed — iT30ProO verified/i)).toBeTruthy();
    expect((dryRunSwitch as HTMLButtonElement).disabled).toBe(false);

    // 6. Collapsible Protocol Log drawer closed by default and opens on click
    const details = document.querySelector("details.log-drawer") as HTMLDetailsElement;
    expect(details.open).toBe(false);
    await user.click(screen.getByText("Protocol Log"));
    expect(details.open).toBe(true);
    expect(
      screen.getByText(/\[DRY RUN\] Passed in 0\.75s — no bytes were written to iT30ProO/i),
    ).toBeTruthy();
  });

  it("blocks flashing when firmware model mismatches connected device", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "poll_device") return CONNECTED_IT30PROO;
      if (cmd === "validate_firmware") {
        return {
          ...VALID_IT30PROO_FW,
          path: "/tmp/iT32_V1.18.bin",
          summary: {
            ...VALID_IT30PROO_FW.summary,
            filename: "iT32_V1.18.bin",
            model_hint: "iT32",
            format: "raw_bin",
            md5_verified: false,
            footer_size: 0,
          },
          compatibility: "mismatch",
          compatibility_message: "Firmware model 'iT32' does not match connected 'iT30ProO'",
        } satisfies ValidatedFirmwareResponse;
      }
      throw new Error(`Unexpected command: ${cmd}`);
    });

    render(<App />);
    expect(await screen.findByText("Godox iT30 Pro (O)")).toBeTruthy();

    await act(async () => {
      for (const h of dragDropHandlers) {
        h({ payload: { type: "drop", paths: ["/tmp/iT32_V1.18.bin"] } });
      }
    });

    expect(
      await screen.findByText("Firmware model 'iT32' does not match connected 'iT30ProO'"),
    ).toBeTruthy();
    const flashBtn = screen.getByRole("button", { name: /Flash Firmware/i });
    expect((flashBtn as HTMLButtonElement).disabled).toBe(true);
  });
});
