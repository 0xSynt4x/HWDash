[中文](https://github.com/0xSynt4x/HWDash/blob/main/README.md)  [english](https://github.com/0xSynt4x/HWDash/blob/main/README-en.md)
# HWDash

HWDash is a Windows hardware monitoring panel built with Tauri, React, and Vite. A bundled LibreHardwareMonitor sidecar reads CPU, GPU, memory, network, storage, and motherboard sensors. Bundled PresentMon collects FPS and frame-time metrics.

<img width="260" height="962" alt="image" src="https://github.com/user-attachments/assets/ff9ac4fa-e62c-4f2e-b0e8-bfdc8ba65832" />
<img width="260" height="966" alt="image" src="https://github.com/user-attachments/assets/e45d570c-adac-42cd-9017-3f54231868bb" />
<img width="261" height="964" alt="image" src="https://github.com/user-attachments/assets/985783b8-e47d-4f2c-b9f6-add6a70677e9" />

## Features

- Real-time CPU, GPU, memory, network, storage, and motherboard sensor readings
- Foreground-app FPS and frame metrics collected with PresentMon
- Core monitoring modules: CPU, GPU, RAM, network, etc.
- Built-in power consumption and FPS dynamic charts
- Global 7-segment digital font (Digital-7 Mono) for crisp numeric readings
- Four themes: Dark, Light, Tesla, Ferrari
- Portrait and landscape layouts, mouse-wheel zoom (0.3×–3×)
- Portable settings: stored as `settings.json` next to the exe; copy the folder to a USB stick and run anywhere
- System tray: left-click to summon the window, right-click for show/quit menu
- Animated weather icons and time display using Tencent Weather
- Transparent borderless window, ideal as a secondary-monitor overlay

## Tech Stack

- Tauri 2
- React 19
- Vite 7
- TypeScript
- Tailwind CSS 4
- Rust

## Getting Started

### Prerequisites

Runtime requirements for the packaged app:

1. Windows 10/11 x64
2. Microsoft Edge WebView2 Runtime
3. PawnIO is optional. Without it, some CPU and motherboard sensors may be unavailable

The sidecar includes the .NET runtime, so the packaged app does not require a separate .NET 8 Runtime installation.

Building from source also requires Node.js 18+, the Rust toolchain, Windows C++ Build Tools, and the .NET 8 SDK.

### Install Dependencies

```bash
npm install
```

Publish the self-contained sidecar from `hwmon-sidecar/`:

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

### Development Mode

```bash
npm run tauri dev
```

### Build Desktop App

```bash
npm run tauri build
```

Build output is located at `src-tauri/target/release/bundle/nsis/`.

## Data Source

LibreHardwareMonitor collects hardware sensors through the sidecar. PresentMon collects FPS and frame metrics through ETW and is included in the installer.

When PawnIO is missing or hardware does not expose a sensor, the corresponding reading may be unavailable.

## Project Structure

```text
src/
  components/    React UI components and monitoring cards
  hooks/         hardware, weather, and settings hooks
  utils/         Color and display helper utilities
  assets/
    fonts/       Digital-7 Mono 7-segment font
    main.css     Global styles + theme variables + Tailwind
src-tauri/
  src/
    lib.rs       Tauri entry, tray, sidecar management, weather endpoint
    settings.rs  Portable settings.json read/write
  capabilities/  Tauri v2 permission declarations
  tauri.conf.json  App config (with CSP)
  Cargo.toml     Rust dependencies
```

## Configurable Options

The app supports the following runtime configurations (right-click anywhere on the panel to open Settings):

- Theme switching (Dark / Light / Tesla / Ferrari)
- Layout switching (Vertical / Horizontal)
- CPU / GPU / Network name customization (click card title to edit inline)
- Network adapter selection (right-click NETWORK card)
- Global zoom (mouse wheel or Settings slider, 0.3×–3×)
- Location (preset cities or custom lat/lon for weather)

Settings and window placement are stored as `settings.json` and `window-state.json` next to the exe.

## Data & Privacy

- Hardware and frame data are collected locally. HWDash does not upload sensor readings or telemetry
- Weather requests go through the Rust backend to Tencent Weather using the configured location
- The WebView CSP limits direct external connections. Weather and sidecar requests are proxied through Rust commands

## Use Cases

- Secondary-screen hardware monitoring panel
- Desktop real-time hardware monitoring
- Compact always-on system status display

## Development Recommendations

Recommended development environment:

- VS Code
- rust-analyzer
- Tauri VS Code plugin
- ESLint

## License

This project uses MIT License.
