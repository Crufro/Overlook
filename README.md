# Overlook

Fast, native Rust security camera NVR for Windows — built for low CPU/disk usage, instant setup, and a clean desktop UI.

![Overlook Live Adaptive Masonry View](docs/screenshots/live-masonry.png)

## Features
- **Pure Native Rust GPU UI** (`egui` + `wgpu`) — no browser wrapper, instant startup, adaptive masonry camera wall, never-squashed video
- **Auto-Scan & Easy Setup** — hybrid ONVIF + LAN RTSP discovery with vendor presets (Reolink, Hikvision, Dahua/Amcrest, Axis, Tapo, Uniview, UniFi, Generic ONVIF)
- **Disk-Friendly Direct-to-Disk Recording** — zero-transcode `fMP4`, configurable Hot/Cold directories, quotas, max-age pruning, and manual `REC` with auto-splitting
- **Motion, Zones & Scrubbing Timeline** — adjustable sensitivity, debounce, DVR pre/post padding, polygon zones & privacy masks, JPEG event thumbnails, and Blue Iris–style timeline scrubbing
- **Hardware Controls & Recording Security** — togglable PTZ, Zoom, Spotlight, Audio recording, clip locking (protected from deletion/pruning), bulk delete, and optional SHA-256 PIN lock
- **Optional Web UI & Integrations** — toggleable embedded web frontend (with PIN support) plus SMTP Email, Webhooks, Discord, Slack, Telegram, Pushover, ntfy, Gotify, and MQTT

## Quick Start
1. Download the latest `Overlook-windows-x64.zip` from **Releases** (requires `ffmpeg` in PATH for preview decode & `fMP4` muxing).
2. Extract and run `overlook-desktop.exe`.
3. Click **Scan** to find cameras on your network (or **+ Camera** and enter an IP / RTSP URL).

## Build from Source
```powershell
# Optional Web UI bundle
cd apps/ui && npm install && npm run build && cd ../..

# Run native desktop app
cargo run --release -p overlook-desktop
```

## License
MIT / Apache-2.0
