use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{Datelike, DateTime, Local, Timelike};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::model::{DetectionZone, RecordingMode};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// Salted SHA-256 hash of user's PIN/password (never stored in plaintext)
    #[serde(default)]
    pub pin_hash: Option<String>,
    /// Require PIN/password before showing live cameras on app startup
    #[serde(default)]
    pub require_pin_on_boot: bool,
    /// Require PIN/password to unlock or delete locked recordings
    #[serde(default = "default_true")]
    pub require_pin_for_locked_clips: bool,
    /// Require PIN/password for bulk/batch recording deletion
    #[serde(default = "default_true")]
    pub require_pin_for_bulk_delete: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            pin_hash: None,
            require_pin_on_boot: false,
            require_pin_for_locked_clips: true,
            require_pin_for_bulk_delete: true,
        }
    }
}

impl SecurityConfig {
    pub fn has_pin(&self) -> bool {
        self.pin_hash.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
    }

    pub fn set_pin(&mut self, pin: &str) {
        if pin.is_empty() {
            self.pin_hash = None;
            self.require_pin_on_boot = false;
        } else {
            self.pin_hash = Some(hash_pin(pin));
        }
    }

    pub fn verify_pin(&self, candidate: &str) -> bool {
        match &self.pin_hash {
            Some(expected) => expected == &hash_pin(candidate),
            None => true,
        }
    }
}

pub fn hash_pin(pin: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"overlook-nvr-pin-v1:");
    hasher.update(pin.as_bytes());
    hex::encode(hasher.finalize())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    Auto,
    Spotlight,
    Equal,
}

impl Default for LayoutMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutConfig {
    #[serde(default)]
    pub mode: LayoutMode,
    /// Primary spotlight width ratio (0.25..=0.82)
    #[serde(default = "default_spotlight_ratio")]
    pub spotlight_ratio: f32,
    /// Relative column width weights for resizable flush grid columns
    #[serde(default)]
    pub col_weights: Vec<f32>,
    /// Relative row height weights for resizable flush rows / spotlight side stack
    #[serde(default)]
    pub row_weights: Vec<f32>,
    /// Show resolution, codec, FPS, and bitrate in tile HUD
    #[serde(default = "default_true")]
    pub show_hud_stats: bool,
    /// Only show camera name HUD on hover for clean full-bleed monitoring
    #[serde(default)]
    pub auto_hide_headers: bool,
}

fn default_spotlight_ratio() -> f32 {
    0.65
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            mode: LayoutMode::Auto,
            spotlight_ratio: default_spotlight_ratio(),
            col_weights: Vec::new(),
            row_weights: Vec::new(),
            show_hud_stats: true,
            auto_hide_headers: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlookConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub ai: AiConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub layout: LayoutConfig,
    #[serde(default)]
    pub active_profile: String,
    #[serde(default = "default_profiles")]
    pub profiles: Vec<ProfileConfig>,
    #[serde(default)]
    pub schedule: Vec<ScheduleRule>,
    #[serde(default)]
    pub cameras: Vec<CameraConfig>,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
}

impl Default for OverlookConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            storage: StorageConfig::default(),
            ai: AiConfig::default(),
            security: SecurityConfig::default(),
            layout: LayoutConfig::default(),
            active_profile: "Home".to_string(),
            profiles: default_profiles(),
            schedule: Vec::new(),
            cameras: Vec::new(),
            providers: Vec::new(),
        }
    }
}

