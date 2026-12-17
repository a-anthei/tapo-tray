# tapo-tray

A tiny, native Windows 10/11 system tray app for controlling TP-Link Tapo smart color bulbs directly over your local network.

No Home Assistant, no command line, no browser runtime, and no static IP setup required.

## What It Does

- **Ultra-lightweight**: Runs quietly in the Windows system tray using ~2–4 MB of RAM and ~0% CPU at idle.
- **Quick Tray Menu (Right-Click)**:
  - Turn all lights on or off, apply presets, control your bulb groups, or toggle individual bulbs directly from the taskbar.
  - Toggle **Start with Windows** without needing administrator rights.
- **On-Demand Control Window (Left-Click)**:
  - Control **All Bulbs**, a **Group** (e.g. *Ceiling*), or an individual bulb.
  - Power (`Turn On`, `Turn Off`, `Toggle`), Brightness (`1–100%`), Warm-to-Cool White (`2500K–6500K`), full color picker + `#RRGGBB` hex input, and customizable presets (`Warm`, `Daylight`, `Dim`, `Focus`, plus your own).
  - Create and edit **Bulb Groups** via **Groups...** so multiple lights can be controlled together.
- **Automatic Local Discovery**:
  - Finds bulbs on your home network automatically—even if your router assigns them new IP addresses later.
- **Private & Local**:
  - Talks directly to your bulbs on your local network with no local web server or open ports.
  - Saves your Tapo account login encrypted in **Windows Credential Manager** (never in plain-text config files).

## Supported Bulbs

Tested on **Tapo L530E (v3.40)** and compatible with Tapo multicolor bulbs that use the same local protocol, including the **L530**, **L531**, **L535** (e.g. L535E), **L630**, **L430C**, and **L430P** series.

## Prerequisites

1. **Windows 10 or Windows 11** (64-bit).
2. Your bulbs must already be set up in the **Tapo mobile app** and connected to the same home network as your PC (Ethernet PC + 2.4 GHz Wi-Fi bulbs on an access-point router works as long as Guest Wi-Fi / AP Isolation is off).
3. In the Tapo mobile app, enabling **Third-Party Compatibility** (`Me → Third-Party Services`) is recommended for the most reliable local control.

## Installation

### Option 1: Download Prebuilt Binary
1. Open the latest passing workflow run under **GitHub Actions → Build & Test**.
2. Download the **`tapo-tray-windows-x64`** artifact and extract `tapo-tray.exe` to any folder you like (for example, `C:\Users\<You>\AppData\Local\Programs\tapo-tray\`).

### Option 2: Build From Source
Requires the [Rust toolchain](https://rustup.rs/) on Windows:

```powershell
cargo build --release
```

The standalone executable will be at `target\release\tapo-tray.exe`.

## Getting Started

1. Double-click **`tapo-tray.exe`**. A lightbulb icon appears in the system tray (bottom-right taskbar).
2. On first launch, enter your **TP-Link / Tapo email and password** and click **Save & Discover**.
   - If Windows Firewall prompts you, allow access on **Private networks** so the app can discover bulbs on your LAN.
3. **Left-click** the tray icon to open or close the control window, or **right-click** it for quick toggles, groups, and presets.
4. *(Optional)* Click **Groups...** in the control window to group bulbs (such as ceiling lights), and check **Start with Windows** to launch automatically at login.
