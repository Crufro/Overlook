#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod timeline;
mod ui_kit;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use eframe::egui;
use egui::{
    Color32, ColorImage, CornerRadius, Frame, Margin, Pos2, Rect, RichText, Sense, Stroke,
    TextureHandle, TextureOptions, Vec2,
};
use overlook_core::{
    CameraCapabilities, CameraConfig, CameraStatus, CameraTelemetry, DetectionEvent,
    DetectionZone, EventFilter, LayoutMode, MotionSettings, OverlookConfig, Point2D,
    ProviderConfig, PtzPreset, RecordingMode, RecordingSegment, SegmentFilter,
};
use overlook_ingest::{normalize_rtsp_input, preset_for_vendor, PtzCommand, VENDOR_PRESETS};
use tracing_subscriber::EnvFilter;

use crate::engine::OverlookEngine;
use crate::timeline::{draw_timeline, TimelineZoom};
use crate::ui_kit::*;

const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainTab {
    Live,
    Events,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Storage,
    Security,
    Integrations,
}

enum ProtectedAction {
    UnlockSegments(Vec<uuid::Uuid>),
    DeleteSegments { ids: Vec<uuid::Uuid>, allow_locked: bool },
}

enum CameraAction {
    Enlarge(String),
    ExitEnlarge,
    OpenSettings(String),
    ToggleManualRec(String),
    ToggleAudio(String),
    TogglePtzHud,
    Snapshot(String),
    Bookmark(String),
    Retry(String),
    ToggleEnabled(String),
    MoveEarlier(usize),
    MoveLater(usize),
    PinSpotlight(usize),
    Delete(String),
}

struct OverlookApp {
    engine: OverlookEngine,
    config: OverlookConfig,
    active_tab: MainTab,
    settings_tab: SettingsTab,
    enlarged_cam: Option<String>,
    selected_cam_id: Option<String>,
    editing_cam: Option<CameraConfig>,
    show_password: bool,
    zone_edit_mode: bool,
    draft_zone_points: Vec<Point2D>,
    draft_zone_is_mask: bool,

    // Live GPU textures, event thumbnail cache & telemetry
    brand_icon: Option<TextureHandle>,
    textures: HashMap<String, (u64, TextureHandle)>,
    thumb_cache: HashMap<String, TextureHandle>,
    telemetry: HashMap<String, CameraTelemetry>,
    recording_ids: HashSet<String>,
    last_poll: Instant,

    // Discovery drawer, minimalist PTZ HUD & fluid drag-and-drop layout state
    show_discovery_panel: bool,
    show_layout_popover: bool,
    show_ptz_hud: bool,
    ptz_active_cam: Option<String>,
    light_states: HashMap<String, bool>,
    dragging_cam_idx: Option<usize>,
    drop_target_idx: Option<usize>,

    // Timeline & Event Search
    timeline_zoom: TimelineZoom,
    playhead: DateTime<Utc>,
    segments: Vec<RecordingSegment>,
    events: Vec<DetectionEvent>,
    selected_segments: HashSet<uuid::Uuid>,
    confirm_bulk_delete: bool,
    filter_camera: String,
    filter_label: String,
    filter_hours: i64,
    filter_min_conf: f32,

    // Optional PIN / Password security state
    app_locked: bool,
    pin_entry: String,
    pin_error: Option<String>,
    pending_protected: Option<ProtectedAction>,
    new_pin_draft: String,
    confirm_pin_draft: String,

    // Transient status toast
    banner: Option<(String, Color32, Instant)>,

    // Enlarged forensic digital zoom & pan + shortcuts modal
    enlarged_zoom: f32,
    enlarged_pan: Vec2,
    show_shortcuts_modal: bool,

    // Optional automated screenshot capture (`OVERLOOK_SCREENSHOT_PATH`)
    screenshot_path: Option<PathBuf>,
    started_at: Instant,
    screenshot_requested: bool,
}

impl OverlookApp {
    fn new(engine: OverlookEngine) -> Self {
        let config = engine
            .rt
            .block_on(async { engine.config.read().await.clone() });
        let app_locked = config.security.require_pin_on_boot && config.security.has_pin();
        let mut app = Self {
            engine,
            config,
            active_tab: MainTab::Live,
            settings_tab: SettingsTab::Storage,
            enlarged_cam: None,
            selected_cam_id: None,
            editing_cam: None,
            show_password: false,
            zone_edit_mode: false,
            draft_zone_points: Vec::new(),
            draft_zone_is_mask: false,
            brand_icon: None,
            textures: HashMap::new(),
            thumb_cache: HashMap::new(),
            telemetry: HashMap::new(),
            recording_ids: HashSet::new(),
            last_poll: Instant::now() - Duration::from_secs(10),
            show_discovery_panel: false,
            show_layout_popover: false,
            show_ptz_hud: false,
            ptz_active_cam: None,
            light_states: HashMap::new(),
            dragging_cam_idx: None,
            drop_target_idx: None,
            timeline_zoom: TimelineZoom::SixHours,
            playhead: Utc::now(),
            segments: Vec::new(),
            events: Vec::new(),
            selected_segments: HashSet::new(),
            confirm_bulk_delete: false,
            filter_camera: "all".to_string(),
            filter_label: "all".to_string(),
            filter_hours: 24,
            filter_min_conf: 0.0,
            app_locked,
            pin_entry: String::new(),
            pin_error: None,
            pending_protected: None,
            new_pin_draft: String::new(),
            confirm_pin_draft: String::new(),
            banner: None,
            enlarged_zoom: 1.0,
            enlarged_pan: Vec2::ZERO,
            show_shortcuts_modal: false,
            screenshot_path: std::env::var_os("OVERLOOK_SCREENSHOT_PATH").map(PathBuf::from),
            started_at: Instant::now(),
            screenshot_requested: false,
        };
        app.refresh_db_views();
        app
    }

    fn set_banner(&mut self, msg: impl Into<String>, color: Color32) {
        self.banner = Some((msg.into(), color, Instant::now()));
    }

    fn camera_display_name(&self, cam_id: &str) -> String {
        self.config
            .cameras
            .iter()
            .find(|c| c.id == cam_id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| cam_id.to_string())
    }

    /// Plays a recorded clip in the OS media player without ever failing on active-write file locks.
    /// If the clip is actively being written by FFmpeg (`end_time.is_none()`), copies a read-shared
    /// fMP4 snapshot to a temp file so the OS player opens it immediately with zero lock conflict.
    fn play_recording_segment(&mut self, seg: &RecordingSegment) {
        let src = PathBuf::from(&seg.file_path);
        if !src.exists() {
            self.set_banner("Recording file not found on disk", WARN_AMBER);
            return;
        }
        let file_len = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        if file_len == 0 {
            self.set_banner("Recording just started — wait a moment and try again", WARN_AMBER);
            return;
        }

        if seg.end_time.is_none() {
            let tmp_name = format!(
                "overlook_preview_{}_{}.mp4",
                seg.camera_id,
                &seg.id.to_string()[..8]
            );
            let tmp_path = std::env::temp_dir().join(tmp_name);
            match copy_shared_file(&src, &tmp_path) {
                Ok(_) => {
                    open_path_in_os(&tmp_path.to_string_lossy());
                    self.set_banner("Opened live recording snapshot", ACCENT_BRIGHT);
                }
                Err(err) => {
                    self.set_banner(format!("Could not open active clip: {err}"), ERR_ROSE);
                }
            }
        } else {
            open_path_in_os(&src.to_string_lossy());
        }
    }

    fn persist_config(&mut self) {
        if let Err(err) = self.config.save(&self.engine.config_path) {
            self.set_banner(format!("Save failed: {err}"), ERR_ROSE);
            return;
        }
        let cfg_clone = self.config.clone();
        let arc = self.engine.config.clone();
        self.engine.rt.block_on(async move {
            *arc.write().await = cfg_clone;
        });
    }

    fn refresh_db_views(&mut self) {
        let from = if self.filter_hours > 0 {
            Some(Utc::now() - chrono::Duration::hours(self.filter_hours))
        } else {
            None
        };
        let cam_opt = if self.filter_camera == "all" {
            None
        } else {
            Some(self.filter_camera.clone())
        };
        let label_opt = if self.filter_label == "all" {
            None
        } else {
            Some(self.filter_label.clone())
        };

        self.segments = self
            .engine
            .db
            .query_segments(&SegmentFilter {
                camera_id: cam_opt.clone(),
                from,
                limit: 300,
                ..Default::default()
            })
            .unwrap_or_default();

        self.events = self
            .engine
            .db
            .query_events(&EventFilter {
                camera_id: cam_opt,
                label: label_opt,
                from,
                to: None,
                min_confidence: if self.filter_min_conf > 0.0 {
                    Some(self.filter_min_conf)
                } else {
                    None
                },
                limit: 300,
            })
            .unwrap_or_default();
    }

    fn get_or_load_thumb(&mut self, ctx: &egui::Context, path: &str) -> Option<egui::TextureId> {
        if let Some(tex) = self.thumb_cache.get(path) {
            return Some(tex.id());
        }
        let bytes = std::fs::read(path).ok()?;
        let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
        let size = [img.width() as usize, img.height() as usize];
        let color_img = ColorImage::from_rgba_unmultiplied(size, img.as_raw());
        let tex = ctx.load_texture(format!("thumb_{path}"), color_img, TextureOptions::LINEAR);
        let id = tex.id();
        self.thumb_cache.insert(path.to_string(), tex);
        Some(id)
    }

    fn poll_live_state(&mut self, ctx: &egui::Context) {
        if self.last_poll.elapsed() >= Duration::from_millis(500) {
            self.telemetry = self.engine.telemetry_snapshot();
            self.recording_ids = self.engine.recording_cameras();
            self.last_poll = Instant::now();
        }

        for cam in &self.config.cameras {
            if !cam.enabled {
                continue;
            }
            if let Some(frame) = self.engine.latest_frame_for(&cam.id) {
                let needs_upload = self
                    .textures
                    .get(&cam.id)
                    .map(|(seq, _)| *seq != frame.frame_seq)
                    .unwrap_or(true);
                if needs_upload {
                    let img = ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    if let Some((seq, handle)) = self.textures.get_mut(&cam.id) {
                        handle.set(img, TextureOptions::LINEAR);
                        *seq = frame.frame_seq;
                    } else {
                        let handle = ctx.load_texture(
                            format!("cam_{}", cam.id),
                            img,
                            TextureOptions::LINEAR,
                        );
                        self.textures.insert(cam.id.clone(), (frame.frame_seq, handle));
                    }
                }
            }
        }
    }

    fn open_new_camera(&mut self) {
        self.show_discovery_panel = false;
        self.show_password = false;
        self.zone_edit_mode = false;
        self.editing_cam = Some(CameraConfig {
            id: format!("cam_{}", &uuid::Uuid::new_v4().to_string()[..6]),
            name: String::new(),
            enabled: true,
            vendor: Some("Reolink (H.265 / 4K)".to_string()),
            main_rtsp_url: String::new(),
            sub_rtsp_url: None,
            username: Some("admin".to_string()),
            password: None,
            onvif_url: None,
            recording_mode: RecordingMode::ContinuousPlusAlerts,
            direct_to_disk: true,
            audio_enabled: true,
            motion: MotionSettings::default(),
            capabilities: CameraCapabilities::default(),
            zones: Vec::new(),
            groups: Vec::new(),
        });
    }

    fn normalize_editing_urls(cam: &mut CameraConfig) {
        let vendor = cam.vendor.as_deref().unwrap_or("Generic ONVIF");
        let preset = preset_for_vendor(vendor);

        if !cam.main_rtsp_url.trim().is_empty() {
            let (norm, user, pass) =
                normalize_rtsp_input(&cam.main_rtsp_url, preset.rtsp_port, preset.main_path);
            cam.main_rtsp_url = norm;
            if let Some(u) = user {
                if cam.username.as_deref().unwrap_or("").is_empty() {
                    cam.username = Some(u);
                }
            }
            if let Some(p) = pass {
                if cam.password.as_deref().unwrap_or("").is_empty() {
                    cam.password = Some(p);
                }
            }
        }

        if let Some(sub_raw) = cam.sub_rtsp_url.clone() {
            if !sub_raw.trim().is_empty() {
                let (norm, _, _) =
                    normalize_rtsp_input(&sub_raw, preset.rtsp_port, preset.sub_path);
                cam.sub_rtsp_url = Some(norm);
            }
        }
    }

    fn save_editing_camera(&mut self) {
        let Some(mut cam) = self.editing_cam.take() else {
            return;
        };
        Self::normalize_editing_urls(&mut cam);

        if cam.main_rtsp_url.trim().is_empty() {
            self.set_banner("Enter a camera IP or RTSP URL", WARN_AMBER);
            self.editing_cam = Some(cam);
            return;
        }
        if cam.name.trim().is_empty() {
            cam.name = extract_host(&cam.main_rtsp_url)
                .map(str::to_string)
                .unwrap_or_else(|| cam.id.clone());
        }

        if let Some(existing) = self.config.cameras.iter_mut().find(|c| c.id == cam.id) {
            *existing = cam.clone();
        } else {
            self.config.cameras.push(cam.clone());
        }
        self.selected_cam_id = Some(cam.id.clone());
        self.persist_config();
        self.engine.start_camera(cam.clone());
        self.set_banner(format!("Saved & connecting to {}", cam.name), ACCENT_BRIGHT);
    }

    fn handle_camera_action(&mut self, action: CameraAction) {
        match action {
            CameraAction::Enlarge(id) => {
                self.enlarged_cam = Some(id.clone());
                self.selected_cam_id = Some(id);
                self.enlarged_zoom = 1.0;
                self.enlarged_pan = Vec2::ZERO;
            }
            CameraAction::ExitEnlarge => {
                self.enlarged_cam = None;
                self.zone_edit_mode = false;
                self.enlarged_zoom = 1.0;
                self.enlarged_pan = Vec2::ZERO;
            }
            CameraAction::OpenSettings(id) => {
                if let Some(cam) = self.config.cameras.iter().find(|c| c.id == id).cloned() {
                    self.selected_cam_id = Some(id);
                    self.editing_cam = Some(cam);
                    self.show_discovery_panel = false;
                }
            }
            CameraAction::ToggleManualRec(id) => {
                let now_rec = self.engine.toggle_manual_recording(&id);
                self.recording_ids = self.engine.recording_cameras();
                self.set_banner(
                    if now_rec {
                        format!("Manual recording started on {id}")
                    } else {
                        format!("Manual recording stopped on {id}")
                    },
                    if now_rec { ERR_ROSE } else { TEXT_SECONDARY },
                );
            }
            CameraAction::ToggleAudio(id) => {
                if let Some(cam) = self.config.cameras.iter_mut().find(|c| c.id == id) {
                    cam.audio_enabled = !cam.audio_enabled;
                    let enabled = cam.audio_enabled;
                    let clone = cam.clone();
                    self.persist_config();
                    self.engine.start_camera(clone);
                    self.set_banner(
                        if enabled {
                            "Audio recording enabled"
                        } else {
                            "Audio recording muted"
                        },
                        if enabled { ACCENT_BRIGHT } else { TEXT_SECONDARY },
                    );
                }
            }
            CameraAction::TogglePtzHud => {
                self.show_ptz_hud = !self.show_ptz_hud;
            }
            CameraAction::Snapshot(id) => match self.engine.take_snapshot(&id) {
                Ok(p) => self.set_banner(
                    format!("Snapshot saved: {}", p.file_name().unwrap_or_default().to_string_lossy()),
                    ACCENT_BRIGHT,
                ),
                Err(e) => self.set_banner(format!("Snapshot failed: {e}"), WARN_AMBER),
            },
            CameraAction::Bookmark(id) => {
                let thumb = self
                    .engine
                    .take_snapshot(&id)
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned());
                // Protect the latest recording segment for this camera from auto-pruning
                let locked_seg_id = self
                    .segments
                    .iter()
                    .find(|s| s.camera_id == id)
                    .map(|s| s.id);
                if let Some(seg_id) = locked_seg_id {
                    let _ = self.engine.db.set_segment_locked(seg_id, true);
                }
                let ev = DetectionEvent {
                    id: uuid::Uuid::new_v4(),
                    camera_id: id.clone(),
                    timestamp: Utc::now(),
                    duration_ms: 0,
                    label: "bookmark".to_string(),
                    confidence: 1.0,
                    zone_id: None,
                    thumbnail_path: thumb,
                    clip_segment_id: locked_seg_id,
                    boxes: Vec::new(),
                };
                let _ = self.engine.db.insert_event(&ev);
                self.refresh_db_views();
                let name = self.camera_display_name(&id);
                self.set_banner(format!("Bookmarked & locked clip on {name}"), WARN_AMBER);
            }
            CameraAction::Retry(id) => {
                if let Some(cam) = self.config.cameras.iter().find(|c| c.id == id).cloned() {
                    self.engine.start_camera(cam);
                    self.set_banner("Retrying connection...", ACCENT_BRIGHT);
                }
            }
            CameraAction::ToggleEnabled(id) => {
                if let Some(cam) = self.config.cameras.iter_mut().find(|c| c.id == id) {
                    cam.enabled = !cam.enabled;
                    let clone = cam.clone();
                    self.persist_config();
                    if clone.enabled {
                        self.engine.start_camera(clone);
                    } else {
                        self.engine.stop_camera(id);
                    }
                }
            }
            CameraAction::MoveEarlier(idx) => {
                if idx > 0 && idx < self.config.cameras.len() {
                    self.config.cameras.swap(idx, idx - 1);
                    self.persist_config();
                }
            }
            CameraAction::MoveLater(idx) => {
                if idx + 1 < self.config.cameras.len() {
                    self.config.cameras.swap(idx, idx + 1);
                    self.persist_config();
                }
            }
            CameraAction::PinSpotlight(idx) => {
                if idx > 0 && idx < self.config.cameras.len() {
                    let cam = self.config.cameras.remove(idx);
                    self.config.cameras.insert(0, cam);
                    self.persist_config();
                    self.set_banner("Pinned as primary spotlight", ACCENT_BRIGHT);
                }
            }
            CameraAction::Delete(id) => {
                self.config.cameras.retain(|c| c.id != id);
                self.engine.stop_camera(id.clone());
                if self.editing_cam.as_ref().map(|c| &c.id) == Some(&id) {
                    self.editing_cam = None;
                }
                if self.enlarged_cam.as_ref() == Some(&id) {
                    self.enlarged_cam = None;
                }
                self.persist_config();
                self.set_banner("Camera deleted", TEXT_SECONDARY);
            }
        }
    }
}

