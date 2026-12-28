<p align="center"><img src="docs/images/banner.webp" width="100%" alt="Smooth floating glass bar over wallpapers"></p>
<h1 align="center">Smooth (Custom Fork)</h1>
<p align="center">A native Rust shell for Windows 11 — floating glass islands, a Dynamic Island-style pill, and ultra-low-latency pure-Rust hardware telemetry.</p>

> **Upstream Project:** This repository is a customized fork of [**fursonek/smooth**](https://github.com/fursonek/smooth) (licensed under GNU GPL-3.0). All core shell architecture, Windows Composition glass engine, spring motion physics, and original features belong to the upstream Smooth contributors.

![Dark theme preview](docs/images/dark.jpg)

---

## What's New in This Fork

### 1. Pure-Rust Hardware Telemetry (CPU & GPU)
- **Dedicated CPU & GPU Pills (Numbers Only, No Charts):**
  - Replaced the CPU line chart with a clean, single-line numeric pill: `[CPU] 41% · 54°C · 22W`.
  - Added a separate **Graphics (GPU)** island pill with a custom Direct2D vector graphics-card icon (fan + vents + PCIe tab) so it is immediately distinct from CPU: `[GPU] 38% · 49°C · 28W`.
  - Independent toggles in *Settings → Bar* to show/hide **Load (%)**, **Temperature (°C)**, and **Power (W)** for both CPU and GPU pills.
  - Overall core/package temperature only — hotspots, junctions, and VRM readings are explicitly excluded.
- **Multi-GPU Selection (iGPU + dGPU):**
  - Enumerates all hardware GPUs via DXGI and automatically distinguishes **Dedicated** vs **Integrated** adapters along with VRAM usage.
  - Quick GPU switcher directly inside the **Graphics** detail panel and in *Settings → Bar*.
  - Direct NVIDIA telemetry via `nvml.dll` (utilization, core temp, Watts, VRAM) with no administrator rights required.
- **Zero-HTTP, Pure-Rust PawnIO CPU Telemetry:**
  - Directly queries the signed **PawnIO** kernel driver (`AMDFamily17.bin` for AMD Zen 1/2/3/4/5 and `IntelMSR.bin` for Intel Core) — no external monitoring apps, no HTTP Web Server, no JSON polling, and no WMI required.
  - Built-in lightweight background collector (`smooth.exe --telemetry`) running at `ABOVE_NORMAL_PRIORITY_CLASS` (< 2 MB RAM) that publishes readings to a lock-free 64-byte **Shared Memory seqlock** (`Global\SmoothTelemetryV1`).
  - The non-admin Smooth shell reads directly from RAM in **< 0.005 ms** with a **10-second grace cache**, preventing missing `°C` / `W` readings even under 100% CPU load.
  - One-click **Enable CPU sensors (PawnIO)** button inside the CPU panel (registers a silent `SmoothTelemetry` Scheduled Task via `--install-telemetry` so no UAC prompt is needed on subsequent logins).

### 2. Dynamic Island-Style Opposite-Edge Pill & Customization
- **Pill on the Opposite Edge (*Settings → Bar → Position*):**
  - Optionally detaches the greeting/notification pill to the **centre of the opposite screen edge** (e.g. main bar at Bottom → Dynamic Pill centred at Top, and vice versa).
  - Automatically stays visible whenever media/music is actively **Playing** (and follows normal auto-hide rules when paused).
  - Independent hide/reveal state for the main bar and the opposite-edge pill, including separate collision detection in *When in the way* mode.
  - **Centred ~450 dp edge trigger zone** on the opposite edge so browser tabs and window control buttons in the top corners are never accidentally triggered.
  - Panels opened from the Pill (`Home`, `Start`, `Search`, `Weather`, `Clips`, `Shot`, `Update`) expand symmetrically centred with the Pill and open inward from the Pill's edge.
- **Customizable Idle Pill Content (*Settings → Bar → On the pill*):**
  - Independently toggle **Greeting**, **Clock**, **Weather**, **Unread notifications** (formatted as `1 Notification` / `N Notifications`), and **Pending to-dos**.
  - Moved the weather readout and clickable **Weather** detail panel from the `Status` island onto the `Pill`.
- **Flexible Pill Placement:**
  - Default bar order places `Pill` immediately to the right of `Apps`, and dragging `Pill` along the bar is unlocked when on the main bar edge.

### 3. Visual Polish & Auto-Hide UX
- **Flat, Crisp Bar Pills:** Removed background drop shadows from bar islands while keeping subtle shadows on floating popovers and panels for visual depth.
- **4 Glass Materials + Extended Tint Range (*Settings → Appearance*):**
  - **`Clear`** (ultra-transparent live glass with crisp rim), **`Acrylic`** (Windows 11-style live blur with subtle procedural grain), **`Wallpaper`** (blurred wallpaper backdrop), and **`Solid`**.
  - Extended the **Tint** slider range from `30%–95%` to **`5%–95%`** with live percentage readout.
- **Expanded Accent Palette & Custom Hex Picker:**
  - 24 curated swatches arranged in two balanced rows (Automatic, Windows accent, plus 22 colours) alongside a **Custom accent** `#RRGGBB` input field.
- **2-Second Auto-Hide Leave Delay:**
  - When *Hide by itself* is enabled, moving the pointer away from the bar or opposite-edge pill keeps it visible for **2 seconds** before sliding away (cancelling immediately if the pointer returns).

---

## Core Features (from Upstream Smooth)

- **Native Windows 11 Shell:** Replaces the taskbar, Start menu, Search, Alt+Tab, Quick Settings, and Clipboard History (`Win+V`) in a single native Rust executable drawn by the Windows Compositor (DirectComposition + Direct2D).
- **Safe Taskbar Management:** No DLL injection, no modified system files, and a detached guard process that always restores the Windows taskbar if Smooth exits or crashes (`smooth --restore` as a manual fallback).
- **Rich Built-in Tools:** Media player with live audio wave, timer/focus mode, clipboard stash with image & screenshot capture, to-do list, `.ics` calendars, AI plan limits (T3 Code, Claude Code, Codex, custom JSON), and GitHub contributions.

---

## Building & Running

### Prerequisites
- Windows 11 (x64)
- [Rust](https://rustup.rs) (1.90+) & Visual Studio C++ Build Tools
- [PawnIO](https://pawnio.eu) driver installed *(optional — only needed for CPU temperature & Watt telemetry)*

### Build
```powershell
cargo build --release
```
The compiled binary is located at `target\release\smooth.exe`.

### Usage
```powershell
.\target\release\smooth.exe --try                 # Run beside the Windows taskbar (safe preview, no keys taken)
.\target\release\smooth.exe                       # Run as your shell
.\target\release\smooth.exe --install-telemetry   # Register & start the background PawnIO CPU telemetry task (Admin, one-time)
.\target\release\smooth.exe --uninstall-telemetry # Remove the background CPU telemetry task
.\target\release\smooth.exe --quit                # Stop the running instance
.\target\release\smooth.exe --restore             # Restore the Windows taskbar
.\target\release\smooth.exe --install             # Install to %LOCALAPPDATA%\Programs\Smooth with Start shortcut
.\target\release\smooth.exe --uninstall           # Remove Smooth and its telemetry task
```

### Testing & Verification
```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p smooth-platform --example probe -- stats
```

---

## Credits & Licence

- **Original project:** [fursonek/smooth](https://github.com/fursonek/smooth)
- **PawnIO modules:** `AMDFamily17.bin` and `IntelMSR.bin` from [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) / [PawnIO](https://github.com/namazso/PawnIO.Modules) (MPL-2.0).
- **Weather data:** [Open-Meteo](https://open-meteo.com) (CC BY 4.0).
- **Licence:** GNU GPL, version 3 ([LICENSE](LICENSE)). `crates/motion`, `crates/shapes`, and `crates/compose` remain dual-licensed under MIT / Apache-2.0.
