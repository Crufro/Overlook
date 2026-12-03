use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    Continuous,
    MotionOnly,
    ContinuousPlusAlerts,
    Off,
}

impl Default for RecordingMode {
    fn default() -> Self {
        Self::ContinuousPlusAlerts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraStatus {
    Connecting,
    Online,
    Degraded,
    Offline,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Point2D {
    /// Normalized 0.0..=1.0 X coordinate
    pub x: f32,
    /// Normalized 0.0..=1.0 Y coordinate
    pub y: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectionZone {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// If true, masks out motion/AI inside polygon
    pub is_privacy_mask: bool,
    pub points: Vec<Point2D>,
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoundingBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub label: String,
    pub confidence: f32,
    pub track_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraTelemetry {
    pub camera_id: String,
    pub status: CameraStatus,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub dropped_frames: u64,
    pub last_frame_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub auth_failed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordingSegment {
    pub id: Uuid,
    pub camera_id: String,
    pub file_path: String,
    pub start_time: DateTime<Utc>,
    pub end_time: Option<DateTime<Utc>>,
    pub duration_ms: i64,
    pub size_bytes: i64,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub tier: String,
    #[serde(default)]
    pub locked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectionEvent {
    pub id: Uuid,
    pub camera_id: String,
    pub timestamp: DateTime<Utc>,
    pub duration_ms: i64,
    pub label: String,
    pub confidence: f32,
    pub zone_id: Option<String>,
    pub thumbnail_path: Option<String>,
    pub clip_segment_id: Option<Uuid>,
    pub boxes: Vec<BoundingBox>,
}