impl eframe::App for OverlookApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Optional Boot PIN Lock screen (blocks UI until PIN is verified)
        if self.app_locked {
            self.draw_boot_lock_screen(ctx);
            return;
        }

        self.handle_keyboard_shortcuts(ctx);
        self.poll_live_state(ctx);
        if self.active_tab == MainTab::Live || self.show_discovery_panel {
            ctx.request_repaint_after(Duration::from_millis(66));
        }

        if let Some((_, _, ts)) = &self.banner {
            if ts.elapsed() > Duration::from_secs(4) {
                self.banner = None;
            }
        }

        // Automated GPU screenshot capture when OVERLOOK_SCREENSHOT_PATH is set
        if let Some(target_path) = self.screenshot_path.clone() {
            let mut captured = None;
            ctx.input(|i| {
                for ev in &i.events {
                    if let egui::Event::Screenshot { image, .. } = ev {
                        captured = Some(image.clone());
                    }
                }
            });
            if let Some(img) = captured {
                let w = img.size[0] as u32;
                let h = img.size[1] as u32;
                let mut rgba = Vec::with_capacity((w * h * 4) as usize);
                for px in &img.pixels {
                    rgba.extend_from_slice(&px.to_array());
                }
                if let Some(parent) = target_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = image::save_buffer(
                    &target_path,
                    &rgba,
                    w,
                    h,
                    image::ColorType::Rgba8,
                );
                self.screenshot_path = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if !self.screenshot_requested
                && self.started_at.elapsed() >= Duration::from_secs(4)
                && self.textures.len() >= self.config.cameras.iter().filter(|c| c.enabled).count()
            {
                self.screenshot_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            }
        }

        // Integrated custom window header (replaces OS titlebar on Windows: drag, double-click max, min/max/close)
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let header_resp = egui::TopBottomPanel::top("header")
            .exact_height(46.0)
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .inner_margin(Margin {
                        left: 14,
                        right: 0,
                        top: 0,
                        bottom: 0,
                    })
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                let bar_rect = ui.max_rect();

                // Register background drag/double-click BEFORE widgets so buttons sit on top and stay 100% clickable
                #[cfg(windows)]
                {
                    let drag_id = ui.id().with("titlebar_drag");
                    let drag_resp = ui.interact(bar_rect, drag_id, Sense::click_and_drag());
                    if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    if drag_resp.double_clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
                    }
                }

                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    draw_brand_mark(ui, &mut self.brand_icon);
                    ui.label(
                        RichText::new("Overlook")
                            .strong()
                            .size(14.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);

                    for (tab, label) in [
                        (MainTab::Live, "Live"),
                        (MainTab::Events, "Events"),
                        (MainTab::Settings, "Settings"),
                    ] {
                        if btn_segment(ui, label, self.active_tab == tab).clicked() {
                            self.active_tab = tab;
                            if matches!(tab, MainTab::Live | MainTab::Events) {
                                self.refresh_db_views();
                            }
                        }
                    }

                    if let Some((msg, color, _)) = &self.banner {
                        ui.add_space(8.0);
                        ui.label(RichText::new(msg).size(11.5).color(*color));
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Integrated native Windows caption controls (Close / Max / Min) flush to top-right
                        #[cfg(windows)]
                        {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            if draw_win_close_btn(ui) {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            if draw_win_maximize_btn(ui, is_maximized) {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
                            }
                            if draw_win_minimize_btn(ui) {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                            }
                            ui.add_space(6.0);
                            ui.separator();
                            ui.add_space(6.0);
                        }
                        #[cfg(not(windows))]
                        {
                            ui.add_space(12.0);
                        }

                        ui.spacing_mut().item_spacing.x = 7.0;

                        if self.active_tab == MainTab::Live {
                            if btn_primary(ui, "+ Camera", None).clicked() {
                                self.open_new_camera();
                            }

                            if btn_action(ui, "Scan", None).clicked() {
                                self.editing_cam = None;
                                self.show_layout_popover = false;
                                self.show_discovery_panel = true;
                                self.engine.start_network_scan();
                            }

                            if btn_toggle(ui, "Layout", self.show_layout_popover, None, None).clicked() {
                                self.show_layout_popover = !self.show_layout_popover;
                            }
                        }

                        // Global Armed / Disarmed Shield (semantic toggle)
                        let armed = self.engine.is_armed();
                        if btn_toggle(
                            ui,
                            if armed { "Armed" } else { "Disarmed" },
                            true,
                            Some(if armed { STATUS_OK } else { WARN_AMBER }),
                            None,
                        )
                        .clicked()
                        {
                            let now_armed = self.engine.toggle_armed();
                            self.set_banner(
                                if now_armed {
                                    "Alerts & motion armed"
                                } else {
                                    "Alerts & motion paused"
                                },
                                if now_armed { STATUS_OK } else { WARN_AMBER },
                            );
                        }

                        // Optional Web UI launch button (external launch action)
                        if self.config.server.web_ui_enabled && btn_launch(ui, "Web UI").clicked() {
                            let web_url = format!(
                                "http://{}:{}",
                                self.config.server.bind_addr, self.config.server.port
                            );
                            open_path_in_os(&web_url);
                        }
                    });
                });
            });
        let _ = header_resp;

        // Smooth edge-resize handles for borderless Windows window
        #[cfg(windows)]
        if !is_maximized {
            handle_borderless_resize(ctx);
        }

        // Generous, never-clipped Blue Iris-style Bottom Timeline
        if matches!(self.active_tab, MainTab::Live | MainTab::Events) {
            egui::TopBottomPanel::bottom("timeline_bar")
                .exact_height(104.0)
                .frame(
                    Frame::new()
                        .fill(BG_PANEL)
                        .inner_margin(Margin::symmetric(16, 10))
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                )
                .show(ctx, |ui| {
                    let focus_cam = self
                        .enlarged_cam
                        .as_deref()
                        .map(|id| (id.to_string(), self.camera_display_name(id)));
                    let focus_ref = focus_cam
                        .as_ref()
                        .map(|(id, name)| (id.as_str(), name.as_str()));
                    let res = draw_timeline(
                        ui,
                        &mut self.timeline_zoom,
                        &mut self.playhead,
                        &self.segments,
                        &self.events,
                        focus_ref,
                    );
                    if let Some(ev) = res.selected_event {
                        self.selected_cam_id = Some(ev.camera_id.clone());
                    }
                    if let Some(seg) = res.clicked_segment {
                        self.play_recording_segment(&seg);
                    }
                });
        }

        // Right-side Inline Camera Inspector Drawer
        if self.editing_cam.is_some() {
            egui::SidePanel::right("camera_inspector")
                .exact_width(356.0)
                .frame(
                    Frame::new()
                        .fill(BG_PANEL)
                        .inner_margin(Margin::same(16))
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                )
                .show(ctx, |ui| self.draw_camera_inspector(ui));
        }

        // Right-side Network Scan Drawer
        if self.show_discovery_panel && self.editing_cam.is_none() {
            egui::SidePanel::right("discovery_panel")
                .exact_width(356.0)
                .frame(
                    Frame::new()
                        .fill(BG_PANEL)
                        .inner_margin(Margin::same(16))
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
                )
                .show(ctx, |ui| self.draw_discovery_panel(ui));
        }

        // Main Center Workspace (flush edge-to-edge on Live DVR wall; padded on Events/Settings)
        let live_flush = self.active_tab == MainTab::Live
            && !self.config.cameras.is_empty()
            && self.enlarged_cam.is_none();
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_CANVAS).inner_margin(if live_flush {
                Margin::ZERO
            } else {
                Margin::same(14)
            }))
            .show(ctx, |ui| match self.active_tab {
                MainTab::Live => self.draw_live_wall(ui),
                MainTab::Events => self.draw_events_view(ctx, ui),
                MainTab::Settings => self.draw_settings_view(ui),
            });

        // Streamlined floating Layout Configurator popover (only when toggled on Live tab)
        if self.active_tab == MainTab::Live && self.show_layout_popover {
            self.draw_layout_popover(ctx);
        }

        // Optional PIN verification modal for protected actions (unlock / bulk delete)
        if self.pending_protected.is_some() {
            self.draw_pin_modal(ctx);
        }

        // Compact Keyboard Shortcuts cheat sheet (`?`)
        if self.show_shortcuts_modal {
            self.draw_shortcuts_modal(ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.engine.shutdown();
    }
}

impl OverlookApp {
    fn draw_live_wall(&mut self, ui: &mut egui::Ui) {
        if self.config.cameras.is_empty() {
            let avail = ui.available_size();
            ui.allocate_ui_with_layout(
                avail,
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    ui.add_space((avail.y * 0.34).max(40.0));
                    ui.label(
                        RichText::new("No cameras configured")
                            .size(18.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Scan your local network or add an IP / RTSP camera to begin.")
                            .size(13.0)
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        let group_w = 244.0;
                        ui.add_space(((ui.available_width() - group_w) * 0.5).max(0.0));
                        if btn_action(ui, "Scan Network", Some(Vec2::new(116.0, 34.0))).clicked() {
                            self.show_discovery_panel = true;
                            self.engine.start_network_scan();
                        }
                        if btn_primary(ui, "+ Add Camera", Some(Vec2::new(120.0, 34.0))).clicked() {
                            self.open_new_camera();
                        }
                    });
                },
            );
            return;
        }

        let mut pending_action: Option<CameraAction> = None;

        // Enlarged single-camera focus mode with clean minimal top bar + centered bottom conventional control bar
        if let Some(enlarged_id) = self.enlarged_cam.clone() {
            if let Some((idx, cam)) = self
                .config
                .cameras
                .iter()
                .enumerate()
                .find(|(_, c)| c.id == enlarged_id)
                .map(|(i, c)| (i, c.clone()))
            {
                let is_manual_rec = self.engine.is_manual_recording(&cam.id);
                let has_hw_controls =
                    cam.capabilities.ptz || cam.capabilities.zoom || cam.capabilities.light;

                // Minimal top back-strip
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if btn_action(ui, "< All Cameras", None).clicked() {
                        pending_action = Some(CameraAction::ExitEnlarge);
                    }
                    ui.label(
                        RichText::new(&cam.name)
                            .strong()
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                    );
                });

                ui.add_space(6.0);
                let control_bar_h = 46.0;
                let avail = ui.available_size();
                let video_size = Vec2::new(avail.x, (avail.y - control_bar_h - 8.0).max(160.0));
                if let Some(act) = self.draw_camera_tile(ui, &cam, idx, video_size, true) {
                    pending_action = Some(act);
                }

                ui.add_space(8.0);

