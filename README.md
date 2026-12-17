# tapo-tray

Minimal-idle native Windows 10/11 system tray controller for **TP-Link Tapo L530E** (including HW v3.40) smart bulbs over LAN.

No Home Assistant, no CLI, no browser/Electron/WebView2 runtime, no static IPs, and zero listening network ports.

## Features

- **Minimal Idle Footprint**: ~3–6 MB RAM, 0.0% idle CPU.
  - Pure blocking Win32 `GetMessageW` event loop with zero background polling timers.
  - Control window is created on demand and destroyed completely (`DestroyWindow`) on close.
  - Single-threaded lazy Tokio worker drops idle HTTP pools after 60s and trims the Windows working set.
- **OpenRGB-Style System Tray**:
  - **Right-click tray icon**: `Open Controls`, `All Lights On`, `All Lights Off`, `Presets` submenu, per-group submenus (`Turn On` / `Turn Off` / `Toggle` / `Presets`), per-bulb live status & toggles, `Rediscover Bulbs`, `Credentials...`, `Start with Windows`, `Quit`.
  - **Left-click / double-click tray icon**: Opens or closes the compact native Win32 control window.
- **Full L530E Control Surface**:
  - Target `All Bulbs`, user-defined **Bulb Groups** (via `Groups...`), or individual bulbs.
  - Power (`Turn On`, `Turn Off`, `Toggle`), debounced Brightness (`1–100%`) and Color Temperature (`2500K–6500K`) sliders with anti-rubberband sync, Full RGB (`ChooseColorW` native picker + `#RRGGBB` input + live swatch), and customizable Quick Presets (`Warm`, `Daylight`, `Dim`, `Focus`, plus save/delete).
- **Self-Healing Dynamic LAN Discovery**:
  - Tracks bulbs permanently by hardware `device_id`, caching last-known IPs in `%APPDATA%\tapo-tray\config.json`.
  - Broadcasts UDP `20002` across every active Windows IPv4 subnet (plus `255.255.255.255`) and falls back to a bounded `/24` unicast sweep if an AP filters wired↔wireless broadcasts.
  - Automatically rediscovers moved DHCP IPs and re-handshakes expired sessions once.
  - Auto-negotiates **KLAP v2** (Third-Party Compatibility ON), **TPAP** (newer firmware), and **AES** via [`tapo`](https://docs.rs/tapo).
- **Hardened Security**:
  - **Zero listening TCP/HTTP ports** (immune to localhost DNS rebinding & CSRF).
  - Tapo credentials stored encrypted in **Windows Credential Manager** (`TapoTray:account`, DPAPI-backed), never written to `config.json` or logs, and zeroized in memory.
  - Discovery ignores any response outside private/link-local LAN IPs (RFC 1918).
  - Immediately halts retries on authentication failure to prevent TP-Link's ~30-minute failed-login lockout.

## Prerequisites

1. Set up your Tapo L530E bulbs in the Tapo mobile app on the same LAN as your Windows PC (Ethernet ↔ AP-mode 2.4 GHz Wi-Fi works fine as long as Guest Wi-Fi / AP Isolation is disabled).
2. Recommended: Keep **Third-Party Compatibility** enabled in the Tapo app (`Me → Third-Party Services`). (`tapo` v0.13 also supports TPAP if disabled.)

## Building on Windows

Requires the Rust toolchain (`rustup`, MSVC target):

```powershell
cargo test
cargo build --release
```

Output binary: `target\release\tapo-tray.exe` (standalone single executable; drop anywhere and run).

You can also download the pre-built `tapo-tray.exe` artifact from GitHub Actions (`Build & Test` workflow).

## First Run

1. Run `tapo-tray.exe` (no console window will appear; look for the bulb icon in the system tray).
2. Enter your TP-Link/Tapo email and password in the **Tapo Account Credentials** dialog (used strictly for local LAN authentication).
3. Click **Save & Discover** — discovered bulbs appear in both the tray menu and the control window.
