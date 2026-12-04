# Overlook

Fast, native Rust security camera NVR for **Windows (x64)** and **macOS Apple Silicon (M1/M2/M3/M4)** — built for low CPU/disk usage, instant setup, and a focused dark-greyscale GPU desktop UI.

![Overlook Live Adaptive Masonry View](docs/screenshots/live-masonry.png)

## Features
- **Pure Native Rust GPU UI** (`egui` + `wgpu` via Vulkan/DX12 on Windows & **Apple Metal** on macOS) — no browser wrapper, instant startup, integrated borderless titlebar on Windows, focused dark-greyscale theme, and never-squashed video
- **Drag-and-Drop Wall & Layout Configurator** — reorder live feeds via drag-and-drop, switch between `Auto`, `Spotlight`, and `Equal` grids, tune split ratios/spacing/HUD overlays, and double-click any feed for enlarged focus mode with a centered recording bar
- **Hardware-Accelerated Media** — `D3D11VA` / `NVDEC` / `QSV` on Windows and **Apple VideoToolbox** on Apple Silicon Mac mini / MacBook / Mac Studio
- **Auto-Scan & Easy Setup** — hybrid ONVIF + LAN RTSP discovery with vendor presets (Reolink, Hikvision, Dahua/Amcrest, Axis, Tapo, Uniview, UniFi, Generic ONVIF)
- **Disk-Friendly Direct-to-Disk Recording** — zero-transcode `fMP4`, configurable Hot/Cold directories with one-click **Open Folder**, quotas, max-age pruning, and manual `REC` with auto-splitting
- **Live Events, Zones & Scrubbing Timeline** — instant live-filtered Events & Clips browser, adjustable motion sensitivity/debounce, DVR pre/post padding, polygon zones & privacy masks, JPEG thumbnails, and timeline scrubbing
- **Hardware Controls & Recording Security** — togglable PTZ, Zoom, Spotlight, Audio recording, clip locking (protected from deletion/pruning), contextual 2-step bulk delete, and optional SHA-256 PIN lock
- **Optional Web UI & Integrations** — toggleable embedded web frontend (with PIN support) plus SMTP Email, Webhooks, Discord, Slack, Telegram, Pushover, ntfy, Gotify, and MQTT

## Quick Start

### Windows (x64)
1. Install `ffmpeg` (`winget install Gyan.FFmpeg`).
2. Download `Overlook-windows-x64.zip` from **Releases**, extract, and run `Overlook.exe`.
3. Click **Scan** to find cameras on your network (or **+ Camera** and enter an IP / RTSP URL).

### macOS Apple Silicon (M1 / M2 / M3 / M4)
1. Install `ffmpeg` via Homebrew (`brew install ffmpeg` — auto-detected at `/opt/homebrew/bin/ffmpeg`).
2. Download `Overlook-macos-arm64.zip` from **Releases**, unzip, and drag `Overlook.app` to Applications.
3. Click **Scan** to find cameras on your network (or **+ Camera**). Config & recordings default to `~/Library/Application Support/Overlook` when launched as an `.app`.

## Build from Source
```bash
# Optional Web UI bundle
cd apps/ui && npm install && npm run build && cd ../..

# Run native desktop app (Windows / macOS / Linux)
cargo run --release -p overlook-desktop
```

## License
MIT / Apache-2.0