                // Pixel-perfect bottom-centered control pill relative to the camera
                let is_zoomed = self.enlarged_zoom > 1.01;
                let pill_w = 392.0
                    + if has_hw_controls { 84.0 } else { 0.0 }
                    + if is_zoomed { 64.0 } else { 0.0 };
                let left_pad = ((avail.x - pill_w) * 0.5).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(left_pad);
                    Frame::new()
                        .fill(BG_PANEL)
                        .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
                        .corner_radius(CornerRadius::same(99))
                        .inner_margin(Margin::symmetric(14, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;

                                // Left of Record: Audio toggle, Snapshot & Bookmark
                                let audio_on = cam.audio_enabled;
                                if btn_toggle(
                                    ui,
                                    if audio_on { "Audio" } else { "Muted" },
                                    audio_on,
                                    None,
                                    Some(Vec2::new(62.0, 28.0)),
                                )
                                .clicked()
                                {
                                    pending_action = Some(CameraAction::ToggleAudio(cam.id.clone()));
                                }

                                if btn_action(ui, "Snapshot", Some(Vec2::new(72.0, 28.0))).clicked()
                                {
                                    pending_action = Some(CameraAction::Snapshot(cam.id.clone()));
                                }

                                if btn_action(ui, "Bookmark", Some(Vec2::new(76.0, 28.0)))
                                    .on_hover_text("Save snapshot, bookmark event & lock clip (B)")
                                    .clicked()
                                {
                                    pending_action = Some(CameraAction::Bookmark(cam.id.clone()));
                                }

                                ui.add_space(4.0);

                                // Dead-center conventional Record (red circle) / Stop (red square) button
                                if draw_conventional_record_btn(ui, is_manual_rec) {
                                    pending_action =
                                        Some(CameraAction::ToggleManualRec(cam.id.clone()));
                                }

                                ui.add_space(4.0);

                                // Right of Record: Zoom reset (when zoomed), optional Controls & Settings
                                if is_zoomed
                                    && btn_toggle(
                                        ui,
                                        &format!("{:.1}x", self.enlarged_zoom),
                                        true,
                                        Some(ACCENT_BRIGHT),
                                        Some(Vec2::new(56.0, 28.0)),
                                    )
                                    .on_hover_text("Click or press 0 to reset digital zoom")
                                    .clicked()
                                {
                                    self.enlarged_zoom = 1.0;
                                    self.enlarged_pan = Vec2::ZERO;
                                }

                                if has_hw_controls
                                    && btn_toggle(
                                        ui,
                                        "Controls",
                                        self.show_ptz_hud,
                                        Some(ACCENT_BRIGHT),
                                        Some(Vec2::new(74.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    pending_action = Some(CameraAction::TogglePtzHud);
                                }

                                if btn_action(ui, "Settings", Some(Vec2::new(68.0, 28.0))).clicked()
                                {
                                    pending_action =
                                        Some(CameraAction::OpenSettings(cam.id.clone()));
                                }
                            });
                        });
                });

                // Minimalist floating Controls HUD (PTZ / Zoom / Spotlight / Presets)
                if has_hw_controls && self.show_ptz_hud {
                    self.draw_ptz_floating_hud(ui.ctx(), &cam);
                }

                if let Some(act) = pending_action {
                    self.handle_camera_action(act);
                }
                return;
            } else {
                self.enlarged_cam = None;
            }
        }

        // Flush, Resizable Adaptive / Spotlight / Equal DVR Wall driven by persisted `config.layout`
        let cams = self.config.cameras.clone();
        let n = cams.len();
        let wall_rect = ui.available_rect_before_wrap();
        ui.allocate_rect(wall_rect, Sense::hover());
        self.drop_target_idx = None;
        let mut layout_changed = false;

        let use_spotlight = match self.config.layout.mode {
            LayoutMode::Spotlight => n >= 2,
            LayoutMode::Auto => n == 3 || n == 5,
            LayoutMode::Equal => false,
        };

        if n == 1 {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(wall_rect));
            if let Some(act) =
                self.draw_camera_tile(&mut child, &cams[0], 0, wall_rect.size(), false)
            {
                pending_action = Some(act);
            }
        } else if use_spotlight {
            // Flush Spotlight on left + resizable stacked secondary feeds on right
            let ratio = self.config.layout.spotlight_ratio.clamp(0.25, 0.82);
            let left_w = (wall_rect.width() * ratio).round();
            let right_w = (wall_rect.width() - left_w).max(120.0);

            let left_rect = Rect::from_min_size(wall_rect.min, Vec2::new(left_w, wall_rect.height()));
            {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(left_rect));
                if let Some(act) =
                    self.draw_camera_tile(&mut child, &cams[0], 0, left_rect.size(), false)
                {
                    pending_action = Some(act);
                }
            }

            let side_count = n - 1;
            let mut row_w = normalize_weights(&self.config.layout.row_weights, side_count);
            let mut y_cursor = wall_rect.top();
            let mut row_seams = Vec::with_capacity(side_count.saturating_sub(1));

            for (row_idx, cam) in cams.iter().enumerate().skip(1) {
                let i = row_idx - 1;
                let h = if i + 1 == side_count {
                    (wall_rect.bottom() - y_cursor).max(40.0)
                } else {
                    (wall_rect.height() * row_w[i]).round().max(40.0)
                };
                let tile_rect = Rect::from_min_size(
                    Pos2::new(wall_rect.left() + left_w, y_cursor),
                    Vec2::new(right_w, h),
                );
                {
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(tile_rect));
                    if let Some(act) =
                        self.draw_camera_tile(&mut child, cam, row_idx, tile_rect.size(), false)
                    {
                        pending_action = Some(act);
                    }
                }
                y_cursor += h;
                if i + 1 < side_count {
                    row_seams.push((i, y_cursor));
                }
            }

            // Draggable vertical splitter between spotlight and right stack
            let (dx, v_done, v_reset) = draw_v_splitter(
                ui,
                wall_rect.left() + left_w,
                wall_rect.top(),
                wall_rect.bottom(),
                ui.id().with("spotlight_v_split"),
            );
            if v_reset {
                self.config.layout.spotlight_ratio = 0.65;
                layout_changed = true;
            } else if dx.abs() > 0.01 && wall_rect.width() > 1.0 {
                self.dragging_cam_idx = None;
                self.config.layout.spotlight_ratio =
                    (self.config.layout.spotlight_ratio + dx / wall_rect.width()).clamp(0.25, 0.82);
            }
            if v_done {
                layout_changed = true;
            }

            // Draggable horizontal splitters between stacked right-hand cameras
            for (i, seam_y) in row_seams {
                let (dy, h_done, h_reset) = draw_h_splitter(
                    ui,
                    wall_rect.left() + left_w,
                    wall_rect.right(),
                    seam_y,
                    ui.id().with(("spotlight_h_split", i)),
                );
                if h_reset {
                    self.config.layout.row_weights.clear();
                    layout_changed = true;
                } else if dy.abs() > 0.01 && wall_rect.height() > 1.0 {
                    self.dragging_cam_idx = None;
                    adjust_adjacent_weights(&mut row_w, i, dy / wall_rect.height(), 0.12);
                    self.config.layout.row_weights = row_w.clone();
                }
                if h_done {
                    layout_changed = true;
                }
            }
        } else {
            // Flush resizable multi-column / multi-row grid
            let cols = if n == 2 || n == 4 { 2 } else { 3 };
            let rows = (n + cols - 1) / cols;
            let mut col_w = normalize_weights(&self.config.layout.col_weights, cols);
            let mut row_w = normalize_weights(&self.config.layout.row_weights, rows);

            // Compute exact flush column X boundaries & row Y boundaries
            let mut col_xs = Vec::with_capacity(cols + 1);
            col_xs.push(wall_rect.left());
            for c in 0..cols {
                let next_x = if c + 1 == cols {
                    wall_rect.right()
                } else {
                    col_xs[c] + (wall_rect.width() * col_w[c]).round()
                };
                col_xs.push(next_x);
            }

            let mut row_ys = Vec::with_capacity(rows + 1);
            row_ys.push(wall_rect.top());
            for r in 0..rows {
                let next_y = if r + 1 == rows {
                    wall_rect.bottom()
                } else {
                    row_ys[r] + (wall_rect.height() * row_w[r]).round()
                };
                row_ys.push(next_y);
            }

            for (idx, cam) in cams.iter().enumerate() {
                let c = idx % cols;
                let r = idx / cols;
                let tile_rect = Rect::from_min_max(
                    Pos2::new(col_xs[c], row_ys[r]),
                    Pos2::new(col_xs[c + 1], row_ys[r + 1]),
                );
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(tile_rect));
                if let Some(act) =
                    self.draw_camera_tile(&mut child, cam, idx, tile_rect.size(), false)
                {
                    pending_action = Some(act);
                }
            }

            // Draggable vertical column splitters
            for c in 0..cols.saturating_sub(1) {
                let (dx, v_done, v_reset) = draw_v_splitter(
                    ui,
                    col_xs[c + 1],
                    wall_rect.top(),
                    wall_rect.bottom(),
                    ui.id().with(("grid_v_split", c)),
                );
                if v_reset {
                    self.config.layout.col_weights.clear();
                    layout_changed = true;
                } else if dx.abs() > 0.01 && wall_rect.width() > 1.0 {
                    self.dragging_cam_idx = None;
                    adjust_adjacent_weights(&mut col_w, c, dx / wall_rect.width(), 0.14);
                    self.config.layout.col_weights = col_w.clone();
                }
                if v_done {
                    layout_changed = true;
                }
            }

            // Draggable horizontal row splitters
            for r in 0..rows.saturating_sub(1) {
                let (dy, h_done, h_reset) = draw_h_splitter(
                    ui,
                    wall_rect.left(),
                    wall_rect.right(),
                    row_ys[r + 1],
                    ui.id().with(("grid_h_split", r)),
                );
                if h_reset {
                    self.config.layout.row_weights.clear();
                    layout_changed = true;
                } else if dy.abs() > 0.01 && wall_rect.height() > 1.0 {
                    self.dragging_cam_idx = None;
                    adjust_adjacent_weights(&mut row_w, r, dy / wall_rect.height(), 0.14);
                    self.config.layout.row_weights = row_w.clone();
                }
                if h_done {
                    layout_changed = true;
                }
            }
        }

        if layout_changed {
            self.persist_config();
        }

        // Render floating drag ghost pill & commit reorder on pointer release
        if let Some(from_idx) = self.dragging_cam_idx {
            if let Some(pos) = ui.ctx().pointer_hover_pos() {
                if let Some(cam) = self.config.cameras.get(from_idx) {
                    egui::Area::new(egui::Id::new("drag_cam_ghost"))
                        .fixed_pos(pos + Vec2::new(14.0, 14.0))
                        .interactable(false)
                        .order(egui::Order::Tooltip)
                        .show(ui.ctx(), |ui| {
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(19, 19, 22, 235))
                                .stroke(Stroke::new(1.2_f32, ACCENT_BRIGHT))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("Moving: {}", cam.name))
                                            .size(12.0)
                                            .strong()
                                            .color(TEXT_PRIMARY),
                                    );
                                });
                        });
                }
            }
            if !ui.ctx().input(|i| i.pointer.primary_down()) {
                if let Some(to_idx) = self.drop_target_idx {
                    if from_idx != to_idx
                        && from_idx < self.config.cameras.len()
                        && to_idx < self.config.cameras.len()
                    {
                        self.config.cameras.swap(from_idx, to_idx);
                        self.persist_config();
                        self.set_banner("Layout updated", ACCENT_BRIGHT);
                    }
                }
                self.dragging_cam_idx = None;
                self.drop_target_idx = None;
            }
        }

        if let Some(act) = pending_action {
            self.handle_camera_action(act);
        }
    }

    fn draw_camera_tile(
        &mut self,
        ui: &mut egui::Ui,
        cam: &CameraConfig,
        idx: usize,
        size: Vec2,
        is_enlarged: bool,
    ) -> Option<CameraAction> {
        let mut action: Option<CameraAction> = None;
        let sense = if self.zone_edit_mode {
            Sense::click()
        } else {
            Sense::click_and_drag()
        };
        let (rect, response) = ui.allocate_exact_size(size, sense);
        let painter = ui.painter_at(rect);

        // Forensic digital zoom (scroll wheel) & smooth pan (drag) in Enlarged View
        if is_enlarged && !self.zone_edit_mode {
            if response.hovered() {
                let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
                if scroll_y.abs() > 0.5 {
                    let factor = if scroll_y > 0.0 { 1.14 } else { 1.0 / 1.14 };
                    self.enlarged_zoom = (self.enlarged_zoom * factor).clamp(1.0, 8.0);
                    if self.enlarged_zoom <= 1.02 {
                        self.enlarged_zoom = 1.0;
                        self.enlarged_pan = Vec2::ZERO;
                    }
                }
            }
            if self.enlarged_zoom > 1.01 && response.dragged_by(egui::PointerButton::Primary) {
                let d = response.drag_delta();
                let max_pan = (1.0 - 1.0 / self.enlarged_zoom) * 0.5;
                self.enlarged_pan.x = (self.enlarged_pan.x - d.x / rect.width().max(1.0) / self.enlarged_zoom)
                    .clamp(-max_pan, max_pan);
                self.enlarged_pan.y = (self.enlarged_pan.y - d.y / rect.height().max(1.0) / self.enlarged_zoom)
                    .clamp(-max_pan, max_pan);
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }
        }

        // Fluid drag-and-drop initiation & drop-target detection
        if !is_enlarged && !self.zone_edit_mode {
            if response.drag_started_by(egui::PointerButton::Primary) {
                self.dragging_cam_idx = Some(idx);
            }
            if let Some(drag_from) = self.dragging_cam_idx {
                if drag_from != idx {
                    if let Some(pos) = ui.ctx().pointer_hover_pos() {
                        if rect.contains(pos) {
                            self.drop_target_idx = Some(idx);
                        }
                    }
                }
            }
        }

        let tel = self.telemetry.get(&cam.id).cloned();
        let status = tel.as_ref().map(|t| t.status).unwrap_or(CameraStatus::Offline);
        let auth_failed = tel.as_ref().map(|t| t.auth_failed).unwrap_or(false);
        let last_error = tel.as_ref().and_then(|t| t.last_error.clone());
        let is_recording = self.recording_ids.contains(&cam.id);

        let tile_radius = if is_enlarged { 8.0 } else { 0.0 };
        painter.rect_filled(rect, tile_radius, BG_CANVAS);

        // Always preserve aspect ratio — never squash or stretch video
        let src_aspect = tel
            .as_ref()
            .filter(|t| t.width > 0 && t.height > 0)
            .map(|t| t.width as f32 / t.height as f32)
            .or_else(|| {
                self.textures.get(&cam.id).map(|(_, tex)| {
                    let s = tex.size_vec2();
                    if s.y > 0.0 { s.x / s.y } else { 16.0 / 9.0 }
                })
            })
            .unwrap_or(16.0 / 9.0);
        let video_rect = fit_aspect_rect(rect, src_aspect);

        if status == CameraStatus::Online {
            if let Some((_, tex)) = self.textures.get(&cam.id) {
                let zoom = if is_enlarged { self.enlarged_zoom.clamp(1.0, 8.0) } else { 1.0 };
                let uv = if zoom > 1.01 {
                    let half = 0.5 / zoom;
                    let max_pan = 0.5 - half;
                    let cx = (0.5 + self.enlarged_pan.x).clamp(half, 1.0 - half);
                    let cy = (0.5 + self.enlarged_pan.y).clamp(half, 1.0 - half);
                    let _ = max_pan;
                    Rect::from_min_max(Pos2::new(cx - half, cy - half), Pos2::new(cx + half, cy + half))
                } else {
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
                };
                painter.image(tex.id(), video_rect, uv, Color32::WHITE);

                // Minimalist PiP Minimap Navigator when digitally zoomed > 1.0x
                if is_enlarged && zoom > 1.01 {
                    let map_w = 136.0_f32.min(video_rect.width() * 0.24);
                    let map_h = (map_w / src_aspect).max(48.0);
                    let map_rect = Rect::from_min_size(
                        Pos2::new(video_rect.right() - map_w - 12.0, video_rect.bottom() - map_h - 12.0),
                        Vec2::new(map_w, map_h),
                    );
                    painter.rect_filled(
                        map_rect.expand(2.0),
                        4.0,
                        Color32::from_rgba_unmultiplied(12, 12, 14, 210),
                    );
                    painter.image(
                        tex.id(),
                        map_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::from_rgba_unmultiplied(220, 220, 226, 220),
                    );
                    let vp_rect = Rect::from_min_max(
                        Pos2::new(
                            map_rect.left() + uv.left() * map_rect.width(),
                            map_rect.top() + uv.top() * map_rect.height(),
                        ),
                        Pos2::new(
                            map_rect.left() + uv.right() * map_rect.width(),
                            map_rect.top() + uv.bottom() * map_rect.height(),
                        ),
                    );
                    painter.rect_stroke(
                        vp_rect,
                        1.0,
                        Stroke::new(1.5_f32, ACCENT_BRIGHT),
                        egui::StrokeKind::Inside,
                    );
                    painter.rect_stroke(
                        map_rect,
                        3.0,
                        Stroke::new(1.0_f32, BORDER_INPUT),
                        egui::StrokeKind::Outside,
                    );
                }
            } else {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Receiving stream...",
                    egui::FontId::proportional(13.0),
                    TEXT_SECONDARY,
                );
            }
        } else {
            let (badge_title, badge_col) = if !cam.enabled {
                ("Disabled", TEXT_MUTED)
            } else if auth_failed {
                ("Authentication Required", WARN_AMBER)
            } else if status == CameraStatus::Connecting {
                ("Connecting...", ACCENT_BRIGHT)
            } else {
                ("Connection Failed", ERR_ROSE)
            };

            painter.text(
                Pos2::new(rect.center().x, rect.center().y - 16.0),
                egui::Align2::CENTER_CENTER,
                badge_title,
                egui::FontId::proportional(14.5),
                badge_col,
            );

            if let Some(err_txt) = &last_error {
                painter.text(
                    Pos2::new(rect.center().x, rect.center().y + 6.0),
                    egui::Align2::CENTER_CENTER,
                    err_txt,
                    egui::FontId::proportional(11.5),
                    TEXT_SECONDARY,
                );
            }

            if cam.enabled && status == CameraStatus::Offline {
                let btn_rect = Rect::from_center_size(
                    Pos2::new(rect.center().x, rect.center().y + 36.0),
                    Vec2::new(150.0, 28.0),
                );
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(btn_rect));
                child.centered_and_justified(|ui| {
                    if auth_failed {
                        if btn_primary(ui, "Enter Credentials", None).clicked() {
                            action = Some(CameraAction::OpenSettings(cam.id.clone()));
                        }
                    } else if btn_action(ui, "Retry Connection", None).clicked() {
                        action = Some(CameraAction::Retry(cam.id.clone()));
                    }
                });
            }
        }

        // Saved motion zones / privacy masks (mapped accurately to `video_rect`)
        for z in &cam.zones {
            if !z.enabled || z.points.len() < 3 {
                continue;
            }
            let pts: Vec<Pos2> = z
                .points
                .iter()
                .map(|p| {
                    Pos2::new(
                        video_rect.left() + p.x * video_rect.width(),
                        video_rect.top() + p.y * video_rect.height(),
                    )
                })
                .collect();
            let col = if z.is_privacy_mask {
                Color32::from_rgba_unmultiplied(244, 63, 94, 70)
            } else {
                Color32::from_rgba_unmultiplied(16, 185, 129, 55)
            };
            painter.add(egui::Shape::convex_polygon(
                pts,
                col,
                Stroke::new(1.5_f32, col.linear_multiply(2.0)),
            ));
        }

        // Interactive polygon zone drawing (mapped accurately to `video_rect`)
        let is_editing_zones =
            self.zone_edit_mode && self.selected_cam_id.as_deref() == Some(&cam.id);
        if is_editing_zones {
            if response.clicked() {
                if let Some(pos) = response.interact_pointer_pos() {
                    let nx = ((pos.x - video_rect.left()) / video_rect.width()).clamp(0.0, 1.0);
                    let ny = ((pos.y - video_rect.top()) / video_rect.height()).clamp(0.0, 1.0);
                    self.draft_zone_points.push(Point2D { x: nx, y: ny });
                }
            }
            for p in &self.draft_zone_points {
                let sp = Pos2::new(
                    video_rect.left() + p.x * video_rect.width(),
                    video_rect.top() + p.y * video_rect.height(),
                );
                painter.circle_filled(sp, 4.0, WARN_AMBER);
            }
        } else if response.double_clicked() {
            if is_enlarged && self.enlarged_zoom > 1.01 {
                self.enlarged_zoom = 1.0;
                self.enlarged_pan = Vec2::ZERO;
            } else {
                action = Some(if is_enlarged {
                    CameraAction::ExitEnlarge
                } else {
                    CameraAction::Enlarge(cam.id.clone())
                });
            }
        } else if response.clicked() {
            self.selected_cam_id = Some(cam.id.clone());
        }

        // Right-click Context Menu for every camera tile
        let total_cams = self.config.cameras.len();
        let is_manual = self.engine.is_manual_recording(&cam.id);
        response.context_menu(|ui| {
            if is_enlarged {
                if ui.button("Exit Enlarged View").clicked() {
                    action = Some(CameraAction::ExitEnlarge);
                    ui.close_menu();
                }
            } else if ui.button("Enlarge / Focus").clicked() {
                action = Some(CameraAction::Enlarge(cam.id.clone()));
                ui.close_menu();
            }

            if ui
                .button(if is_manual {
                    "Stop Manual Recording"
                } else {
                    "Start Manual Recording (REC)"
                })
                .clicked()
            {
                action = Some(CameraAction::ToggleManualRec(cam.id.clone()));
                ui.close_menu();
            }

            if ui.button("Take Snapshot").clicked() {
                action = Some(CameraAction::Snapshot(cam.id.clone()));
                ui.close_menu();
            }

            if ui.button("Bookmark Moment & Lock Clip").clicked() {
                action = Some(CameraAction::Bookmark(cam.id.clone()));
                ui.close_menu();
            }

            ui.separator();

            if ui.button("Rename / Settings & Zones").clicked() {
                action = Some(CameraAction::OpenSettings(cam.id.clone()));
                ui.close_menu();
            }

            if total_cams > 1 {
                if idx > 0 && ui.button("Pin as Primary Spotlight").clicked() {
                    action = Some(CameraAction::PinSpotlight(idx));
                    ui.close_menu();
                }
                if idx > 0 && ui.button("Move Earlier").clicked() {
                    action = Some(CameraAction::MoveEarlier(idx));
                    ui.close_menu();
                }
                if idx + 1 < total_cams && ui.button("Move Later").clicked() {
                    action = Some(CameraAction::MoveLater(idx));
                    ui.close_menu();
                }
            }

            ui.separator();

            if ui.button("Retry Connection").clicked() {
                action = Some(CameraAction::Retry(cam.id.clone()));
                ui.close_menu();
            }
            if ui
                .button(if cam.enabled {
                    "Disable Camera"
                } else {
                    "Enable Camera"
                })
                .clicked()
            {
                action = Some(CameraAction::ToggleEnabled(cam.id.clone()));
                ui.close_menu();
            }
            if ui
                .button(RichText::new("Delete Camera").color(ERR_ROSE))
                .clicked()
            {
                action = Some(CameraAction::Delete(cam.id.clone()));
                ui.close_menu();
            }
        });

        // Top HUD overlay (respects `auto_hide_headers` & `show_hud_stats`)
        let show_hud = !self.config.layout.auto_hide_headers || response.hovered() || is_enlarged;
        if show_hud {
            let hud_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 32.0));
            painter.rect_filled(hud_rect, 0.0, Color32::from_rgba_unmultiplied(12, 12, 14, 175));

            let dot_col = if !cam.enabled {
                TEXT_MUTED
            } else if auth_failed {
                WARN_AMBER
            } else {
                match status {
                    CameraStatus::Online => STATUS_OK,
                    CameraStatus::Connecting => WARN_AMBER,
                    _ => ERR_ROSE,
                }
            };
            painter.circle_filled(Pos2::new(rect.left() + 14.0, rect.top() + 16.0), 4.2, dot_col);
            painter.text(
                Pos2::new(rect.left() + 26.0, rect.top() + 16.0),
                egui::Align2::LEFT_CENTER,
                &cam.name,
                egui::FontId::proportional(13.0),
                TEXT_PRIMARY,
            );

            let mut right_cursor = rect.right() - 12.0;
            if is_recording {
                let rec_rect = Rect::from_min_max(
                    Pos2::new(right_cursor - 36.0, rect.top() + 7.0),
                    Pos2::new(right_cursor, rect.top() + 25.0),
                );
                painter.rect_filled(rec_rect, 4.0, Color32::from_rgba_unmultiplied(239, 68, 68, 210));
                painter.text(
                    rec_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "REC",
                    egui::FontId::monospace(10.0),
                    Color32::WHITE,
                );
                right_cursor -= 44.0;
            }

            if self.config.layout.show_hud_stats {
                if let Some(t) = tel {
                    if t.status == CameraStatus::Online {
                        let stats = format!(
                            "{}x{}  {}  {:.1} fps  {} kbps",
                            t.width,
                            t.height,
                            t.codec.to_uppercase(),
                            t.fps,
                            t.bitrate_kbps
                        );
                        painter.text(
                            Pos2::new(right_cursor, rect.top() + 16.0),
                            egui::Align2::RIGHT_CENTER,
                            stats,
                            egui::FontId::monospace(10.5),
                            TEXT_SECONDARY,
                        );
                    }
                }
            }
        }

        // Visual drag-and-drop source dimming & crisp drop-target glow
        let is_drag_source = self.dragging_cam_idx == Some(idx);
        let is_drop_target = self.drop_target_idx == Some(idx);
        if is_drag_source {
            painter.rect_filled(rect, tile_radius, Color32::from_rgba_unmultiplied(12, 12, 14, 120));
        } else if is_drop_target {
            painter.rect_filled(
                rect,
                tile_radius,
                Color32::from_rgba_unmultiplied(125, 170, 220, 32),
            );
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to Swap",
                egui::FontId::proportional(14.0),
                TEXT_PRIMARY,
            );
        }

        // Subtle animated light hover highlight on tile border
        let hover_t = ui.ctx().animate_bool_with_time(
            ui.id().with(("tile_hov", &cam.id)),
            response.hovered() && !is_drag_source,
            0.12,
        );
        let (border_w, border_col) = if is_drop_target {
            (2.2_f32, ACCENT_BRIGHT)
        } else if self.selected_cam_id.as_deref() == Some(&cam.id) {
            (1.4_f32, ACCENT_BRIGHT)
        } else if auth_failed {
            (1.2_f32, Color32::from_rgba_unmultiplied(234, 179, 8, 140))
        } else if status == CameraStatus::Offline && cam.enabled {
            (1.2_f32, Color32::from_rgba_unmultiplied(239, 68, 68, 110))
        } else if hover_t > 0.01 {
            let a = (41.0 + hover_t * 58.0).round() as u8;
            (1.0_f32, Color32::from_rgb(a, a, a.saturating_add(8)))
        } else {
            (1.0_f32, BORDER_SUBTLE)
        };
        painter.rect_stroke(
            rect,
            tile_radius,
            Stroke::new(border_w, border_col),
            egui::StrokeKind::Inside,
        );

        action
    }

    fn draw_camera_inspector(&mut self, ui: &mut egui::Ui) {
        let mut should_save = false;
        let mut should_close = false;
        let mut delete_id: Option<String> = None;

        let active_tel = self
            .editing_cam
            .as_ref()
            .and_then(|c| self.telemetry.get(&c.id).cloned());

        if let Some(cam) = self.editing_cam.as_mut() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Camera Settings")
                        .size(15.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if draw_close_icon_button(ui) {
                        should_close = true;
                    }
                });
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(8.0);

            if let Some(tel) = &active_tel {
                if let Some(err) = &tel.last_error {
                    let (bg, border, fg) = if tel.auth_failed {
                        (
                            Color32::from_rgba_unmultiplied(245, 158, 11, 24),
                            Color32::from_rgba_unmultiplied(245, 158, 11, 120),
                            WARN_AMBER,
                        )
                    } else {
                        (
                            Color32::from_rgba_unmultiplied(244, 63, 94, 24),
                            Color32::from_rgba_unmultiplied(244, 63, 94, 120),
                            ERR_ROSE,
                        )
                    };
                    Frame::new()
                        .fill(bg)
                        .stroke(Stroke::new(1.0_f32, border))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err).size(12.0).color(fg));
                        });
                    ui.add_space(10.0);
                }
            }

            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                field_label(ui, "Camera Name");
                ui.add_sized(
                    [ui.available_width(), 28.0],
                    egui::TextEdit::singleline(&mut cam.name).hint_text("e.g. Front Door"),
                );

                field_label(ui, "Vendor Preset");
                let cur_vendor = cam
                    .vendor
                    .clone()
                    .unwrap_or_else(|| "Generic ONVIF".to_string());
                egui::ComboBox::from_id_salt("vendor_preset")
                    .selected_text(&cur_vendor)
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for preset in VENDOR_PRESETS {
                            if ui
                                .selectable_label(cur_vendor == preset.vendor, preset.vendor)
                                .clicked()
                            {
                                cam.vendor = Some(preset.vendor.to_string());
                                let host = extract_host(&cam.main_rtsp_url)
                                    .unwrap_or("192.168.0.100")
                                    .to_string();
                                cam.main_rtsp_url = format!(
                                    "rtsp://{}:{}{}",
                                    host, preset.rtsp_port, preset.main_path
                                );
                                cam.sub_rtsp_url = Some(format!(
                                    "rtsp://{}:{}{}",
                                    host, preset.rtsp_port, preset.sub_path
                                ));
                            }
                        }
                    });

                field_label(ui, "Address / IP or RTSP URL");
                let url_resp = ui.add_sized(
                    [ui.available_width(), 28.0],
                    egui::TextEdit::singleline(&mut cam.main_rtsp_url)
                        .hint_text("192.168.1.50 or rtsp://..."),
                );
                if url_resp.lost_focus() {
                    Self::normalize_editing_urls(cam);
                }

                ui.add_space(4.0);
                ui.columns(2, |cols| {
                    field_label(&mut cols[0], "Username");
                    let mut u = cam.username.clone().unwrap_or_default();
                    if cols[0]
                        .add_sized(
                            [cols[0].available_width(), 28.0],
                            egui::TextEdit::singleline(&mut u).hint_text("admin"),
                        )
                        .changed()
                    {
                        cam.username = if u.trim().is_empty() { None } else { Some(u) };
                    }

                    cols[1].horizontal(|ui| {
                        ui.label(RichText::new("Password").size(11.5).color(TEXT_SECONDARY));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let lbl = if self.show_password { "Hide" } else { "Show" };
                            if btn_action(ui, lbl, None).clicked() {
                                self.show_password = !self.show_password;
                            }
                        });
                    });
                    let mut p = cam.password.clone().unwrap_or_default();
                    let pass_edit = egui::TextEdit::singleline(&mut p)
                        .password(!self.show_password)
                        .hint_text("Camera password");
                    if cols[1]
                        .add_sized([cols[1].available_width(), 28.0], pass_edit)
                        .changed()
                    {
                        cam.password = if p.is_empty() { None } else { Some(p) };
                    }
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if btn_primary(ui, "Save & Connect", Some(Vec2::new(160.0, 32.0))).clicked() {
                        should_save = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if btn_danger(ui, "Delete", false, Some(Vec2::new(74.0, 32.0))).clicked() {
                            delete_id = Some(cam.id.clone());
                        }
                    });
                });

                ui.add_space(10.0);

                // Focused Motion, Zones & DVR Timing configuration
                egui::CollapsingHeader::new("Motion, Zones & DVR Timing")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 8.0;

                        field_label(ui, "Motion Sensitivity (1 = strict, 100 = very sensitive)");
                        ui.add(
                            egui::Slider::new(&mut cam.motion.sensitivity, 1..=100)
                                .suffix("%"),
                        );

                        ui.columns(2, |cols| {
                            boxed_num_u32(
                                &mut cols[0],
                                "Trigger Frames",
                                &mut cam.motion.min_trigger_frames,
                                1..=15,
                                "frames",
                            );
                            boxed_num_u64(
                                &mut cols[1],
                                "Event Cooldown",
                                &mut cam.motion.cooldown_secs,
                                5..=300,
                                "sec",
                            );
                        });

                        ui.columns(2, |cols| {
                            boxed_num_u32(
                                &mut cols[0],
                                "Pre-Event Pad",
                                &mut cam.motion.pre_event_padding_secs,
                                0..=30,
                                "sec",
                            );
                            boxed_num_u32(
                                &mut cols[1],
                                "Post-Event Pad",
                                &mut cam.motion.post_event_padding_secs,
                                1..=60,
                                "sec",
                            );
                        });

                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("Zones & Masks ({})", cam.zones.len()))
                                .size(12.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.checkbox(&mut self.zone_edit_mode, "Click live feed to place points");
                        if self.zone_edit_mode {
                            ui.checkbox(&mut self.draft_zone_is_mask, "Privacy Mask (exclude area)");
                            ui.horizontal(|ui| {
                                if btn_action(ui, "Save Polygon", None).clicked()
                                    && self.draft_zone_points.len() >= 3
                                {
                                    cam.zones.push(DetectionZone {
                                        id: format!("z_{}", cam.zones.len() + 1),
                                        name: if self.draft_zone_is_mask {
                                            "Privacy Mask".into()
                                        } else {
                                            "Motion Zone".into()
                                        },
                                        enabled: true,
                                        is_privacy_mask: self.draft_zone_is_mask,
                                        points: std::mem::take(&mut self.draft_zone_points),
                                        labels: vec![],
                                    });
                                }
                                if btn_action(ui, "Clear Points", None).clicked() {
                                    self.draft_zone_points.clear();
                                }
                            });
                        }
                        if !cam.zones.is_empty() && btn_danger(ui, "Remove All Zones", false, None).clicked() {
                            cam.zones.clear();
                        }
                    });

                // Distinct Controls & Audio section (PTZ, Zoom, Spotlight, Audio Recording)
                egui::CollapsingHeader::new("Controls & Audio")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.checkbox(&mut cam.audio_enabled, "Record Audio");
                        ui.separator();
                        ui.checkbox(&mut cam.capabilities.ptz, "Pan / Tilt (PTZ)");
                        ui.checkbox(&mut cam.capabilities.zoom, "Optical / Digital Zoom");
                        ui.checkbox(&mut cam.capabilities.light, "Spotlight / Floodlight");

                        if cam.capabilities.ptz
                            || cam.capabilities.zoom
                            || cam.capabilities.light
                        {
                            ui.add_space(4.0);
                            field_label(ui, "ONVIF Control URL (Auto if blank)");
                            let mut onvif = cam.onvif_url.clone().unwrap_or_default();
                            if ui
                                .add_sized(
                                    [ui.available_width(), 26.0],
                                    egui::TextEdit::singleline(&mut onvif)
                                        .hint_text("http://ip:8000/onvif/device_service"),
                                )
                                .changed()
                            {
                                cam.onvif_url = if onvif.trim().is_empty() {
                                    None
                                } else {
                                    Some(onvif)
                                };
                            }
                        }
                    });

                egui::CollapsingHeader::new("Stream & Recording Mode")
                    .default_open(false)
                    .show(ui, |ui| {
                        field_label(ui, "Sub Stream URL (Optional)");
                        let mut sub = cam.sub_rtsp_url.clone().unwrap_or_default();
                        let sub_resp = ui.add_sized(
                            [ui.available_width(), 26.0],
                            egui::TextEdit::singleline(&mut sub).hint_text("Low-res sub-stream"),
                        );
                        if sub_resp.changed() {
                            cam.sub_rtsp_url = if sub.trim().is_empty() {
                                None
                            } else {
                                Some(sub)
                            };
                        }
                        if sub_resp.lost_focus() {
                            Self::normalize_editing_urls(cam);
                        }

                        ui.add_space(4.0);
                        field_label(ui, "Recording Mode");
                        egui::ComboBox::from_id_salt("rec_mode")
                            .selected_text(match cam.recording_mode {
                                RecordingMode::ContinuousPlusAlerts => "Continuous + Alerts",
                                RecordingMode::Continuous => "Continuous",
                                RecordingMode::MotionOnly => "Motion Only (Low Disk I/O)",
                                RecordingMode::Off => "Manual / Off",
                            })
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut cam.recording_mode,
                                    RecordingMode::ContinuousPlusAlerts,
                                    "Continuous + Alerts",
                                );
                                ui.selectable_value(
                                    &mut cam.recording_mode,
                                    RecordingMode::Continuous,
                                    "Continuous",
                                );
                                ui.selectable_value(
                                    &mut cam.recording_mode,
                                    RecordingMode::MotionOnly,
                                    "Motion Only (Low Disk I/O)",
                                );
                                ui.selectable_value(
                                    &mut cam.recording_mode,
                                    RecordingMode::Off,
                                    "Manual / Off",
                                );
                            });

                        ui.checkbox(&mut cam.direct_to_disk, "Direct-to-Disk fMP4 (Zero Transcode)");
                        ui.checkbox(&mut cam.enabled, "Camera Enabled");
                    });
            });
        }

        if should_save {
            self.save_editing_camera();
        } else if should_close {
            self.editing_cam = None;
            self.zone_edit_mode = false;
        }
        if let Some(id) = delete_id {
            self.handle_camera_action(CameraAction::Delete(id));
        }
    }

    fn draw_layout_popover(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut changed = false;

        egui::Area::new(egui::Id::new("layout_config_popover"))
            .anchor(egui::Align2::RIGHT_TOP, Vec2::new(-16.0, 54.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_width(256.0);
                        ui.spacing_mut().item_spacing.y = 10.0;

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Layout")
                                    .size(13.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if draw_close_icon_button(ui) {
                                    close = true;
                                }
                            });
                        });

                        // Segmented Layout Mode picker
                        Frame::new()
                            .fill(BG_INPUT)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::same(3))
                            .show(ui, |ui| {
                                ui.columns(3, |cols| {
                                    for (idx, (mode, label)) in [
                                        (LayoutMode::Auto, "Auto"),
                                        (LayoutMode::Spotlight, "Spotlight"),
                                        (LayoutMode::Equal, "Equal"),
                                    ]
                                    .into_iter()
                                    .enumerate()
                                    {
                                        let active = self.config.layout.mode == mode;
                                        if cols[idx]
                                            .centered_and_justified(|ui| btn_segment(ui, label, active))
                                            .inner
                                            .clicked()
                                        {
                                            self.config.layout.mode = mode;
                                            changed = true;
                                        }
                                    }
                                });
                            });

                        if self.config.layout.mode != LayoutMode::Equal {
                            field_label(ui, "Spotlight Split");
                            let mut pct = (self.config.layout.spotlight_ratio * 100.0).round() as u32;
                            if ui
                                .add(egui::Slider::new(&mut pct, 25..=82).suffix("%"))
                                .changed()
                            {
                                self.config.layout.spotlight_ratio = pct as f32 / 100.0;
                                changed = true;
                            }
                        }

                        if !self.config.layout.col_weights.is_empty()
                            || !self.config.layout.row_weights.is_empty()
                            || (self.config.layout.spotlight_ratio - 0.65).abs() > 0.01
                        {
                            if btn_action(ui, "Reset Split Sizes", Some(Vec2::new(ui.available_width(), 26.0))).clicked() {
                                self.config.layout.spotlight_ratio = 0.65;
                                self.config.layout.col_weights.clear();
                                self.config.layout.row_weights.clear();
                                changed = true;
                            }
                        }

                        ui.separator();

                        changed |= ui
                            .checkbox(
                                &mut self.config.layout.show_hud_stats,
                                "Show FPS & Bitrate",
                            )
                            .changed();
                        changed |= ui
                            .checkbox(
                                &mut self.config.layout.auto_hide_headers,
                                "Auto-Hide Tile Headers",
                            )
                            .changed();

                        ui.label(
                            RichText::new("Drag tiles to reorder • Drag dividers to resize")
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                    });
            });

        if changed {
            self.persist_config();
        }
        if close {
            self.show_layout_popover = false;
        }
    }

    fn draw_ptz_floating_hud(&mut self, ctx: &egui::Context, cam: &CameraConfig) {
        let mut close_hud = false;
        let mut save_preset = false;
        let mut new_preset_idx = cam.capabilities.presets.len() + 1;
        let _ = &mut new_preset_idx;

        egui::Area::new(egui::Id::new("ptz_floating_hud"))
            .anchor(egui::Align2::RIGHT_BOTTOM, Vec2::new(-24.0, -118.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(15, 15, 20, 232))
                    .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(196.0);
                        ui.spacing_mut().item_spacing.y = 8.0;

                        // Minimalist HUD header with instant X collapse
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("CONTROLS")
                                    .size(10.5)
                                    .strong()
                                    .color(TEXT_SECONDARY),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if draw_close_icon_button(ui) {
                                    close_hud = true;
                                }
                            });
                        });

                        // 1. Pan & Tilt directional pad (press-and-hold move, release stops)
                        if cam.capabilities.ptz {
                            let mut any_held = false;
                            let btn_sz = Vec2::new(56.0, 32.0);
                            egui::Grid::new("ptz_dpad")
                                .num_columns(3)
                                .spacing([6.0, 6.0])
                                .show(ui, |ui| {
                                    ui.add_space(btn_sz.x);
                                    let up = btn_action(ui, "Up", Some(btn_sz));
                                    if up.is_pointer_button_down_on() {
                                        any_held = true;
                                        if self.ptz_active_cam.as_deref() != Some("up") {
                                            self.ptz_active_cam = Some("up".into());
                                            self.engine.send_ptz(
                                                cam.clone(),
                                                PtzCommand::ContinuousMove { pan: 0.0, tilt: 0.5, zoom: 0.0 },
                                            );
                                        }
                                    }
                                    ui.add_space(btn_sz.x);
                                    ui.end_row();

                                    let left = btn_action(ui, "Left", Some(btn_sz));
                                    if left.is_pointer_button_down_on() {
                                        any_held = true;
                                        if self.ptz_active_cam.as_deref() != Some("left") {
                                            self.ptz_active_cam = Some("left".into());
                                            self.engine.send_ptz(
                                                cam.clone(),
                                                PtzCommand::ContinuousMove { pan: -0.5, tilt: 0.0, zoom: 0.0 },
                                            );
                                        }
                                    }

                                    let stop = btn_action(ui, "Stop", Some(btn_sz));
                                    if stop.clicked() {
                                        self.ptz_active_cam = None;
                                        self.engine.send_ptz(cam.clone(), PtzCommand::Stop);
                                    }

                                    let right = btn_action(ui, "Right", Some(btn_sz));
                                    if right.is_pointer_button_down_on() {
                                        any_held = true;
                                        if self.ptz_active_cam.as_deref() != Some("right") {
                                            self.ptz_active_cam = Some("right".into());
                                            self.engine.send_ptz(
                                                cam.clone(),
                                                PtzCommand::ContinuousMove { pan: 0.5, tilt: 0.0, zoom: 0.0 },
                                            );
                                        }
                                    }
                                    ui.end_row();

                                    ui.add_space(btn_sz.x);
                                    let down = btn_action(ui, "Down", Some(btn_sz));
                                    if down.is_pointer_button_down_on() {
                                        any_held = true;
                                        if self.ptz_active_cam.as_deref() != Some("down") {
                                            self.ptz_active_cam = Some("down".into());
                                            self.engine.send_ptz(
                                                cam.clone(),
                                                PtzCommand::ContinuousMove { pan: 0.0, tilt: -0.5, zoom: 0.0 },
                                            );
                                        }
                                    }
                                    ui.add_space(btn_sz.x);
                                    ui.end_row();
                                });

                            // Release -> immediate Stop
                            if !any_held
                                && matches!(
                                    self.ptz_active_cam.as_deref(),
                                    Some("up" | "down" | "left" | "right")
                                )
                            {
                                self.ptz_active_cam = None;
                                self.engine.send_ptz(cam.clone(), PtzCommand::Stop);
                            }
                        }

                        // 2. Zoom controls (press-and-hold, release stops)
                        if cam.capabilities.zoom {
                            let mut zoom_held = false;
                            ui.horizontal(|ui| {
                                let z_out = btn_action(ui, "-", Some(Vec2::new(54.0, 28.0)));
                                if z_out.is_pointer_button_down_on() {
                                    zoom_held = true;
                                    if self.ptz_active_cam.as_deref() != Some("zout") {
                                        self.ptz_active_cam = Some("zout".into());
                                        self.engine.send_ptz(
                                            cam.clone(),
                                            PtzCommand::ContinuousMove { pan: 0.0, tilt: 0.0, zoom: -0.5 },
                                        );
                                    }
                                }
                                ui.with_layout(egui::Layout::centered_and_justified(egui::Direction::LeftToRight), |ui| {
                                    ui.label(RichText::new("Zoom").size(11.5).color(TEXT_SECONDARY));
                                });
                                let z_in = btn_action(ui, "+", Some(Vec2::new(54.0, 28.0)));
                                if z_in.is_pointer_button_down_on() {
                                    zoom_held = true;
                                    if self.ptz_active_cam.as_deref() != Some("zin") {
                                        self.ptz_active_cam = Some("zin".into());
                                        self.engine.send_ptz(
                                            cam.clone(),
                                            PtzCommand::ContinuousMove { pan: 0.0, tilt: 0.0, zoom: 0.5 },
                                        );
                                    }
                                }
                            });
                            if !zoom_held
                                && matches!(self.ptz_active_cam.as_deref(), Some("zin" | "zout"))
                            {
                                self.ptz_active_cam = None;
                                self.engine.send_ptz(cam.clone(), PtzCommand::Stop);
                            }
                        }

                        // 3. Spotlight / Floodlight toggle
                        if cam.capabilities.light {
                            let is_on = *self.light_states.get(&cam.id).unwrap_or(&false);
                            let lbl = if is_on { "Light: ON" } else { "Light: OFF" };
                            if btn_toggle(
                                ui,
                                lbl,
                                is_on,
                                Some(WARN_AMBER),
                                Some(Vec2::new(ui.available_width(), 30.0)),
                            )
                            .clicked()
                            {
                                let next = !is_on;
                                self.light_states.insert(cam.id.clone(), next);
                                self.engine
                                    .send_ptz(cam.clone(), PtzCommand::SetLight { on: next });
                            }
                        }

                        // 4. Compact Presets strip
                        if cam.capabilities.ptz {
                            ui.separator();
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                for preset in &cam.capabilities.presets {
                                    if ui.small_button(&preset.name).clicked() {
                                        self.engine.send_ptz(
                                            cam.clone(),
                                            PtzCommand::GotoPreset {
                                                token: preset.token.clone(),
                                            },
                                        );
                                    }
                                }
                                if btn_action(ui, "+ Save Pos", None).clicked() {
                                    save_preset = true;
                                }
                            });
                        }
                    });
            });

        if close_hud {
            self.show_ptz_hud = false;
        }
        if save_preset {
            let name = format!("Pos {}", new_preset_idx);
            let token = format!("preset_{}", new_preset_idx);
            self.engine.send_ptz(
                cam.clone(),
                PtzCommand::SetPreset { name: name.clone() },
            );
            if let Some(c) = self.config.cameras.iter_mut().find(|c| c.id == cam.id) {
                c.capabilities.presets.push(PtzPreset { token, name });
                self.persist_config();
            }
            self.set_banner("PTZ preset saved", ACCENT_BRIGHT);
        }
    }

    fn draw_discovery_panel(&mut self, ui: &mut egui::Ui) {
        let scan = self.engine.scan_snapshot();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Network Scan")
                    .size(15.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if draw_close_icon_button(ui) {
                    self.show_discovery_panel = false;
                }
                if !scan.scanning && btn_action(ui, "Rescan", None).clicked() {
                    self.engine.start_network_scan();
                }
            });
        });
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(8.0);

        if scan.scanning {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new("Scanning LAN (ONVIF + RTSP)...")
                        .size(12.5)
                        .color(ACCENT_BRIGHT),
                );
            });
            return;
        }

        if scan.results.is_empty() {
            ui.label(
                RichText::new("No cameras found on local network.")
                    .size(12.5)
                    .color(TEXT_SECONDARY),
            );
            return;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            for d in scan.results {
                card_frame().show(ui, |ui| {
                    ui.label(
                        RichText::new(format!("{}  ({})", d.vendor, d.ip))
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    if let Some(m) = &d.model {
                        ui.label(RichText::new(m).size(11.5).color(TEXT_SECONDARY));
                    }
                    ui.label(
                        RichText::new(&d.suggested_main_rtsp)
                            .monospace()
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(4.0);
                    if btn_primary(ui, "Add Camera", None).clicked() {
                        self.editing_cam = Some(CameraConfig {
                            id: format!("cam_{}", d.ip.replace('.', "_")),
                            name: d.model.unwrap_or_else(|| format!("{} {}", d.vendor, d.ip)),
                            enabled: true,
                            vendor: Some(d.vendor),
                            main_rtsp_url: d.suggested_main_rtsp,
                            sub_rtsp_url: d.suggested_sub_rtsp,
                            username: Some("admin".into()),
                            password: None,
                            onvif_url: d.onvif_url,
                            recording_mode: RecordingMode::ContinuousPlusAlerts,
                            direct_to_disk: true,
                            audio_enabled: true,
                            motion: MotionSettings::default(),
                            capabilities: CameraCapabilities::default(),
                            zones: vec![],
                            groups: vec![],
                        });
                        self.show_discovery_panel = false;
                    }
                });
            }
        });
    }

    fn draw_events_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        // Single-row, cleanly aligned live filter bar (instant updates, zero clutter)
        let mut filters_changed = false;
        Frame::new()
            .fill(BG_PANEL)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;

                    ui.label(RichText::new("Camera").size(11.5).color(TEXT_MUTED));
                    let selected_cam_label = if self.filter_camera == "all" {
                        "All Cameras".to_string()
                    } else {
                        self.camera_display_name(&self.filter_camera)
                    };
                    egui::ComboBox::from_id_salt("ev_cam")
                        .selected_text(&selected_cam_label)
                        .width(136.0)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(&mut self.filter_camera, "all".into(), "All Cameras")
                                .clicked()
                            {
                                filters_changed = true;
                            }
                            for c in &self.config.cameras {
                                if ui
                                    .selectable_value(
                                        &mut self.filter_camera,
                                        c.id.clone(),
                                        &c.name,
                                    )
                                    .clicked()
                                {
                                    filters_changed = true;
                                }
                            }
                        });

                    ui.label(RichText::new("Type").size(11.5).color(TEXT_MUTED));
                    egui::ComboBox::from_id_salt("ev_label")
                        .selected_text(&self.filter_label)
                        .width(88.0)
                        .show_ui(ui, |ui| {
                            for l in ["all", "bookmark", "person", "vehicle", "animal", "motion"] {
                                if ui
                                    .selectable_value(&mut self.filter_label, l.into(), l)
                                    .clicked()
                                {
                                    filters_changed = true;
                                }
                            }
                        });

                    ui.separator();

                    // Segmented time window pills
                    Frame::new()
                        .fill(BG_INPUT)
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(3, 2))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            for (h, lbl) in [(1, "1h"), (24, "24h"), (168, "7d"), (720, "30d"), (0, "All")] {
                                let active = self.filter_hours == h;
                                if btn_segment(ui, lbl, active).clicked() {
                                    self.filter_hours = h;
                                    filters_changed = true;
                                }
                            }
                        });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let conf_resp = ui.add(
                            egui::Slider::new(&mut self.filter_min_conf, 0.0..=0.95)
                                .fixed_decimals(2)
                                .show_value(true),
                        );
                        if conf_resp.changed() {
                            filters_changed = true;
                        }
                        ui.label(RichText::new("Min Conf").size(11.5).color(TEXT_MUTED));
                    });
                });
            });

        if filters_changed {
            self.selected_segments.clear();
            self.confirm_bulk_delete = false;
            self.refresh_db_views();
        }

        ui.add_space(12.0);

        // Preload event thumbnails into GPU cache
        let events_clone = self.events.clone();
        let mut thumb_ids: HashMap<String, egui::TextureId> = HashMap::new();
        for ev in &events_clone {
            if let Some(p) = &ev.thumbnail_path {
                if let Some(tid) = self.get_or_load_thumb(ctx, p) {
                    thumb_ids.insert(p.clone(), tid);
                }
            }
        }

        ui.columns(2, |cols| {
            // Left Column: Events
            cols[0].horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Events ({})", events_clone.len()))
                        .size(13.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
            });
            cols[0].add_space(8.0);
            egui::ScrollArea::vertical()
                .id_salt("ev_scroll")
                .show(&mut cols[0], |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    if events_clone.is_empty() {
                        ui.label(RichText::new("No matching events").color(TEXT_MUTED));
                    }
                    for ev in &events_clone {
                        let local_ts: DateTime<Local> = ev.timestamp.into();
                        card_frame().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let thumb_size = Vec2::new(112.0, 63.0);
                                if let Some(tid) =
                                    ev.thumbnail_path.as_ref().and_then(|p| thumb_ids.get(p))
                                {
                                    let (r, resp) =
                                        ui.allocate_exact_size(thumb_size, Sense::click());
                                    ui.painter().image(
                                        *tid,
                                        r,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                    if resp.clicked() {
                                        if let Some(p) = &ev.thumbnail_path {
                                            open_path_in_os(p);
                                        }
                                    }
                                } else {
                                    let (r, _) = ui.allocate_exact_size(thumb_size, Sense::hover());
                                    ui.painter().rect_filled(r, 4.0, BG_INPUT);
                                    ui.painter().text(
                                        r.center(),
                                        egui::Align2::CENTER_CENTER,
                                        "No preview",
                                        egui::FontId::proportional(10.0),
                                        TEXT_MUTED,
                                    );
                                }

                                ui.vertical(|ui| {
                                    let ev_cam_name = self.camera_display_name(&ev.camera_id);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(ev.label.to_uppercase())
                                                .size(11.0)
                                                .strong()
                                                .color(ACCENT_BRIGHT),
                                        );
                                        ui.label(
                                            RichText::new(&ev_cam_name)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        );
                                    });
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  |  {:.0}%",
                                            local_ts.format("%Y-%m-%d  %H:%M:%S"),
                                            ev.confidence * 100.0
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_SECONDARY),
                                    );
                                    if btn_action(ui, "Jump on Timeline", None).clicked() {
                                        self.playhead = ev.timestamp;
                                        let age_hours = (Utc::now() - ev.timestamp).num_hours();
                                        if age_hours >= 24 {
                                            self.timeline_zoom = TimelineZoom::SevenDays;
                                        } else if age_hours >= 6 && self.timeline_zoom != TimelineZoom::SevenDays {
                                            self.timeline_zoom = TimelineZoom::OneDay;
                                        }
                                    }
                                });
                            });
                        });
                    }
                });

            // Right Column: Recorded Clips with streamlined, aligned Bulk Utility Bar
            let total_segs = self.segments.len();
            let all_selected = total_segs > 0 && self.selected_segments.len() == total_segs;
            let mut master_checked = all_selected;

            cols[1].horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if total_segs > 0 && ui.checkbox(&mut master_checked, "").changed() {
                    if master_checked {
                        self.selected_segments = self.segments.iter().map(|s| s.id).collect();
                    } else {
                        self.selected_segments.clear();
                    }
                    self.confirm_bulk_delete = false;
                }
                ui.label(
                    RichText::new(if self.selected_segments.is_empty() {
                        format!("Recorded Clips ({total_segs})")
                    } else {
                        format!("{} of {total_segs} selected", self.selected_segments.len())
                    })
                    .size(13.5)
                    .strong()
                    .color(TEXT_PRIMARY),
                );

                // Contextual bulk actions when clips are selected, or Open Folder when browsing
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if self.selected_segments.is_empty() {
                        if btn_launch(ui, "Open Folder").clicked() {
                            let target_dir = if self.filter_camera != "all" {
                                let cam_sub = self.config.storage.hot_dir.join(&self.filter_camera);
                                if cam_sub.exists() {
                                    cam_sub
                                } else {
                                    self.config.storage.hot_dir.clone()
                                }
                            } else {
                                self.config.storage.hot_dir.clone()
                            };
                            let _ = std::fs::create_dir_all(&target_dir);
                            open_path_in_os(&target_dir.to_string_lossy());
                        }
                    } else {
                        let sel_count = self.selected_segments.len();
                        if self.confirm_bulk_delete {
                            if btn_action(ui, "Cancel", None).clicked() {
                                self.confirm_bulk_delete = false;
                            }
                            if btn_danger(ui, &format!("Confirm Delete ({sel_count})"), true, None)
                                .clicked()
                            {
                                self.confirm_bulk_delete = false;
                                let ids: Vec<uuid::Uuid> =
                                    self.selected_segments.iter().copied().collect();
                                self.request_protected_action(ProtectedAction::DeleteSegments {
                                    ids,
                                    allow_locked: false,
                                });
                            }
                        } else {
                            if btn_danger(ui, "Delete", false, None).clicked() {
                                self.confirm_bulk_delete = true;
                            }
                            if btn_action(ui, "Unlock", None).clicked() {
                                let ids: Vec<uuid::Uuid> =
                                    self.selected_segments.iter().copied().collect();
                                self.request_protected_action(ProtectedAction::UnlockSegments(ids));
                            }
                            if btn_action(ui, "Lock", None).clicked() {
                                let ids: Vec<uuid::Uuid> =
                                    self.selected_segments.iter().copied().collect();
                                let _ = self.engine.db.set_segments_locked(&ids, true);
                                self.selected_segments.clear();
                                self.refresh_db_views();
                                self.set_banner("Selected clips locked", WARN_AMBER);
                            }
                        }
                    }
                });
            });
            cols[1].add_space(8.0);

            let segs_snapshot = self.segments.clone();
            let mut single_lock_toggle: Option<(uuid::Uuid, bool)> = None;
            let mut play_segment: Option<RecordingSegment> = None;
            egui::ScrollArea::vertical()
                .id_salt("seg_scroll")
                .show(&mut cols[1], |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    if segs_snapshot.is_empty() {
                        ui.label(RichText::new("No recorded clips in this window").color(TEXT_MUTED));
                    }
                    for seg in &segs_snapshot {
                        let local_ts: DateTime<Local> = seg.start_time.into();
                        let cam_display = self.camera_display_name(&seg.camera_id);
                        let is_active = seg.end_time.is_none();
                        let display_secs = if is_active {
                            (Utc::now() - seg.start_time).num_seconds().max(0)
                        } else {
                            seg.duration_ms / 1000
                        };
                        let display_bytes = if is_active || seg.size_bytes == 0 {
                            std::fs::metadata(&seg.file_path)
                                .map(|m| m.len() as i64)
                                .unwrap_or(seg.size_bytes)
                        } else {
                            seg.size_bytes
                        };
                        let mut is_sel = self.selected_segments.contains(&seg.id);
                        card_frame().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if ui.checkbox(&mut is_sel, "").changed() {
                                    if is_sel {
                                        self.selected_segments.insert(seg.id);
                                    } else {
                                        self.selected_segments.remove(&seg.id);
                                    }
                                    self.confirm_bulk_delete = false;
                                }
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&cam_display)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        );
                                        if is_active {
                                            ui.label(
                                                RichText::new("RECORDING")
                                                    .size(10.0)
                                                    .strong()
                                                    .color(ERR_ROSE),
                                            );
                                        } else {
                                            ui.label(
                                                RichText::new(seg.tier.to_uppercase())
                                                    .size(10.0)
                                                    .color(TEXT_MUTED),
                                            );
                                        }
                                        if seg.locked {
                                            ui.label(
                                                RichText::new("LOCKED")
                                                    .size(10.0)
                                                    .strong()
                                                    .color(WARN_AMBER),
                                            );
                                        }
                                    });
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  |  {}s  |  {:.1} MB",
                                            local_ts.format("%Y-%m-%d %H:%M:%S"),
                                            display_secs,
                                            display_bytes as f64 / 1_048_576.0
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_SECONDARY),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let lock_lbl = if seg.locked { "Unlock" } else { "Lock" };
                                        if btn_toggle(
                                            ui,
                                            lock_lbl,
                                            seg.locked,
                                            Some(WARN_AMBER),
                                            None,
                                        )
                                        .clicked()
                                        {
                                            single_lock_toggle = Some((seg.id, !seg.locked));
                                        }
                                        if btn_action(ui, "Play", None).clicked() {
                                            play_segment = Some(seg.clone());
                                        }
                                    },
                                );
                            });
                        });
                    }
                });
            if let Some(seg) = play_segment {
                self.play_recording_segment(&seg);
            }
            if let Some((id, target_locked)) = single_lock_toggle {
                if target_locked {
                    let _ = self.engine.db.set_segment_locked(id, true);
                    self.refresh_db_views();
                    self.set_banner("Recording locked", WARN_AMBER);
                } else {
                    self.request_protected_action(ProtectedAction::UnlockSegments(vec![id]));
                }
            }
        });
    }

    fn draw_settings_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (st, lbl) in [
                (SettingsTab::Storage, "Storage & System"),
                (SettingsTab::Security, "Security & PIN"),
                (SettingsTab::Integrations, "Integrations"),
            ] {
                if btn_segment(ui, lbl, self.settings_tab == st).clicked() {
                    self.settings_tab = st;
                }
            }
        });
        ui.add_space(12.0);

        match self.settings_tab {
            SettingsTab::Storage => self.draw_storage_settings(ui),
            SettingsTab::Security => self.draw_security_settings(ui),
            SettingsTab::Integrations => self.draw_integrations_settings(ui),
        }
    }

    fn draw_storage_settings(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_max_width(820.0);
            ui.spacing_mut().item_spacing.y = 14.0;

            card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Recording Directories & Disk Optimization")
                        .size(14.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(10.0);

                egui::Grid::new("storage_dirs_grid")
                    .num_columns(3)
                    .spacing([10.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Hot / New Folder").color(TEXT_SECONDARY));
                        let mut hot = self.config.storage.hot_dir.to_string_lossy().into_owned();
                        if ui
                            .add_sized([420.0, 28.0], egui::TextEdit::singleline(&mut hot))
                            .changed()
                        {
                            self.config.storage.hot_dir = PathBuf::from(&hot);
                            changed = true;
                        }
                        if btn_launch(ui, "Open").clicked() {
                            let _ = std::fs::create_dir_all(&self.config.storage.hot_dir);
                            open_path_in_os(&hot);
                        }
                        ui.end_row();

                        ui.label(RichText::new("Cold / Archive Folder").color(TEXT_SECONDARY));
                        let mut cold = self
                            .config
                            .storage
                            .cold_dir
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if ui
                            .add_sized(
                                [420.0, 28.0],
                                egui::TextEdit::singleline(&mut cold).hint_text("Optional HDD / NAS path"),
                            )
                            .changed()
                        {
                            self.config.storage.cold_dir = if cold.trim().is_empty() {
                                None
                            } else {
                                Some(PathBuf::from(&cold))
                            };
                            changed = true;
                        }
                        ui.add_enabled_ui(!cold.trim().is_empty(), |ui| {
                            if btn_launch(ui, "Open").clicked() {
                                let _ = std::fs::create_dir_all(&cold);
                                open_path_in_os(&cold);
                            }
                        });
                        ui.end_row();

                        ui.label(RichText::new("Alerts / Thumbnails").color(TEXT_SECONDARY));
                        let mut alerts_dir =
                            self.config.storage.alerts_dir.to_string_lossy().into_owned();
                        if ui
                            .add_sized([420.0, 28.0], egui::TextEdit::singleline(&mut alerts_dir))
                            .changed()
                        {
                            self.config.storage.alerts_dir = PathBuf::from(&alerts_dir);
                            changed = true;
                        }
                        if btn_launch(ui, "Open").clicked() {
                            let _ = std::fs::create_dir_all(&self.config.storage.alerts_dir);
                            open_path_in_os(&alerts_dir);
                        }
                        ui.end_row();
                    });

                ui.add_space(12.0);
                // Clearly editable, boxed numeric inputs with labels & units
                ui.columns(3, |cols| {
                    changed |= boxed_num_u64(
                        &mut cols[0],
                        "Max Hot Quota",
                        &mut self.config.storage.max_hot_gb,
                        1..=100_000,
                        "GB",
                    );
                    changed |= boxed_num_u64(
                        &mut cols[1],
                        "Max Cold Quota",
                        &mut self.config.storage.max_cold_gb,
                        1..=500_000,
                        "GB",
                    );
                    changed |= boxed_num_u32(
                        &mut cols[2],
                        "Max Clip Age (0=Off)",
                        &mut self.config.storage.max_age_days,
                        0..=3650,
                        "days",
                    );
                });

                ui.add_space(8.0);
                ui.columns(3, |cols| {
                    changed |= boxed_num_u32(
                        &mut cols[0],
                        "Auto-Split File Length",
                        &mut self.config.storage.segment_seconds,
                        15..=3600,
                        "sec",
                    );
                    changed |= boxed_num_u32(
                        &mut cols[1],
                        "Pre-Trigger RAM Buffer",
                        &mut self.config.storage.pre_trigger_seconds,
                        0..=60,
                        "sec",
                    );
                    changed |= boxed_num_u32(
                        &mut cols[2],
                        "Sequential Write Buffer",
                        &mut self.config.storage.write_buffer_kb,
                        64..=8192,
                        "KB",
                    );
                });

                ui.add_space(10.0);
                // Live Hot Storage usage meter
                let total_bytes: i64 = self.segments.iter().map(|s| s.size_bytes.max(0)).sum();
                let locked_count = self.segments.iter().filter(|s| s.locked).count();
                let used_gb = total_bytes as f64 / 1_073_741_824.0;
                let max_gb = self.config.storage.max_hot_gb.max(1) as f64;
                let frac = (used_gb / max_gb).clamp(0.0, 1.0) as f32;
                let bar_col = if frac > 0.90 {
                    ERR_ROSE
                } else if frac > 0.75 {
                    WARN_AMBER
                } else {
                    ACCENT_BRIGHT
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Hot Storage: {:.2} GB / {} GB  ({} clips, {} locked)",
                            used_gb,
                            self.config.storage.max_hot_gb,
                            self.segments.len(),
                            locked_count
                        ))
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                    );
                });
                let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 6.0), Sense::hover());
                ui.painter().rect_filled(bar_rect, 3.0, BG_INPUT);
                if frac > 0.002 {
                    let fill_rect = Rect::from_min_size(
                        bar_rect.min,
                        Vec2::new((bar_rect.width() * frac).max(4.0), bar_rect.height()),
                    );
                    ui.painter().rect_filled(fill_rect, 3.0, bar_col);
                }

                ui.add_space(10.0);
                if btn_action(ui, "Run Cleanup Now", None).clicked() {
                    match self.engine.run_storage_cleanup(&self.config) {
                        Ok(s) => self.set_banner(
                            format!(
                                "Cleanup: {} archived, {} expired, {} pruned",
                                s.moved_to_cold, s.deleted_expired, s.deleted_quota
                            ),
                            ACCENT_BRIGHT,
                        ),
                        Err(e) => self.set_banner(format!("Cleanup failed: {e}"), ERR_ROSE),
                    }
                }
            });

            card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("GPU & Local AI")
                        .size(14.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                changed |= ui
                    .checkbox(&mut self.config.ai.enabled, "Enable Local Motion & AI Pipeline")
                    .changed();
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("GPU Decode").color(TEXT_SECONDARY));
                    egui::ComboBox::from_id_salt("hw_dec")
                        .selected_text(&self.config.ai.hw_decode)
                        .show_ui(ui, |ui| {
                            for b in ["videotoolbox", "d3d11va", "nvdec", "qsv", "vaapi", "none"] {
                                if ui
                                    .selectable_value(&mut self.config.ai.hw_decode, b.into(), b)
                                    .clicked()
                                {
                                    changed = true;
                                }
                            }
                        });
                    ui.add_space(12.0);
                    ui.label(RichText::new("AI Backend").color(TEXT_SECONDARY));
                    egui::ComboBox::from_id_salt("ai_acc")
                        .selected_text(&self.config.ai.accelerator)
                        .show_ui(ui, |ui| {
                            for a in ["coreml", "directml", "cuda", "openvino", "cpu"] {
                                if ui
                                    .selectable_value(&mut self.config.ai.accelerator, a.into(), a)
                                    .clicked()
                                {
                                    changed = true;
                                }
                            }
                        });
                });
            });

            card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Optional Web Frontend")
                        .size(14.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                let web_toggled = ui
                    .checkbox(
                        &mut self.config.server.web_ui_enabled,
                        "Enable Embedded Web Server",
                    )
                    .changed();
                if web_toggled {
                    changed = true;
                    self.persist_config();
                    self.engine.sync_web_server(self.config.server.web_ui_enabled);
                    self.set_banner(
                        if self.config.server.web_ui_enabled {
                            "Web UI server started"
                        } else {
                            "Web UI server stopped"
                        },
                        ACCENT_BRIGHT,
                    );
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Bind Address").color(TEXT_SECONDARY));
                    changed |= ui
                        .add_sized(
                            [150.0, 28.0],
                            egui::TextEdit::singleline(&mut self.config.server.bind_addr),
                        )
                        .changed();
                    ui.add_space(8.0);
                    ui.label(RichText::new("Port").color(TEXT_SECONDARY));
                    let mut port_u32 = self.config.server.port as u32;
                    if ui
                        .add_sized(
                            [80.0, 28.0],
                            egui::DragValue::new(&mut port_u32).range(1024..=65535),
                        )
                        .changed()
                    {
                        self.config.server.port = port_u32 as u16;
                        changed = true;
                    }
                    if self.config.server.web_ui_enabled && btn_launch(ui, "Open Web UI").clicked() {
                        let url = format!(
                            "http://{}:{}",
                            self.config.server.bind_addr, self.config.server.port
                        );
                        open_path_in_os(&url);
                    }
                });
            });

            if !self.engine.ffmpeg_available {
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 24))
                    .stroke(Stroke::new(1.0_f32, WARN_AMBER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("FFmpeg not found in PATH — install FFmpeg for hardware preview decoding and direct-to-disk fMP4 recording.")
                                .size(12.0)
                                .color(WARN_AMBER),
                        );
                    });
            }
        });

        if changed {
            self.persist_config();
        }
    }

    fn draw_security_settings(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        let has_pin = self.config.security.has_pin();

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_max_width(680.0);
            ui.spacing_mut().item_spacing.y = 14.0;

            card_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("PIN / Password Protection")
                            .size(14.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(if has_pin { "ACTIVE" } else { "NOT SET" })
                                .size(11.0)
                                .strong()
                                .color(if has_pin { ACCENT_BRIGHT } else { TEXT_MUTED }),
                        );
                    });
                });
                ui.add_space(10.0);

                ui.columns(2, |cols| {
                    field_label(&mut cols[0], "New PIN or Password");
                    cols[0].add_sized(
                        [cols[0].available_width(), 28.0],
                        egui::TextEdit::singleline(&mut self.new_pin_draft)
                            .password(true)
                            .hint_text("Enter PIN / password"),
                    );
                    field_label(&mut cols[1], "Confirm PIN");
                    cols[1].add_sized(
                        [cols[1].available_width(), 28.0],
                        egui::TextEdit::singleline(&mut self.confirm_pin_draft)
                            .password(true)
                            .hint_text("Re-enter PIN"),
                    );
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let lbl = if has_pin { "Update PIN" } else { "Set PIN" };
                    if btn_primary(ui, lbl, None).clicked() {
                        if self.new_pin_draft.len() < 4 {
                            self.set_banner("PIN must be at least 4 characters", WARN_AMBER);
                        } else if self.new_pin_draft != self.confirm_pin_draft {
                            self.set_banner("PIN entries do not match", ERR_ROSE);
                        } else {
                            self.config.security.set_pin(&self.new_pin_draft);
                            self.new_pin_draft.clear();
                            self.confirm_pin_draft.clear();
                            changed = true;
                            self.set_banner("PIN saved", ACCENT_BRIGHT);
                        }
                    }

                    if has_pin {
                        if btn_danger(ui, "Remove PIN", false, None).clicked() {
                            self.config.security.set_pin("");
                            changed = true;
                            self.set_banner("PIN removed", TEXT_SECONDARY);
                        }
                        if btn_action(ui, "Lock App Now", None).clicked() {
                            self.app_locked = true;
                            self.pin_entry.clear();
                            self.pin_error = None;
                        }
                    }
                });
            });

            card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Protected Actions")
                        .size(14.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);
                ui.add_enabled_ui(has_pin, |ui| {
                    changed |= ui
                        .checkbox(
                            &mut self.config.security.require_pin_on_boot,
                            "Require PIN on App Startup",
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut self.config.security.require_pin_for_locked_clips,
                            "Require PIN to Unlock or Delete Locked Recordings",
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut self.config.security.require_pin_for_bulk_delete,
                            "Require PIN for Bulk / Filtered Deletion",
                        )
                        .changed();
                });
                if !has_pin {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Set a PIN above to enable these protections.")
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );
                }
            });
        });

        if changed {
            self.persist_config();
        }
    }

    fn request_protected_action(&mut self, action: ProtectedAction) {
        let needs_pin = self.config.security.has_pin()
            && match &action {
                ProtectedAction::UnlockSegments(_) => {
                    self.config.security.require_pin_for_locked_clips
                }
                ProtectedAction::DeleteSegments { .. } => {
                    self.config.security.require_pin_for_bulk_delete
                }
            };
        if needs_pin {
            self.pin_entry.clear();
            self.pin_error = None;
            self.pending_protected = Some(action);
        } else {
            self.execute_protected_action(action);
        }
    }

    fn execute_protected_action(&mut self, action: ProtectedAction) {
        match action {
            ProtectedAction::UnlockSegments(ids) => {
                let count = self.engine.db.set_segments_locked(&ids, false).unwrap_or(0);
                self.selected_segments.clear();
                self.refresh_db_views();
                self.set_banner(format!("Unlocked {count} recording(s)"), ACCENT_BRIGHT);
            }
            ProtectedAction::DeleteSegments { ids, allow_locked } => {
                match self.engine.db.delete_segments_with_files(&ids, allow_locked) {
                    Ok((deleted, skipped)) => {
                        self.selected_segments.clear();
                        self.refresh_db_views();
                        if skipped > 0 {
                            self.set_banner(
                                format!("Deleted {deleted}, skipped {skipped} locked"),
                                WARN_AMBER,
                            );
                        } else {
                            self.set_banner(format!("Deleted {deleted} recording(s)"), TEXT_SECONDARY);
                        }
                    }
                    Err(e) => self.set_banner(format!("Delete failed: {e}"), ERR_ROSE),
                }
            }
        }
    }

    fn draw_boot_lock_screen(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_CANVAS))
            .show(ctx, |ui| {
                let avail = ui.available_size();
                ui.allocate_ui_with_layout(
                    avail,
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        ui.add_space((avail.y * 0.30).max(40.0));
                        Frame::new()
                            .fill(BG_PANEL)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::same(24))
                            .show(ui, |ui| {
                                ui.set_width(300.0);
                                ui.horizontal(|ui| {
                                    draw_brand_mark(ui, &mut self.brand_icon);
                                    ui.label(
                                        RichText::new("Unlock Overlook")
                                            .size(16.0)
                                            .strong()
                                            .color(TEXT_PRIMARY),
                                    );
                                });
                                ui.add_space(12.0);
                                let resp = ui.add_sized(
                                    [ui.available_width(), 32.0],
                                    egui::TextEdit::singleline(&mut self.pin_entry)
                                        .password(true)
                                        .hint_text("Enter PIN / password"),
                                );
                                let submitted = resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));

                                if let Some(err) = &self.pin_error {
                                    ui.add_space(6.0);
                                    ui.label(RichText::new(err).size(12.0).color(ERR_ROSE));
                                }

                                ui.add_space(12.0);
                                if btn_primary(ui, "Unlock", Some(Vec2::new(ui.available_width(), 32.0)))
                                    .clicked()
                                    || submitted
                                {
                                    if self.config.security.verify_pin(&self.pin_entry) {
                                        self.app_locked = false;
                                        self.pin_entry.clear();
                                        self.pin_error = None;
                                    } else {
                                        self.pin_error = Some("Incorrect PIN".to_string());
                                        self.pin_entry.clear();
                                    }
                                }
                            });
                    },
                );
            });
    }

    fn draw_pin_modal(&mut self, ctx: &egui::Context) {
        let mut cancel = false;
        let mut verified = false;

        egui::Window::new("PIN Required")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.set_width(280.0);
                ui.label(
                    RichText::new("Enter your PIN to confirm this action.")
                        .size(12.5)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(8.0);
                let resp = ui.add_sized(
                    [ui.available_width(), 30.0],
                    egui::TextEdit::singleline(&mut self.pin_entry)
                        .password(true)
                        .hint_text("PIN / password"),
                );
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if let Some(err) = &self.pin_error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(err).size(12.0).color(ERR_ROSE));
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if btn_primary(ui, "Confirm", Some(Vec2::new(120.0, 30.0))).clicked() || enter {
                        if self.config.security.verify_pin(&self.pin_entry) {
                            verified = true;
                        } else {
                            self.pin_error = Some("Incorrect PIN".to_string());
                            self.pin_entry.clear();
                        }
                    }
                    if btn_action(ui, "Cancel", Some(Vec2::new(90.0, 30.0))).clicked() {
                        cancel = true;
                    }
                });
            });

        if verified {
            if let Some(act) = self.pending_protected.take() {
                self.pin_entry.clear();
                self.pin_error = None;
                self.execute_protected_action(act);
            }
        } else if cancel {
            self.pending_protected = None;
            self.pin_entry.clear();
            self.pin_error = None;
        }
    }

    fn draw_integrations_settings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if btn_action(ui, "+ Webhook", None).clicked() {
                self.config.providers.push(ProviderConfig::Webhook {
                    id: format!("wh_{}", self.config.providers.len() + 1),
                    name: "Webhook".into(),
                    enabled: true,
                    url: "https://example.com/hook".into(),
                    secret: None,
                });
                self.persist_config();
            }
            if btn_action(ui, "+ SMTP Email", None).clicked() {
                self.config.providers.push(ProviderConfig::Smtp {
                    id: format!("smtp_{}", self.config.providers.len() + 1),
                    name: "Email".into(),
                    enabled: true,
                    host: "smtp.gmail.com".into(),
                    port: 587,
                    username: String::new(),
                    password: String::new(),
                    from: "overlook@example.com".into(),
                    to: vec!["you@example.com".into()],
                    use_starttls: true,
                });
                self.persist_config();
            }
            if btn_action(ui, "+ ntfy Push", None).clicked() {
                self.config.providers.push(ProviderConfig::Ntfy {
                    id: format!("ntfy_{}", self.config.providers.len() + 1),
                    name: "ntfy".into(),
                    enabled: true,
                    server_url: "https://ntfy.sh".into(),
                    topic: "overlook-alerts".into(),
                    token: None,
                });
                self.persist_config();
            }
            if btn_action(ui, "+ Discord", None).clicked() {
                self.config.providers.push(ProviderConfig::Discord {
                    id: format!("disc_{}", self.config.providers.len() + 1),
                    name: "Discord".into(),
                    enabled: true,
                    webhook_url: String::new(),
                });
                self.persist_config();
            }
        });
        ui.add_space(10.0);

        let mut remove_idx = None;
        let mut test_provider: Option<ProviderConfig> = None;
        let mut changed = false;

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.set_max_width(820.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            for (i, prov) in self.config.providers.iter_mut().enumerate() {
                let prov_snapshot = prov.clone();
                card_frame().show(ui, |ui| match prov {
                    ProviderConfig::Webhook { name, enabled, url, .. } => {
                        ui.horizontal(|ui| {
                            changed |= ui.checkbox(enabled, "").changed();
                            changed |= ui.text_edit_singleline(name).changed();
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if btn_danger(ui, "Remove", false, None).clicked() {
                                    remove_idx = Some(i);
                                }
                                if btn_action(ui, "Test", None).clicked() {
                                    test_provider = Some(prov_snapshot.clone());
                                }
                            });
                        });
                        ui.add_space(4.0);
                        changed |= ui
                            .add_sized([ui.available_width(), 26.0], egui::TextEdit::singleline(url))
                            .changed();
                    }
                    ProviderConfig::Ntfy { name, enabled, server_url, topic, .. } => {
                        ui.horizontal(|ui| {
                            changed |= ui.checkbox(enabled, "").changed();
                            changed |= ui.text_edit_singleline(name).changed();
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if btn_danger(ui, "Remove", false, None).clicked() {
                                    remove_idx = Some(i);
                                }
                                if btn_action(ui, "Test", None).clicked() {
                                    test_provider = Some(prov_snapshot.clone());
                                }
                            });
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            changed |= ui.text_edit_singleline(server_url).changed();
                            changed |= ui.text_edit_singleline(topic).changed();
                        });
                    }
                    ProviderConfig::Discord { name, enabled, webhook_url, .. } => {
                        ui.horizontal(|ui| {
                            changed |= ui.checkbox(enabled, "").changed();
                            changed |= ui.text_edit_singleline(name).changed();
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if btn_danger(ui, "Remove", false, None).clicked() {
                                    remove_idx = Some(i);
                                }
                                if btn_action(ui, "Test", None).clicked() {
                                    test_provider = Some(prov_snapshot.clone());
                                }
                            });
                        });
                        ui.add_space(4.0);
                        changed |= ui
                            .add_sized(
                                [ui.available_width(), 26.0],
                                egui::TextEdit::singleline(webhook_url),
                            )
                            .changed();
                    }
                    ProviderConfig::Smtp { name, enabled, host, port, username, from, .. } => {
                        ui.horizontal(|ui| {
                            changed |= ui.checkbox(enabled, "").changed();
                            changed |= ui.text_edit_singleline(name).changed();
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if btn_danger(ui, "Remove", false, None).clicked() {
                                    remove_idx = Some(i);
                                }
                                if btn_action(ui, "Test", None).clicked() {
                                    test_provider = Some(prov_snapshot.clone());
                                }
                            });
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            changed |= ui.text_edit_singleline(host).changed();
                            changed |= ui.add(egui::DragValue::new(port)).changed();
                            changed |= ui.text_edit_singleline(username).changed();
                            changed |= ui.text_edit_singleline(from).changed();
                        });
                    }
                    _ => {
                        ui.horizontal(|ui| {
                            ui.label(format!("{prov:?}"));
                            if btn_danger(ui, "Remove", false, None).clicked() {
                                remove_idx = Some(i);
                            }
                        });
                    }
                });
            }
        });

        if let Some(i) = remove_idx {
            self.config.providers.remove(i);
            changed = true;
        }
        if let Some(p) = test_provider {
            let alerts = self.engine.alerts.clone();
            let res = self.engine.rt.block_on(async move { alerts.test_provider(&p).await });
            match res {
                Ok(()) => self.set_banner("Test alert delivered", ACCENT_BRIGHT),
                Err(e) => self.set_banner(format!("Test failed: {e}"), ERR_ROSE),
            }
        }
        if changed {
            self.persist_config();
        }
    }

    /// Context-aware VMS power-user keyboard shortcuts (inactive while typing in any input).
    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() || self.pending_protected.is_some() {
            return;
        }

        let (esc, k1, k2, k3, k0, kr, ks, kb, ka, kl, kf, left, right, help) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::Num1),
                i.key_pressed(egui::Key::Num2),
                i.key_pressed(egui::Key::Num3),
                i.key_pressed(egui::Key::Num0),
                i.key_pressed(egui::Key::R),
                i.key_pressed(egui::Key::S),
                i.key_pressed(egui::Key::B),
                i.key_pressed(egui::Key::A),
                i.key_pressed(egui::Key::L),
                i.key_pressed(egui::Key::F),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::Questionmark)
                    || (i.key_pressed(egui::Key::Slash) && i.modifiers.shift),
            )
        });

        if help {
            self.show_shortcuts_modal = !self.show_shortcuts_modal;
            return;
        }
        if esc {
            if self.show_shortcuts_modal {
                self.show_shortcuts_modal = false;
            } else if self.show_layout_popover {
                self.show_layout_popover = false;
            } else if self.editing_cam.is_some() {
                self.editing_cam = None;
                self.zone_edit_mode = false;
            } else if self.show_discovery_panel {
                self.show_discovery_panel = false;
            } else if self.enlarged_zoom > 1.01 {
                self.enlarged_zoom = 1.0;
                self.enlarged_pan = Vec2::ZERO;
            } else if self.enlarged_cam.is_some() {
                self.handle_camera_action(CameraAction::ExitEnlarge);
            }
            return;
        }
        if k1 {
            self.active_tab = MainTab::Live;
            self.refresh_db_views();
        } else if k2 {
            self.active_tab = MainTab::Events;
            self.refresh_db_views();
        } else if k3 {
            self.active_tab = MainTab::Settings;
        } else if k0 && self.enlarged_cam.is_some() {
            self.enlarged_zoom = 1.0;
            self.enlarged_pan = Vec2::ZERO;
        } else if ka {
            let now_armed = self.engine.toggle_armed();
            self.set_banner(
                if now_armed { "System Armed" } else { "System Disarmed" },
                if now_armed { STATUS_OK } else { WARN_AMBER },
            );
        } else if kl && self.active_tab == MainTab::Live {
            self.show_layout_popover = !self.show_layout_popover;
        } else if kf {
            let is_max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_max));
        } else if kr {
            if let Some(id) = self.enlarged_cam.clone().or_else(|| self.selected_cam_id.clone()) {
                self.handle_camera_action(CameraAction::ToggleManualRec(id));
            }
        } else if ks {
            if let Some(id) = self.enlarged_cam.clone().or_else(|| self.selected_cam_id.clone()) {
                self.handle_camera_action(CameraAction::Snapshot(id));
            }
        } else if kb {
            if let Some(id) = self.enlarged_cam.clone().or_else(|| self.selected_cam_id.clone()) {
                self.handle_camera_action(CameraAction::Bookmark(id));
            }
        } else if left {
            if let Some(prev) = self
                .events
                .iter()
                .filter(|e| e.timestamp < self.playhead - chrono::Duration::seconds(1))
                .max_by_key(|e| e.timestamp)
            {
                self.playhead = prev.timestamp;
            }
        } else if right {
            if let Some(next) = self
                .events
                .iter()
                .filter(|e| e.timestamp > self.playhead + chrono::Duration::seconds(1))
                .min_by_key(|e| e.timestamp)
            {
                self.playhead = next.timestamp;
            }
        }
    }

    fn draw_shortcuts_modal(&mut self, ctx: &egui::Context) {
        let mut close = false;
        egui::Window::new("Keyboard Shortcuts")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.set_width(340.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Keyboard Shortcuts")
                            .size(14.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if draw_close_icon_button(ui) {
                            close = true;
                        }
                    });
                });
                ui.add_space(10.0);
                egui::Grid::new("shortcuts_grid")
                    .num_columns(2)
                    .spacing([18.0, 6.0])
                    .show(ui, |ui| {
                        for (key, desc) in [
                            ("1 / 2 / 3", "Switch Live / Events / Settings"),
                            ("R", "Toggle manual recording on active camera"),
                            ("S", "Take snapshot on active camera"),
                            ("B", "Bookmark moment & lock active clip"),
                            ("A", "Toggle Armed / Disarmed"),
                            ("L", "Toggle Layout configurator"),
                            ("F", "Toggle maximized window"),
                            ("Scroll / Drag", "Digital zoom & pan (enlarged view)"),
                            ("0", "Reset digital zoom to 1.0x"),
                            ("Left / Right", "Jump to previous / next timeline event"),
                            ("Esc", "Reset zoom / exit enlarged / close drawer"),
                            ("?", "Toggle this shortcut reference"),
                        ] {
                            ui.label(RichText::new(key).monospace().size(11.5).color(ACCENT_BRIGHT));
                            ui.label(RichText::new(desc).size(11.5).color(TEXT_SECONDARY));
                            ui.end_row();
                        }
                    });
            });
        if close {
            self.show_shortcuts_modal = false;
        }
    }
}