fn default_profiles() -> Vec<ProfileConfig> {
    vec![
        ProfileConfig {
            name: "Home".to_string(),
            alerts_enabled: true,
            recording_override: None,
            cooldown_secs: 30,
        },
        ProfileConfig {
            name: "Away".to_string(),
            alerts_enabled: true,
            recording_override: Some(RecordingMode::ContinuousPlusAlerts),
            cooldown_secs: 10,
        },
        ProfileConfig {
            name: "Night".to_string(),
            alerts_enabled: true,
            recording_override: Some(RecordingMode::ContinuousPlusAlerts),
            cooldown_secs: 15,
        },
        ProfileConfig {
            name: "Privacy".to_string(),
            alerts_enabled: false,
            recording_override: Some(RecordingMode::Off),
            cooldown_secs: 60,
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConfig {
    pub name: String,
    pub alerts_enabled: bool,
    pub recording_override: Option<RecordingMode>,
    pub cooldown_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRule {
    /// 0 = Monday .. 6 = Sunday
    pub days: Vec<u8>,
    pub start_hour: u8,
    pub end_hour: u8,
    pub profile: String,
}

impl OverlookConfig {
    /// Evaluates active profile for the given local timestamp (falls back to `active_profile`).
    pub fn effective_profile_at(&self, dt: DateTime<Local>) -> String {
        let day = dt.weekday().num_days_from_monday() as u8;
        let hour = dt.hour() as u8;
        for rule in &self.schedule {
            if !rule.days.contains(&day) {
                continue;
            }
            let in_window = if rule.start_hour <= rule.end_hour {
                hour >= rule.start_hour && hour < rule.end_hour
            } else {
                hour >= rule.start_hour || hour < rule.end_hour
            };
            if in_window {
                return rule.profile.clone();
            }
        }
        self.active_profile.clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub bind_addr: String,
    pub port: u16,
    /// Optional embedded web UI toggle (native Rust desktop app works even when false)
    pub web_ui_enabled: bool,
    pub auth_required: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1".to_string(),
            port: 8420,
            web_ui_enabled: false,
            auth_required: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub data_dir: PathBuf,
    /// Primary (Hot/New) recording directory — sequential fMP4 writes
    pub hot_dir: PathBuf,
    /// Optional Cold/Stored archive directory (e.g., large HDD / NAS)
    pub cold_dir: Option<PathBuf>,
    /// Directory for alert snapshots & thumbnails
    #[serde(default = "default_alerts_dir")]
    pub alerts_dir: PathBuf,
    pub max_hot_gb: u64,
    pub max_cold_gb: u64,
    /// Auto-delete clips older than N days (0 = unlimited, quota-only)
    #[serde(default)]
    pub max_age_days: u32,
    /// Move hot segments to cold_dir after N hours (0 = only on hot quota pressure)
    #[serde(default)]
    pub move_to_cold_after_hours: u32,
    /// Duration of each direct-to-disk fMP4 segment in seconds (larger = fewer file ops)
    pub segment_seconds: u32,
    /// RAM GOP ring buffer before motion trigger (zero disk writes until triggered)
    pub pre_trigger_seconds: u32,
    /// Sequential write buffer size in KB (reduces SSD/HDD IOPS & fragmentation)
    #[serde(default = "default_write_buffer_kb")]
    pub write_buffer_kb: u32,
}

fn default_alerts_dir() -> PathBuf {
    PathBuf::from("data/alerts")
}

fn default_write_buffer_kb() -> u32 {
    512
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
            hot_dir: PathBuf::from("data/recordings"),
            cold_dir: None,
            alerts_dir: default_alerts_dir(),
            max_hot_gb: 100,
            max_cold_gb: 1000,
            max_age_days: 30,
            move_to_cold_after_hours: 24,
            segment_seconds: 300, // 5-minute segments minimize file creation & disk churn
            pre_trigger_seconds: 10,
            write_buffer_kb: 512,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiConfig {
    pub enabled: bool,
    /// "directml" | "cuda" | "openvino" | "coreml" | "cpu"
    pub accelerator: String,
    /// Hardware video decode backend: "d3d11va" | "nvdec" | "qsv" | "vaapi" | "none"
    #[serde(default = "default_hw_decode")]
    pub hw_decode: String,
    pub model_path: Option<PathBuf>,
    pub min_confidence: f32,
    pub max_fps: f32,
}

/// Resolves the `ffmpeg` binary path, checking Apple Silicon Homebrew (`/opt/homebrew/bin/ffmpeg`)
/// and Intel Homebrew (`/usr/local/bin/ffmpeg`) so macOS `.app` launches from Finder work out of the box.
pub fn resolve_ffmpeg_bin() -> String {
    #[cfg(target_os = "macos")]
    {
        for candidate in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"] {
            if std::path::Path::new(candidate).exists() {
                return candidate.to_string();
            }
        }
    }
    "ffmpeg".to_string()
}

fn default_hw_decode() -> String {
    #[cfg(target_os = "macos")]
    {
        "videotoolbox".to_string()
    }
    #[cfg(target_os = "windows")]
    {
        "d3d11va".to_string()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "vaapi".to_string()
    }
}

fn default_ai_accelerator() -> String {
    #[cfg(target_os = "macos")]
    {
        "coreml".to_string()
    }
    #[cfg(target_os = "windows")]
    {
        "directml".to_string()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "cpu".to_string()
    }
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            accelerator: default_ai_accelerator(),
            hw_decode: default_hw_decode(),
            model_path: None,
            min_confidence: 0.45,
            max_fps: 5.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MotionSettings {
    /// User-friendly sensitivity 1..=100 (default 35 — balanced, ignores flicker)
    pub sensitivity: u8,
    /// Consecutive motion frames required before triggering (kills 1-frame noise)
    pub min_trigger_frames: u32,
    /// Minimum seconds between motion events on this camera
    pub cooldown_secs: u64,
    /// DVR pre-event padding in seconds (kept in RAM ring buffer)
    pub pre_event_padding_secs: u32,
    /// DVR post-event padding in seconds (continues recording after motion ends)
    pub post_event_padding_secs: u32,
}

impl Default for MotionSettings {
    fn default() -> Self {
        Self {
            sensitivity: 35,
            min_trigger_frames: 3,
            cooldown_secs: 30,
            pre_event_padding_secs: 5,
            post_event_padding_secs: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtzPreset {
    pub token: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CameraCapabilities {
    #[serde(default)]
    pub ptz: bool,
    #[serde(default)]
    pub zoom: bool,
    #[serde(default)]
    pub light: bool,
    #[serde(default)]
    pub onvif_profile_token: Option<String>,
    #[serde(default)]
    pub presets: Vec<PtzPreset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraConfig {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    #[serde(default)]
    pub vendor: Option<String>,
    pub main_rtsp_url: String,
    pub sub_rtsp_url: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub onvif_url: Option<String>,
    #[serde(default)]
    pub recording_mode: RecordingMode,
    #[serde(default = "default_true")]
    pub direct_to_disk: bool,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub motion: MotionSettings,
    #[serde(default)]
    pub capabilities: CameraCapabilities,
    #[serde(default)]
    pub zones: Vec<DetectionZone>,
    #[serde(default)]
    pub groups: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderConfig {
    Smtp {
        id: String,
        name: String,
        enabled: bool,
        host: String,
        port: u16,
        username: String,
        password: String,
        from: String,
        to: Vec<String>,
        use_starttls: bool,
    },
    Webhook {
        id: String,
        name: String,
        enabled: bool,
        url: String,
        secret: Option<String>,
    },
    Pushover {
        id: String,
        name: String,
        enabled: bool,
        app_token: String,
        user_key: String,
        priority: i8,
    },
    Ntfy {
        id: String,
        name: String,
        enabled: bool,
        server_url: String,
        topic: String,
        token: Option<String>,
    },
    Gotify {
        id: String,
        name: String,
        enabled: bool,
        server_url: String,
        app_token: String,
        priority: u8,
    },
    Discord {
        id: String,
        name: String,
        enabled: bool,
        webhook_url: String,
    },
    Slack {
        id: String,
        name: String,
        enabled: bool,
        webhook_url: String,
    },
    Telegram {
        id: String,
        name: String,
        enabled: bool,
        bot_token: String,
        chat_id: String,
    },
    Mqtt {
        id: String,
        name: String,
        enabled: bool,
        broker_url: String,
        username: Option<String>,
        password: Option<String>,
        topic_prefix: String,
        home_assistant_discovery: bool,
    },
}

impl OverlookConfig {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("failed to parse TOML at {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, serialized)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}
