#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod timeline;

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
    DetectionZone, EventFilter, MotionSettings, OverlookConfig, Point2D, ProviderConfig,
    PtzPreset, RecordingMode, RecordingSegment, SegmentFilter,
};
use overlook_ingest::{normalize_rtsp_input, preset_for_vendor, PtzCommand, VENDOR_PRESETS};
use tracing_subscriber::EnvFilter;

use crate::engine::OverlookEngine;
use crate::timeline::{draw_timeline, TimelineZoom};

// Refined Zinc + Emerald utility palette
const BG_CANVAS: Color32 = Color32::from_rgb(9, 9, 11);
const BG_PANEL: Color32 = Color32::from_rgb(15, 15, 19);
const BG_CARD: Color32 = Color32::from_rgb(22, 22, 28);
const BG_INPUT: Color32 = Color32::from_rgb(13, 13, 18);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(42, 42, 52);
const BORDER_INPUT: Color32 = Color32::from_rgb(60, 60, 74);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 244, 245);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(161, 161, 170);
const TEXT_MUTED: Color32 = Color32::from_rgb(113, 113, 122);
const ACCENT: Color32 = Color32::from_rgb(16, 185, 129);
const ACCENT_BRIGHT: Color32 = Color32::from_rgb(52, 211, 153);
const WARN_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ERR_ROSE: Color32 = Color32::from_rgb(244, 63, 94);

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
    textures: HashMap<String, (u64, TextureHandle)>,
    thumb_cache: HashMap<String, TextureHandle>,
    telemetry: HashMap<String, CameraTelemetry>,
    recording_ids: HashSet<String>,
    last_poll: Instant,

    // Discovery drawer & minimalist PTZ HUD state
    show_discovery_panel: bool,
    show_ptz_hud: bool,
    ptz_active_cam: Option<String>,
    light_states: HashMap<String, bool>,

    // Timeline & Event Search
    timeline_zoom: TimelineZoom,
    playhead: DateTime<Utc>,
    segments: Vec<RecordingSegment>,
    events: Vec<DetectionEvent>,
    selected_segments: HashSet<uuid::Uuid>,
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
            textures: HashMap::new(),
            thumb_cache: HashMap::new(),
            telemetry: HashMap::new(),
            recording_ids: HashSet::new(),
            last_poll: Instant::now() - Duration::from_secs(10),
            show_discovery_panel: false,
            show_ptz_hud: false,
            ptz_active_cam: None,
            light_states: HashMap::new(),
            timeline_zoom: TimelineZoom::SixHours,
            playhead: Utc::now(),
            segments: Vec::new(),
            events: Vec::new(),
            selected_segments: HashSet::new(),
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
        };
        app.refresh_db_views();
        app
    }

    fn set_banner(&mut self, msg: impl Into<String>, color: Color32) {
        self.banner = Some((msg.into(), color, Instant::now()));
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
            }
            CameraAction::ExitEnlarge => {
                self.enlarged_cam = None;
                self.zone_edit_mode = false;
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

        self.poll_live_state(ctx);
        if self.active_tab == MainTab::Live || self.show_discovery_panel {
            ctx.request_repaint_after(Duration::from_millis(66));
        }

        if let Some((_, _, ts)) = &self.banner {
            if ts.elapsed() > Duration::from_secs(4) {
                self.banner = None;
            }
        }

        // Concise, deliberate Top Header
        egui::TopBottomPanel::top("header")
            .exact_height(52.0)
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .inner_margin(Margin::symmetric(16, 0))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;

                    draw_brand_mark(ui);
                    ui.label(
                        RichText::new("Overlook")
                            .strong()
                            .size(15.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);

                    for (tab, label) in [
                        (MainTab::Live, "Live"),
                        (MainTab::Events, "Events"),
                        (MainTab::Settings, "Settings"),
                    ] {
                        let active = self.active_tab == tab;
                        let btn = egui::Button::new(
                            RichText::new(label)
                                .size(13.0)
                                .color(if active { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                        )
                        .fill(if active { BG_CARD } else { Color32::TRANSPARENT })
                        .stroke(if active {
                            Stroke::new(1.0_f32, BORDER_SUBTLE)
                        } else {
                            Stroke::NONE
                        })
                        .corner_radius(CornerRadius::same(6));
                        if ui.add(btn).clicked() {
                            self.active_tab = tab;
                            if matches!(tab, MainTab::Live | MainTab::Events) {
                                self.refresh_db_views();
                            }
                        }
                    }

                    if let Some((msg, color, _)) = &self.banner {
                        ui.add_space(8.0);
                        ui.label(RichText::new(msg).size(12.0).color(*color));
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        if self.active_tab == MainTab::Live {
                            let add_btn = egui::Button::new(
                                RichText::new("+ Camera")
                                    .size(12.5)
                                    .strong()
                                    .color(BG_CANVAS),
                            )
                            .fill(ACCENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(6));
                            if ui.add(add_btn).clicked() {
                                self.open_new_camera();
                            }

                            if ui.button("Scan").clicked() {
                                self.editing_cam = None;
                                self.show_discovery_panel = true;
                                self.engine.start_network_scan();
                            }
                        }

                        // Profile selector
                        egui::ComboBox::from_id_salt("profile_select")
                            .selected_text(&self.config.active_profile)
                            .width(84.0)
                            .show_ui(ui, |ui| {
                                let names: Vec<String> =
                                    self.config.profiles.iter().map(|p| p.name.clone()).collect();
                                for name in names {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.active_profile,
                                            name.clone(),
                                            name,
                                        )
                                        .clicked()
                                    {
                                        self.persist_config();
                                    }
                                }
                            });

                        // Global Armed / Disarmed Shield (Blue Iris traffic light equivalent)
                        let armed = self.engine.is_armed();
                        let shield_btn = egui::Button::new(
                            RichText::new(if armed { "Armed" } else { "Disarmed" })
                                .size(11.5)
                                .strong()
                                .color(if armed { ACCENT_BRIGHT } else { WARN_AMBER }),
                        )
                        .fill(if armed {
                            Color32::from_rgba_unmultiplied(16, 185, 129, 22)
                        } else {
                            Color32::from_rgba_unmultiplied(245, 158, 11, 24)
                        })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if armed {
                                Color32::from_rgba_unmultiplied(16, 185, 129, 70)
                            } else {
                                Color32::from_rgba_unmultiplied(245, 158, 11, 90)
                            },
                        ))
                        .corner_radius(CornerRadius::same(6));
                        if ui.add(shield_btn).clicked() {
                            let now_armed = self.engine.toggle_armed();
                            self.set_banner(
                                if now_armed {
                                    "Alerts & motion armed"
                                } else {
                                    "Alerts & motion paused"
                                },
                                if now_armed { ACCENT_BRIGHT } else { WARN_AMBER },
                            );
                        }

                        // Optional Web UI launch button (only when enabled)
                        if self.config.server.web_ui_enabled {
                            let web_url = format!(
                                "http://{}:{}",
                                self.config.server.bind_addr, self.config.server.port
                            );
                            let web_btn = egui::Button::new(
                                RichText::new("Web UI").size(12.0).color(ACCENT_BRIGHT),
                            )
                            .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 22))
                            .stroke(Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(16, 185, 129, 75),
                            ))
                            .corner_radius(CornerRadius::same(6));
                            if ui.add(web_btn).clicked() {
                                open_path_in_os(&web_url);
                            }
                        }
                    });
                });
            });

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
                    let res = draw_timeline(
                        ui,
                        &mut self.timeline_zoom,
                        &mut self.playhead,
                        &self.segments,
                        &self.events,
                    );
                    if let Some(ev) = res.selected_event {
                        self.selected_cam_id = Some(ev.camera_id.clone());
                    }
                    if let Some(seg) = res.clicked_segment {
                        open_path_in_os(&seg.file_path);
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

        // Main Center Workspace
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_CANVAS).inner_margin(Margin::same(14)))
            .show(ctx, |ui| match self.active_tab {
                MainTab::Live => self.draw_live_wall(ui),
                MainTab::Events => self.draw_events_view(ctx, ui),
                MainTab::Settings => self.draw_settings_view(ui),
            });

        // Optional PIN verification modal for protected actions (unlock / bulk delete)
        if self.pending_protected.is_some() {
            self.draw_pin_modal(ctx);
        }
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
                        if ui
                            .add_sized([116.0, 34.0], egui::Button::new("Scan Network"))
                            .clicked()
                        {
                            self.show_discovery_panel = true;
                            self.engine.start_network_scan();
                        }
                        let add = egui::Button::new(
                            RichText::new("+ Add Camera").strong().color(BG_CANVAS),
                        )
                        .fill(ACCENT)
                        .stroke(Stroke::NONE);
                        if ui.add_sized([120.0, 34.0], add).clicked() {
                            self.open_new_camera();
                        }
                    });
                },
            );
            return;
        }

        let mut pending_action: Option<CameraAction> = None;

        // Enlarged single-camera focus mode with Manual Recording (REC) toolbar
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
                Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if ui.button("< All Cameras").clicked() {
                                pending_action = Some(CameraAction::ExitEnlarge);
                            }
                            ui.separator();
                            ui.label(RichText::new(&cam.name).strong().size(13.5).color(TEXT_PRIMARY));

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Settings").clicked() {
                                    pending_action = Some(CameraAction::OpenSettings(cam.id.clone()));
                                }
                                if ui.button("Snapshot").clicked() {
                                    pending_action = Some(CameraAction::Snapshot(cam.id.clone()));
                                }

                                // Minimalist togglable PTZ / Zoom / Light Controls HUD button
                                if has_hw_controls {
                                    let hud_active = self.show_ptz_hud;
                                    let ctrl_btn = egui::Button::new(
                                        RichText::new("Controls")
                                            .size(12.0)
                                            .strong()
                                            .color(if hud_active { BG_CANVAS } else { TEXT_PRIMARY }),
                                    )
                                    .fill(if hud_active { ACCENT } else { BG_CARD })
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if hud_active { ACCENT } else { BORDER_SUBTLE },
                                    ))
                                    .corner_radius(CornerRadius::same(6));
                                    if ui.add(ctrl_btn).clicked() {
                                        pending_action = Some(CameraAction::TogglePtzHud);
                                    }
                                }

                                // Per-camera Audio Recording Toggle
                                let audio_on = cam.audio_enabled;
                                let audio_btn = egui::Button::new(
                                    RichText::new(if audio_on { "Audio ON" } else { "Audio OFF" })
                                        .size(11.5)
                                        .color(if audio_on { ACCENT_BRIGHT } else { TEXT_MUTED }),
                                )
                                .fill(if audio_on {
                                    Color32::from_rgba_unmultiplied(16, 185, 129, 22)
                                } else {
                                    BG_CARD
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if audio_on {
                                        Color32::from_rgba_unmultiplied(16, 185, 129, 75)
                                    } else {
                                        BORDER_SUBTLE
                                    },
                                ))
                                .corner_radius(CornerRadius::same(6));
                                if ui.add(audio_btn).clicked() {
                                    pending_action = Some(CameraAction::ToggleAudio(cam.id.clone()));
                                }

                                // Per-camera Manual Recording Toggle (auto-splits at segment_seconds)
                                let rec_btn = egui::Button::new(
                                    RichText::new(if is_manual_rec { "Stop REC" } else { "REC" })
                                        .size(12.0)
                                        .strong()
                                        .color(if is_manual_rec { TEXT_PRIMARY } else { ERR_ROSE }),
                                )
                                .fill(if is_manual_rec {
                                    ERR_ROSE
                                } else {
                                    Color32::from_rgba_unmultiplied(244, 63, 94, 24)
                                })
                                .stroke(Stroke::new(1.0_f32, ERR_ROSE))
                                .corner_radius(CornerRadius::same(6));
                                if ui.add(rec_btn).clicked() {
                                    pending_action = Some(CameraAction::ToggleManualRec(cam.id.clone()));
                                }
                            });
                        });
                    });

                ui.add_space(8.0);
                let avail = ui.available_size();
                if let Some(act) = self.draw_camera_tile(ui, &cam, idx, avail, true) {
                    pending_action = Some(act);
                }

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

        // Adaptive Masonry Layout (auto-adjusts smoothly to 1, 2, 3, 4, 5+ cameras)
        let cams = self.config.cameras.clone();
        let n = cams.len();
        let spacing = 10.0;
        let avail = ui.available_size();

        if n == 1 {
            if let Some(act) = self.draw_camera_tile(ui, &cams[0], 0, avail, false) {
                pending_action = Some(act);
            }
        } else if n == 3 {
            // 1 large spotlight on left (65%) + 2 stacked tiles on right (35%)
            let left_w = (avail.x - spacing) * 0.65;
            let right_w = avail.x - spacing - left_w;
            let right_h = (avail.y - spacing) * 0.5;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = Vec2::splat(spacing);
                if let Some(act) =
                    self.draw_camera_tile(ui, &cams[0], 0, Vec2::new(left_w, avail.y), false)
                {
                    pending_action = Some(act);
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::splat(spacing);
                    if let Some(act) =
                        self.draw_camera_tile(ui, &cams[1], 1, Vec2::new(right_w, right_h), false)
                    {
                        pending_action = Some(act);
                    }
                    if let Some(act) =
                        self.draw_camera_tile(ui, &cams[2], 2, Vec2::new(right_w, right_h), false)
                    {
                        pending_action = Some(act);
                    }
                });
            });
        } else {
            let cols = if n == 2 || n == 4 { 2 } else { 3 };
            let rows = (n + cols - 1) / cols;
            let tile_w = ((avail.x - spacing * (cols as f32 - 1.0)) / cols as f32).max(220.0);
            let ideal_h = ((avail.y - spacing * (rows as f32 - 1.0)) / rows as f32)
                .clamp(190.0, tile_w * 9.0 / 16.0);

            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Grid::new("adaptive_masonry")
                    .num_columns(cols)
                    .spacing([spacing, spacing])
                    .show(ui, |ui| {
                        for (idx, cam) in cams.iter().enumerate() {
                            if let Some(act) = self.draw_camera_tile(
                                ui,
                                cam,
                                idx,
                                Vec2::new(tile_w, ideal_h),
                                false,
                            ) {
                                pending_action = Some(act);
                            }
                            if (idx + 1) % cols == 0 {
                                ui.end_row();
                            }
                        }
                    });
            });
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
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        let painter = ui.painter_at(rect);

        let tel = self.telemetry.get(&cam.id).cloned();
        let status = tel.as_ref().map(|t| t.status).unwrap_or(CameraStatus::Offline);
        let auth_failed = tel.as_ref().map(|t| t.auth_failed).unwrap_or(false);
        let last_error = tel.as_ref().and_then(|t| t.last_error.clone());
        let is_recording = self.recording_ids.contains(&cam.id);

        painter.rect_filled(rect, 8.0, BG_CANVAS);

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
                painter.image(
                    tex.id(),
                    video_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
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
                        let b = egui::Button::new(
                            RichText::new("Enter Credentials")
                                .size(12.0)
                                .color(BG_CANVAS)
                                .strong(),
                        )
                        .fill(WARN_AMBER)
                        .stroke(Stroke::NONE);
                        if ui.add(b).clicked() {
                            action = Some(CameraAction::OpenSettings(cam.id.clone()));
                        }
                    } else if ui.button("Retry Connection").clicked() {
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
            action = Some(if is_enlarged {
                CameraAction::ExitEnlarge
            } else {
                CameraAction::Enlarge(cam.id.clone())
            });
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

        // Top HUD overlay
        let hud_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 32.0));
        painter.rect_filled(hud_rect, 0.0, Color32::from_rgba_unmultiplied(9, 9, 11, 175));

        let dot_col = if !cam.enabled {
            TEXT_MUTED
        } else if auth_failed {
            WARN_AMBER
        } else {
            match status {
                CameraStatus::Online => ACCENT_BRIGHT,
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
            painter.rect_filled(rec_rect, 4.0, Color32::from_rgba_unmultiplied(244, 63, 94, 210));
            painter.text(
                rec_rect.center(),
                egui::Align2::CENTER_CENTER,
                "REC",
                egui::FontId::monospace(10.0),
                Color32::WHITE,
            );
            right_cursor -= 44.0;
        }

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

        let border_col = if self.selected_cam_id.as_deref() == Some(&cam.id) {
            ACCENT
        } else if auth_failed {
            Color32::from_rgba_unmultiplied(245, 158, 11, 140)
        } else if status == CameraStatus::Offline && cam.enabled {
            Color32::from_rgba_unmultiplied(244, 63, 94, 110)
        } else {
            BORDER_SUBTLE
        };
        painter.rect_stroke(
            rect,
            8.0,
            Stroke::new(1.2_f32, border_col),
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
                            if ui
                                .small_button(if self.show_password { "Hide" } else { "Show" })
                                .clicked()
                            {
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
                    let save_btn = egui::Button::new(
                        RichText::new("Save & Connect")
                            .strong()
                            .size(13.0)
                            .color(BG_CANVAS),
                    )
                    .fill(ACCENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(6));
                    if ui.add_sized([160.0, 32.0], save_btn).clicked() {
                        should_save = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let del_btn = egui::Button::new(
                            RichText::new("Delete").size(12.5).color(ERR_ROSE),
                        )
                        .fill(Color32::from_rgba_unmultiplied(244, 63, 94, 22))
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6));
                        if ui.add_sized([74.0, 32.0], del_btn).clicked() {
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
                                if ui.button("Save Polygon").clicked()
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
                                if ui.button("Clear Points").clicked() {
                                    self.draft_zone_points.clear();
                                }
                            });
                        }
                        if !cam.zones.is_empty() && ui.small_button("Remove All Zones").clicked() {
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
                                    let up = ui.add_sized(btn_sz, egui::Button::new("Up"));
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

                                    let left = ui.add_sized(btn_sz, egui::Button::new("Left"));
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

                                    let stop = ui.add_sized(
                                        btn_sz,
                                        egui::Button::new(RichText::new("Stop").size(11.0).color(TEXT_SECONDARY)),
                                    );
                                    if stop.clicked() {
                                        self.ptz_active_cam = None;
                                        self.engine.send_ptz(cam.clone(), PtzCommand::Stop);
                                    }

                                    let right = ui.add_sized(btn_sz, egui::Button::new("Right"));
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
                                    let down = ui.add_sized(btn_sz, egui::Button::new("Down"));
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
                                let z_out = ui.add_sized([54.0, 28.0], egui::Button::new("-"));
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
                                let z_in = ui.add_sized([54.0, 28.0], egui::Button::new("+"));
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
                            let light_btn = egui::Button::new(
                                RichText::new(if is_on { "Light: ON" } else { "Light: OFF" })
                                    .size(12.0)
                                    .strong()
                                    .color(if is_on { BG_CANVAS } else { TEXT_PRIMARY }),
                            )
                            .fill(if is_on { WARN_AMBER } else { BG_CARD })
                            .stroke(Stroke::new(
                                1.0_f32,
                                if is_on { WARN_AMBER } else { BORDER_INPUT },
                            ))
                            .corner_radius(CornerRadius::same(6));
                            if ui.add_sized([ui.available_width(), 30.0], light_btn).clicked() {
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
                                if ui.small_button("+ Save Pos").clicked() {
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
                if !scan.scanning && ui.small_button("Rescan").clicked() {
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
                    let btn = egui::Button::new(
                        RichText::new("Add Camera")
                            .size(12.0)
                            .strong()
                            .color(BG_CANVAS),
                    )
                    .fill(ACCENT)
                    .stroke(Stroke::NONE);
                    if ui.add(btn).clicked() {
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
        card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;

                ui.label(RichText::new("Camera").size(12.0).color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("ev_cam")
                    .selected_text(&self.filter_camera)
                    .width(120.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.filter_camera, "all".into(), "all");
                        for c in &self.config.cameras {
                            ui.selectable_value(&mut self.filter_camera, c.id.clone(), &c.name);
                        }
                    });

                ui.label(RichText::new("Label").size(12.0).color(TEXT_SECONDARY));
                egui::ComboBox::from_id_salt("ev_label")
                    .selected_text(&self.filter_label)
                    .width(96.0)
                    .show_ui(ui, |ui| {
                        for l in ["all", "person", "vehicle", "animal", "motion"] {
                            ui.selectable_value(&mut self.filter_label, l.into(), l);
                        }
                    });

                for (h, lbl) in [(1, "1h"), (24, "24h"), (168, "7d"), (720, "30d"), (0, "All")] {
                    if ui.selectable_label(self.filter_hours == h, lbl).clicked() {
                        self.filter_hours = h;
                        self.refresh_db_views();
                    }
                }

                ui.add(
                    egui::Slider::new(&mut self.filter_min_conf, 0.0..=0.95)
                        .text("Conf")
                        .fixed_decimals(2),
                );

                if ui.button("Apply").clicked() {
                    self.refresh_db_views();
                }
            });
        });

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
            cols[0].label(
                RichText::new(format!("Events ({})", events_clone.len()))
                    .size(14.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            cols[0].add_space(6.0);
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
                                // Crisp 16:9 event thumbnail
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
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(ev.label.to_uppercase())
                                                .size(11.5)
                                                .strong()
                                                .color(ACCENT_BRIGHT),
                                        );
                                        ui.label(RichText::new(&ev.camera_id).strong().color(TEXT_PRIMARY));
                                    });
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  |  {:.0}% confidence",
                                            local_ts.format("%Y-%m-%d  %H:%M:%S"),
                                            ev.confidence * 100.0
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_SECONDARY),
                                    );
                                    if ui.small_button("Jump on Timeline").clicked() {
                                        self.playhead = ev.timestamp;
                                    }
                                });
                            });
                        });
                    }
                });

            cols[1].horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Recorded Clips ({})", self.segments.len()))
                        .size(14.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if !self.segments.is_empty() && ui.small_button("Delete Filtered").clicked() {
                        let ids: Vec<uuid::Uuid> = self.segments.iter().map(|s| s.id).collect();
                        self.request_protected_action(ProtectedAction::DeleteSegments {
                            ids,
                            allow_locked: false,
                        });
                    }
                    if !self.selected_segments.is_empty() {
                        let sel_count = self.selected_segments.len();
                        let del_sel = egui::Button::new(
                            RichText::new(format!("Delete ({sel_count})"))
                                .size(11.0)
                                .color(ERR_ROSE),
                        )
                        .fill(Color32::from_rgba_unmultiplied(244, 63, 94, 22))
                        .stroke(Stroke::NONE);
                        if ui.add(del_sel).clicked() {
                            let ids: Vec<uuid::Uuid> =
                                self.selected_segments.iter().copied().collect();
                            self.request_protected_action(ProtectedAction::DeleteSegments {
                                ids,
                                allow_locked: false,
                            });
                        }
                        if ui.small_button("Unlock").clicked() {
                            let ids: Vec<uuid::Uuid> =
                                self.selected_segments.iter().copied().collect();
                            self.request_protected_action(ProtectedAction::UnlockSegments(ids));
                        }
                        if ui.small_button("Lock").clicked() {
                            let ids: Vec<uuid::Uuid> =
                                self.selected_segments.iter().copied().collect();
                            let _ = self.engine.db.set_segments_locked(&ids, true);
                            self.selected_segments.clear();
                            self.refresh_db_views();
                            self.set_banner("Selected clips locked", WARN_AMBER);
                        }
                        if ui.small_button("Clear").clicked() {
                            self.selected_segments.clear();
                        }
                    } else if !self.segments.is_empty() && ui.small_button("Select All").clicked() {
                        self.selected_segments = self.segments.iter().map(|s| s.id).collect();
                    }
                });
            });
            cols[1].add_space(6.0);
            let segs_snapshot = self.segments.clone();
            let mut single_lock_toggle: Option<(uuid::Uuid, bool)> = None;
            let mut single_delete: Option<(uuid::Uuid, bool)> = None;
            egui::ScrollArea::vertical()
                .id_salt("seg_scroll")
                .show(&mut cols[1], |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    if segs_snapshot.is_empty() {
                        ui.label(RichText::new("No recorded clips yet").color(TEXT_MUTED));
                    }
                    for seg in &segs_snapshot {
                        let local_ts: DateTime<Local> = seg.start_time.into();
                        let mut is_sel = self.selected_segments.contains(&seg.id);
                        card_frame().show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut is_sel, "").changed() {
                                    if is_sel {
                                        self.selected_segments.insert(seg.id);
                                    } else {
                                        self.selected_segments.remove(&seg.id);
                                    }
                                }
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(&seg.camera_id).strong().color(TEXT_PRIMARY));
                                        ui.label(
                                            RichText::new(seg.tier.to_uppercase())
                                                .size(10.0)
                                                .color(if seg.tier == "cold" {
                                                    Color32::from_rgb(96, 165, 250)
                                                } else {
                                                    ACCENT_BRIGHT
                                                }),
                                        );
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
                                            seg.duration_ms / 1000,
                                            seg.size_bytes as f64 / 1_048_576.0
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_SECONDARY),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        if ui
                                            .small_button(RichText::new("Del").color(ERR_ROSE))
                                            .clicked()
                                        {
                                            single_delete = Some((seg.id, seg.locked));
                                        }
                                        let lock_lbl = if seg.locked { "Unlock" } else { "Lock" };
                                        if ui.small_button(lock_lbl).clicked() {
                                            single_lock_toggle = Some((seg.id, !seg.locked));
                                        }
                                        if ui.small_button("Play").clicked() {
                                            open_path_in_os(&seg.file_path);
                                        }
                                    },
                                );
                            });
                        });
                    }
                });
            if let Some((id, target_locked)) = single_lock_toggle {
                if target_locked {
                    let _ = self.engine.db.set_segment_locked(id, true);
                    self.refresh_db_views();
                    self.set_banner("Recording locked (protected from deletion)", WARN_AMBER);
                } else {
                    self.request_protected_action(ProtectedAction::UnlockSegments(vec![id]));
                }
            }
            if let Some((id, is_locked)) = single_delete {
                if is_locked {
                    self.set_banner("Unlock recording before deleting", WARN_AMBER);
                } else {
                    let _ = self.engine.db.delete_segments_with_files(&[id], false);
                    self.selected_segments.remove(&id);
                    self.refresh_db_views();
                    self.set_banner("Recording deleted", TEXT_SECONDARY);
                }
            }
        });
    }

    fn draw_settings_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            for (st, lbl) in [
                (SettingsTab::Storage, "Storage & System"),
                (SettingsTab::Security, "Security & PIN"),
                (SettingsTab::Integrations, "Integrations"),
            ] {
                let active = self.settings_tab == st;
                let btn = egui::Button::new(
                    RichText::new(lbl)
                        .size(13.0)
                        .color(if active { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                )
                .fill(if active { BG_CARD } else { Color32::TRANSPARENT })
                .stroke(if active {
                    Stroke::new(1.0_f32, BORDER_SUBTLE)
                } else {
                    Stroke::NONE
                });
                if ui.add(btn).clicked() {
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
                        if ui.small_button("Open").clicked() {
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
                        if ui
                            .add_enabled(!cold.trim().is_empty(), egui::Button::new("Open").small())
                            .clicked()
                        {
                            let _ = std::fs::create_dir_all(&cold);
                            open_path_in_os(&cold);
                        }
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
                        if ui.small_button("Open").clicked() {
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
                if ui.button("Run Cleanup Now").clicked() {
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
                    if self.config.server.web_ui_enabled && ui.button("Open Web UI").clicked() {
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
                    let save_btn = egui::Button::new(
                        RichText::new(if has_pin { "Update PIN" } else { "Set PIN" })
                            .strong()
                            .color(BG_CANVAS),
                    )
                    .fill(ACCENT)
                    .stroke(Stroke::NONE);
                    if ui.add(save_btn).clicked() {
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
                        if ui
                            .button(RichText::new("Remove PIN").color(ERR_ROSE))
                            .clicked()
                        {
                            self.config.security.set_pin("");
                            changed = true;
                            self.set_banner("PIN removed", TEXT_SECONDARY);
                        }
                        if ui.button("Lock App Now").clicked() {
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
                                    draw_brand_mark(ui);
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
                                let btn = egui::Button::new(
                                    RichText::new("Unlock").strong().color(BG_CANVAS),
                                )
                                .fill(ACCENT)
                                .stroke(Stroke::NONE);
                                if ui.add_sized([ui.available_width(), 32.0], btn).clicked()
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
                    let ok = egui::Button::new(RichText::new("Confirm").strong().color(BG_CANVAS))
                        .fill(ACCENT)
                        .stroke(Stroke::NONE);
                    if ui.add_sized([120.0, 30.0], ok).clicked() || enter {
                        if self.config.security.verify_pin(&self.pin_entry) {
                            verified = true;
                        } else {
                            self.pin_error = Some("Incorrect PIN".to_string());
                            self.pin_entry.clear();
                        }
                    }
                    if ui.add_sized([90.0, 30.0], egui::Button::new("Cancel")).clicked() {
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
            if ui.button("+ Webhook").clicked() {
                self.config.providers.push(ProviderConfig::Webhook {
                    id: format!("wh_{}", self.config.providers.len() + 1),
                    name: "Webhook".into(),
                    enabled: true,
                    url: "https://example.com/hook".into(),
                    secret: None,
                });
                self.persist_config();
            }
            if ui.button("+ SMTP Email").clicked() {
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
            if ui.button("+ ntfy Push").clicked() {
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
            if ui.button("+ Discord").clicked() {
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
                card_frame().show(ui, |ui| match prov {
                    ProviderConfig::Webhook { name, enabled, url, .. } => {
                        ui.horizontal(|ui| {
                            changed |= ui.checkbox(enabled, "").changed();
                            changed |= ui.text_edit_singleline(name).changed();
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("Remove").clicked() {
                                    remove_idx = Some(i);
                                }
                                if ui.small_button("Test").clicked() {
                                    test_provider = Some(ProviderConfig::Webhook {
                                        id: String::new(),
                                        name: name.clone(),
                                        enabled: true,
                                        url: url.clone(),
                                        secret: None,
                                    });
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
                                if ui.small_button("Remove").clicked() {
                                    remove_idx = Some(i);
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
                                if ui.small_button("Remove").clicked() {
                                    remove_idx = Some(i);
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
                                if ui.small_button("Remove").clicked() {
                                    remove_idx = Some(i);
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
                            if ui.small_button("Remove").clicked() {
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
}

/// Crisp, standard geometric `X` close icon button with hover highlight & instant collapse.
fn draw_close_icon_button(ui: &mut egui::Ui) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
    let bg = if resp.hovered() {
        Color32::from_rgb(44, 44, 54)
    } else {
        Color32::TRANSPARENT
    };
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

fn draw_brand_mark(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
    let p = ui.painter_at(rect);
    let c = rect.center();
    p.circle_filled(c, 10.0, Color32::from_rgba_unmultiplied(16, 185, 129, 32));
    p.circle_stroke(c, 9.5, Stroke::new(1.5_f32, ACCENT));
    p.circle_filled(c, 3.5, ACCENT_BRIGHT);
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

fn open_path_in_os(path: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", path])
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
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(32, 32, 40);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(70, 70, 84));
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.bg_fill = Color32::from_rgb(39, 39, 48);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(16, 185, 129, 65);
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

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Overlook")
            .with_inner_size([1360.0, 840.0])
            .with_min_inner_size([960.0, 600.0]),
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