fn normalize_weights(saved: &[f32], count: usize) -> Vec<f32> {
    if count == 0 {
        return Vec::new();
    }
    if saved.len() == count {
        let sum: f32 = saved.iter().copied().filter(|v| v.is_finite() && *v > 0.01).sum();
        if sum > 0.01 {
            return saved.iter().map(|v| (*v).max(0.05) / sum).collect();
        }
    }
    vec![1.0 / count as f32; count]
}

fn adjust_adjacent_weights(weights: &mut [f32], idx: usize, delta: f32, min_share: f32) {
    if idx + 1 >= weights.len() {
        return;
    }
    let pair_sum = weights[idx] + weights[idx + 1];
    let lo = min_share.min(pair_sum * 0.45);
    let hi = (pair_sum - lo).max(lo);
    let next_a = (weights[idx] + delta).clamp(lo, hi);
    weights[idx] = next_a;
    weights[idx + 1] = pair_sum - next_a;
}

/// Interactive vertical splitter overlaid on a flush seam between horizontal DVR panes.
/// Returns `(drag_dx, drag_stopped, double_clicked)`.
fn draw_v_splitter(
    ui: &mut egui::Ui,
    seam_x: f32,
    y_top: f32,
    y_bot: f32,
    id: egui::Id,
) -> (f32, bool, bool) {
    let hit_rect = Rect::from_min_max(
        Pos2::new(seam_x - 3.5, y_top),
        Pos2::new(seam_x + 3.5, y_bot),
    );
    let resp = ui.interact(hit_rect, id, Sense::click_and_drag());
    let active = resp.hovered() || resp.dragged();
    if active {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    let t = ui.ctx().animate_bool_with_time(id.with("hov"), active, 0.11);
    if t > 0.005 {
        let col = if resp.dragged() {
            ACCENT_BRIGHT
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, (t * 140.0).round() as u8)
        };
        let bar = Rect::from_min_max(
            Pos2::new(seam_x - 1.0, y_top),
            Pos2::new(seam_x + 1.0, y_bot),
        );
        ui.painter().rect_filled(bar, 0.0, col);
    }
    let dx = if resp.dragged() { resp.drag_delta().x } else { 0.0 };
    (dx, resp.drag_stopped(), resp.double_clicked())
}

