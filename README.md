# Godox G3 Flasher

Native Apple Silicon (`arm64`) macOS firmware flasher for **Godox G3 V2.0** flashes (**iT32** and **iT30 Pro** — S/C/N/F/O mounts) with zero Rosetta or external USB driver dependencies.

Links exclusively against native macOS system frameworks (`IOKit`, `AppKit`, `WebKit`, `CoreFoundation`).

## Features

- **Native Apple Silicon (`arm64`)** — Built in Rust + Tauri v2 + React/TypeScript/Tailwind CSS with no Rosetta, Homebrew `libusb`, or kernel extensions required.
- **Hardware-Verified Safety Interlocks** — Live `0xA0 → 0xA1` device identity probing, strict hardware model-ID matching (blocks cross-model misflashing between `iT32` and `iT30Pro*` mounts), `<= 1 MiB` (`0x100000`) image enforcement, and payload MD5 verification on G3 V2.0 containers (`AA 55 66 99 77 88 22 33` magic trailer, 44-byte footer on iT30 Pro `.bin` files).
- **Full G3 V2.0 Protocol Support** — Dynamic `cmd=0x00` erase timeout for large flash chips, `cmd=0x02` start handshake, 1 KiB (`0xFF`-padded) block streaming via `cmd=0x08` + 16 × 65-byte HID reports, 3-report delayed-ACK pipeline support (iT32), and both `0x05` and `0x09` block ACK handling across all iT30 Pro mounts.
- **Safe Dry Run Mode** — Runs the live 4-round `0xA0` hardware handshake, compatibility check, and full 1 KiB block framing/checksumming without erasing or writing flash memory.
- **Minimal Native macOS Utility (`460×540`)** — macOS `Overlay` titlebar, adaptive light/dark mode, 500ms background USB HID polling, Finder drag-and-drop + native macOS file picker, smooth block progress bar, UI lock during flashing, and a collapsible raw protocol log drawer.

## Verified Hardware

- **Godox iT30 Pro (O)** (`0483:572B` · `Godox_IAP` · `iT30ProO`) — tested end-to-end (live erase + 672/672 block write).
- **Godox iT32** (`0483:572B` · `Godox_IAP` · `iT32`) — tested live probe & dry-run IPC pipeline.

## Workspace Architecture

```text
.
├── crates/
│   ├── g3-core/          # Pure Rust HID discovery, firmware validator & G3 V2.0 protocol
│   └── g3-cli/           # Safe read-only CLI (--probe, --validate, --dry-run)
└── apps/
    └── g3-gui/           # Tauri v2 + React + TypeScript + Tailwind CSS macOS app
```

## Quick Start

### Prerequisites
- macOS on Apple Silicon (`arm64`)
- [Rust toolchain](https://rustup.rs/)
- Node.js 20+ (for the Tauri GUI frontend)

### 1. Safely Probe & Validate via CLI
Put your flash into upgrade mode (power off, hold its upgrade button, connect USB-C):

```bash
# Read-only 0xA0 handshake
cargo run -p g3-cli -- --probe -v

# Validate a firmware .bin (size <= 1 MiB, V2.0 footer magic & MD5)
cargo run -p g3-cli -- --validate /path/to/firmware.bin

# Probe connected flash + verify compatibility with firmware
cargo run -p g3-cli -- --probe --validate /path/to/firmware.bin

# Run a safe dry run (live A0 handshake + block framing, 0 bytes written)
cargo run -p g3-cli -- --dry-run /path/to/firmware.bin -v
```

### 2. Run or Bundle the Native macOS App
```bash
cd apps/g3-gui
npm install

# Launch desktop app in dev mode
npm run tauri dev

# Build distributable Apple Silicon .app / .dmg bundle
npm run tauri build
```

> **Note:** After flashing reaches `100%`, unplug the USB-C cable and power on the flash normally (the G3 HID IAP protocol has no host-initiated reboot command while USB remains attached).

### Releases & CI
- Push a version tag (e.g. `git tag v0.1.0 && git push origin v0.1.0`) or manually trigger **Build & Release macOS DMG** in GitHub Actions to build a native `aarch64-apple-darwin` `.dmg` and `g3-cli` tarball on `macos-15`.
- If running an unsigned community `.dmg` build on macOS, clear the quarantine attribute after dragging the app into `/Applications`:
  ```bash
  xattr -cr "/Applications/Godox G3 Flasher.app"
  ```

## Running Tests

```bash
# Rust core + Tauri v2 IPC unit tests
cargo test --workspace

# Frontend React UI tests (Vitest + Testing Library)
npm --prefix apps/g3-gui test

# Optional: live hardware Tauri IPC dry-run test (requires connected G3 V2.0 flash)
cargo test -p g3-gui live_hardware_ipc_dry_run -- --ignored --nocapture
```

## Acknowledgments

Protocol details (G3 V2.0 `0xA0` probe, container trailer format, `cmd=0x00` erase handling, 1 KiB framing, and delayed-ACK pipeline) reference [`shengmojiaogexing/godox-firmware-lab`](https://github.com/shengmojiaogexing/godox-firmware-lab).

## Disclaimer

Flashing firmware carries inherent risk. Always verify you have the exact official `.bin` file for your flash model and mount, and do not disconnect USB-C during erase or write. Use at your own risk.

## License

[MIT](LICENSE)