/// Interactive horizontal splitter overlaid on a flush seam between stacked DVR panes.
/// Returns `(drag_dy, drag_stopped, double_clicked)`.
fn draw_h_splitter(
    ui: &mut egui::Ui,
    x_left: f32,
    x_right: f32,
    seam_y: f32,
    id: egui::Id,
) -> (f32, bool, bool) {
    let hit_rect = Rect::from_min_max(
        Pos2::new(x_left, seam_y - 3.5),
        Pos2::new(x_right, seam_y + 3.5),
    );
    let resp = ui.interact(hit_rect, id, Sense::click_and_drag());
    let active = resp.hovered() || resp.dragged();
    if active {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
    }
    let t = ui.ctx().animate_bool_with_time(id.with("hov"), active, 0.11);
    if t > 0.005 {
        let col = if resp.dragged() {
            ACCENT_BRIGHT
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, (t * 140.0).round() as u8)
        };
        let bar = Rect::from_min_max(
            Pos2::new(x_left, seam_y - 1.0),
            Pos2::new(x_right, seam_y + 1.0),
        );
        ui.painter().rect_filled(bar, 0.0, col);
    }
    let dy = if resp.dragged() { resp.drag_delta().y } else { 0.0 };
    (dy, resp.drag_stopped(), resp.double_clicked())
}

#[cfg(windows)]
fn draw_win_minimize_btn(ui: &mut egui::Ui) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(42.0, 44.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let t = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), 0.11);
    let bg = Color32::from_rgba_unmultiplied(255, 255, 255, (t * 22.0).round() as u8);
    let fg = if resp.hovered() { TEXT_PRIMARY } else { TEXT_SECONDARY };
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0.0, bg);
    let c = rect.center();
    p.line_segment(
        [Pos2::new(c.x - 5.5, c.y + 1.0), Pos2::new(c.x + 5.5, c.y + 1.0)],
        Stroke::new(1.3_f32, fg),
    );
    resp.on_hover_text("Minimize").clicked()
}

#[cfg(windows)]
fn draw_win_maximize_btn(ui: &mut egui::Ui, is_maximized: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(42.0, 44.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let t = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), 0.11);
    let bg = Color32::from_rgba_unmultiplied(255, 255, 255, (t * 22.0).round() as u8);
    let fg = if resp.hovered() { TEXT_PRIMARY } else { TEXT_SECONDARY };
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0.0, bg);
    let c = rect.center();
    if is_maximized {
        let back = Rect::from_center_size(Pos2::new(c.x + 1.5, c.y - 1.5), Vec2::splat(8.5));
        let front = Rect::from_center_size(Pos2::new(c.x - 1.5, c.y + 1.5), Vec2::splat(8.5));
        p.rect_stroke(back, 1.0, Stroke::new(1.2_f32, fg), egui::StrokeKind::Inside);
        p.rect_filled(front, 1.0, BG_PANEL);
        p.rect_stroke(front, 1.0, Stroke::new(1.2_f32, fg), egui::StrokeKind::Inside);
    } else {
        let sq = Rect::from_center_size(c, Vec2::splat(10.0));
        p.rect_stroke(sq, 1.0, Stroke::new(1.2_f32, fg), egui::StrokeKind::Inside);
    }
    resp.on_hover_text(if is_maximized { "Restore" } else { "Maximize" })
        .clicked()
}

#[cfg(windows)]
fn draw_win_close_btn(ui: &mut egui::Ui) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(44.0, 44.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let t = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), 0.11);
    let bg = Color32::from_rgba_unmultiplied(239, 68, 68, (t * 225.0).round() as u8);
    let fg = if resp.hovered() { Color32::WHITE } else { TEXT_SECONDARY };
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 0.0, bg);
    let c = rect.center();
    let d = 5.0;
    p.line_segment(
        [Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)],
        Stroke::new(1.4_f32, fg),
    );
    p.line_segment(
        [Pos2::new(c.x + d, c.y - d), Pos2::new(c.x - d, c.y + d)],
        Stroke::new(1.4_f32, fg),
    );
    resp.on_hover_text("Close").clicked()
}

#[cfg(windows)]
fn handle_borderless_resize(ctx: &egui::Context) {
    let rect = ctx.screen_rect();
    let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
        return;
    };
    let margin = 6.0;
    let left = pos.x <= rect.left() + margin;
    let right = pos.x >= rect.right() - margin;
    let top = pos.y <= rect.top() + margin;
    let bottom = pos.y >= rect.bottom() - margin;

    let dir = match (left, right, top, bottom) {
        (true, _, true, _) => Some((egui::ResizeDirection::NorthWest, egui::CursorIcon::ResizeNwSe)),
        (_, true, true, _) => Some((egui::ResizeDirection::NorthEast, egui::CursorIcon::ResizeNeSw)),
        (true, _, _, true) => Some((egui::ResizeDirection::SouthWest, egui::CursorIcon::ResizeNeSw)),
        (_, true, _, true) => Some((egui::ResizeDirection::SouthEast, egui::CursorIcon::ResizeNwSe)),
        (true, _, _, _) => Some((egui::ResizeDirection::West, egui::CursorIcon::ResizeHorizontal)),
        (_, true, _, _) => Some((egui::ResizeDirection::East, egui::CursorIcon::ResizeHorizontal)),
        (_, _, true, _) => Some((egui::ResizeDirection::North, egui::CursorIcon::ResizeVertical)),
        (_, _, _, true) => Some((egui::ResizeDirection::South, egui::CursorIcon::ResizeVertical)),
        _ => None,
    };

    if let Some((resize_dir, cursor)) = dir {
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(resize_dir));
        }
    }
}

/// Conventional circular Record / Stop button (crimson dot inside ring; square stop when recording).
fn draw_conventional_record_btn(ui: &mut egui::Ui, is_recording: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let t = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), 0.11);
    let p = ui.painter_at(rect);
    let c = rect.center();
    let ring_col = if is_recording {
        ERR_ROSE
    } else if resp.hovered() {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };
    p.circle_filled(
        c,
        14.0,
        if is_recording {
            Color32::from_rgba_unmultiplied(239, 68, 68, (36.0 + t * 28.0).round() as u8)
        } else {
            BG_INPUT
        },
    );
    if !is_recording && t > 0.005 {
        p.circle_filled(
            c,
            14.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, (t * 24.0).round() as u8),
        );
    }
    p.circle_stroke(c, 13.0, Stroke::new(1.6_f32, ring_col));
    if is_recording {
        let sq = Rect::from_center_size(c, Vec2::splat(9.5));
        p.rect_filled(sq, 2.0, ERR_ROSE);
    } else {
        p.circle_filled(c, 5.5, ERR_ROSE);
    }
    resp.on_hover_text(if is_recording {
        "Stop Manual Recording"
    } else {
        "Start Manual Recording"
    })
    .clicked()
}

/// Crisp, standard geometric `X` close icon button with smooth light hover highlight.
fn draw_close_icon_button(ui: &mut egui::Ui) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let t = ui.ctx().animate_bool_with_time(resp.id.with("hov"), resp.hovered(), 0.11);
    let bg = Color32::from_rgba_unmultiplied(255, 255, 255, (t * 22.0).round() as u8);
    let fg = if resp.hovered() {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 6.0, bg);
    let c = rect.center();
    let d = 4.8;
    p.line_segment(
        [Pos2::new(c.x - d, c.y - d), Pos2::new(c.x + d, c.y + d)],
        Stroke::new(1.6_f32, fg),
    );
    p.line_segment(
        [Pos2::new(c.x + d, c.y - d), Pos2::new(c.x - d, c.y + d)],
        Stroke::new(1.6_f32, fg),
    );
    resp.on_hover_text("Close").clicked()
}

fn boxed_num_u64(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut u64,
    range: std::ops::RangeInclusive<u64>,
    unit: &str,
) -> bool {
    let mut changed = false;
    ui.vertical(|ui| {
        ui.label(RichText::new(label).size(11.5).color(TEXT_SECONDARY));
        Frame::new()
            .fill(BG_INPUT)
            .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::DragValue::new(value)
                            .range(range)
                            .speed(1.0),
                    );
                    if resp.changed() {
                        changed = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(unit).size(11.0).color(TEXT_MUTED));
                    });
                });
            });
    });
    changed
}

fn boxed_num_u32(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut u32,
    range: std::ops::RangeInclusive<u32>,
    unit: &str,
) -> bool {
    let mut changed = false;
    ui.vertical(|ui| {
        ui.label(RichText::new(label).size(11.5).color(TEXT_SECONDARY));
        Frame::new()
            .fill(BG_INPUT)
            .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::DragValue::new(value)
                            .range(range)
                            .speed(1.0),
                    );
                    if resp.changed() {
                        changed = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(unit).size(11.0).color(TEXT_MUTED));
                    });
                });
            });
    });
    changed
}

/// Computes the largest centered rectangle inside `container` matching `aspect` (width / height)
/// so video frames are responsively scaled and never squashed or stretched.
fn fit_aspect_rect(container: Rect, aspect: f32) -> Rect {
    let safe_aspect = aspect.clamp(0.25, 4.0);
    let cw = container.width().max(1.0);
    let ch = container.height().max(1.0);
    let container_aspect = cw / ch;
    let (w, h) = if container_aspect > safe_aspect {
        (ch * safe_aspect, ch)
    } else {
        (cw, cw / safe_aspect)
    };
    Rect::from_center_size(container.center(), Vec2::new(w, h))
}

fn draw_brand_mark(ui: &mut egui::Ui, cache: &mut Option<TextureHandle>) {
    if cache.is_none() {
        if let Ok(img) = image::load_from_memory(APP_ICON_PNG) {
            let rgba = img.to_rgba8();
            let ci = ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                rgba.as_raw(),
            );
            *cache = Some(ui.ctx().load_texture("overlook_brand_icon", ci, TextureOptions::LINEAR));
        }
    }
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
    if let Some(tex) = cache.as_ref() {
        ui.painter_at(rect).image(
            tex.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    }
}

fn card_frame() -> Frame {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.5).color(TEXT_SECONDARY));
}

fn extract_host(rtsp_url: &str) -> Option<&str> {
    let rest = rtsp_url.strip_prefix("rtsp://")?;
    let host_port = rest.split('/').next()?;
    let host_only = host_port.rsplit('@').next()?;
    host_only.split(':').next()
}

/// Copies a file using shared-read access so actively-written fMP4 recordings can be
/// snapshotted for instant playback on Windows without "used by another process" errors.
fn copy_shared_file(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<u64> {
    let mut reader = std::fs::File::open(src)?;
    let mut writer = std::fs::File::create(dst)?;
    std::io::copy(&mut reader, &mut writer)
}

fn open_path_in_os(path: &str) {
    #[cfg(windows)]
    {
        let resolved = if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            let p = PathBuf::from(path);
            let abs = std::fs::canonicalize(&p)
                .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(&p)))
                .unwrap_or(p);
            let s = abs.to_string_lossy();
            s.strip_prefix(r"\\?\").unwrap_or(&s).replace('/', "\\")
        };
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &resolved])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

fn default_config_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        // When launched from a read-only macOS .app bundle, store config in ~/Library/Application Support/Overlook
        if let Ok(exe) = std::env::current_exe() {
            if exe.to_string_lossy().contains(".app/Contents/MacOS") {
                if let Ok(home) = std::env::var("HOME") {
                    return PathBuf::from(home)
                        .join("Library/Application Support/Overlook/overlook.toml");
                }
            }
        }
    }
    PathBuf::from("data/overlook.toml")
}

fn configure_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.interact_size = Vec2::new(36.0, 26.0);
    // Solid, always-visible scrollbars (never disappear on idle)
    style.spacing.scroll = egui::style::ScrollStyle::solid();

    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CANVAS;
    visuals.panel_fill = BG_PANEL;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 38, 44);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(72, 72, 82));
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_fill = Color32::from_rgb(46, 46, 54);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(125, 170, 220, 48);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_BRIGHT);

    style.visuals = visuals;
    ctx.set_style(style);
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let engine = OverlookEngine::start(default_config_path())
        .expect("failed to start Overlook NVR engine");

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Overlook")
        .with_inner_size([1360.0, 840.0])
        .with_min_inner_size([960.0, 600.0])
        .with_resizable(true);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    #[cfg(windows)]
    {
        viewport = viewport.with_decorations(false);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Overlook",
        native_options,
        Box::new(move |cc| {
            configure_theme(&cc.egui_ctx);
            Ok(Box::new(OverlookApp::new(engine)))
        }),
    )
}
