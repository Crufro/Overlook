use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::{BufMut, Bytes, BytesMut};
use chrono::Utc;
use futures::StreamExt;
use overlook_core::{CameraConfig, CameraStatus, CameraTelemetry};
use retina::client::{Credentials, Demuxed, PlayOptions, Session, SessionOptions, SetupOptions, Transport};
use retina::codec::{CodecItem, ParametersRef};
use tokio::sync::{broadcast, RwLock};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use url::Url;

use crate::ring_buffer::{EncodedPacket, MediaCodec};

pub struct CameraFeedHandle {
    pub camera_id: String,
    pub tx: broadcast::Sender<EncodedPacket>,
    pub telemetry: Arc<RwLock<CameraTelemetry>>,
    task: JoinHandle<()>,
}

impl CameraFeedHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<EncodedPacket> {
        self.tx.subscribe()
    }

    pub fn abort(&self) {
        self.task.abort();
    }
}

pub struct IngestManager {
    feeds: RwLock<HashMap<String, Arc<CameraFeedHandle>>>,
}

impl IngestManager {
    pub fn new() -> Self {
        Self {
            feeds: RwLock::new(HashMap::new()),
        }
    }

    pub async fn start_camera(&self, cfg: CameraConfig) -> Arc<CameraFeedHandle> {
        let mut guard = self.feeds.write().await;
        if let Some(existing) = guard.remove(&cfg.id) {
            existing.abort();
        }

        let (tx, _) = broadcast::channel(256);
        let telemetry = Arc::new(RwLock::new(CameraTelemetry {
            camera_id: cfg.id.clone(),
            status: if cfg.enabled {
                CameraStatus::Connecting
            } else {
                CameraStatus::Disabled
            },
            fps: 0.0,
            bitrate_kbps: 0,
            width: 0,
            height: 0,
            codec: "unknown".to_string(),
            dropped_frames: 0,
            last_frame_at: None,
            last_error: None,
            auth_failed: false,
        }));

        let tx_clone = tx.clone();
        let tel_clone = telemetry.clone();
        let cam_id = cfg.id.clone();

        let task = tokio::spawn(async move {
            if !cfg.enabled {
                return;
            }
            supervise_rtsp_loop(cfg, tx_clone, tel_clone).await;
        });

        let handle = Arc::new(CameraFeedHandle {
            camera_id: cam_id.clone(),
            tx,
            telemetry,
            task,
        });
        guard.insert(cam_id, handle.clone());
        handle
    }

    pub async fn stop_camera(&self, camera_id: &str) {
        let mut guard = self.feeds.write().await;
        if let Some(handle) = guard.remove(camera_id) {
            handle.abort();
        }
    }

    pub async fn get_feed(&self, camera_id: &str) -> Option<Arc<CameraFeedHandle>> {
        self.feeds.read().await.get(camera_id).cloned()
    }

    pub async fn all_telemetry(&self) -> Vec<CameraTelemetry> {
        let handles: Vec<Arc<CameraFeedHandle>> = self.feeds.read().await.values().cloned().collect();
        let mut out = Vec::with_capacity(handles.len());
        for h in handles {
            out.push(h.telemetry.read().await.clone());
        }
        out
    }
}

impl Default for IngestManager {
    fn default() -> Self {
        Self::new()
    }
}

async fn supervise_rtsp_loop(
    cfg: CameraConfig,
    tx: broadcast::Sender<EncodedPacket>,
    telemetry: Arc<RwLock<CameraTelemetry>>,
) {
    let mut backoff = Duration::from_secs(2);
    let mut consecutive_failures: u32 = 0;
    let has_password = cfg
        .password
        .as_deref()
        .map(|p| !p.is_empty())
        .unwrap_or(false);

    loop {
        {
            let mut t = telemetry.write().await;
            t.status = CameraStatus::Connecting;
            t.last_error = None;
            t.auth_failed = false;
        }
        let res = if cfg.main_rtsp_url.starts_with("test://") {
            run_test_feed_session(&cfg, &tx, &telemetry).await
        } else {
            run_rtsp_session(&cfg, &tx, &telemetry).await
        };
        match res {
            Ok(()) => {
                warn!(camera = %cfg.id, "RTSP stream ended cleanly; reconnecting");
                backoff = Duration::from_secs(2);
                consecutive_failures = 0;
            }
            Err(err) => {
                consecutive_failures += 1;
                let (msg, is_auth, fatal) = classify_rtsp_error(&err, has_password);
                error!(camera = %cfg.id, error = %err, classified = %msg, "RTSP session error");
                {
                    let mut t = telemetry.write().await;
                    t.status = CameraStatus::Offline;
                    t.fps = 0.0;
                    t.bitrate_kbps = 0;
                    t.last_error = Some(msg);
                    t.auth_failed = is_auth;
                }
                // Fail cleanly without hammering camera on auth errors or invalid URLs
                if fatal || is_auth || consecutive_failures >= 3 {
                    warn!(camera = %cfg.id, is_auth, consecutive_failures, "camera connection halted until retry/edit");
                    return;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(15));
            }
        }
    }
}

fn classify_rtsp_error(err: &anyhow::Error, has_password: bool) -> (String, bool, bool) {
    let raw = format!("{err:#}");
    let lower = raw.to_ascii_lowercase();

    if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("authentication")
        || lower.contains("credentials")
    {
        let msg = if !has_password {
            "Auth required — no password provided".to_string()
        } else {
            "Authentication failed (401) — check username & password".to_string()
        };
        return (msg, true, true);
    }
    if lower.contains("404") || lower.contains("not found") {
        return ("Stream path not found (404) — check RTSP path".to_string(), false, true);
    }
    if lower.contains("invalid rtsp url") || lower.contains("relative url") {
        return ("Invalid RTSP URL".to_string(), false, true);
    }
    if lower.contains("timed out") || lower.contains("timeout") || lower.contains("deadline") {
        return ("Connection timed out — camera unreachable".to_string(), false, false);
    }
    if lower.contains("refused") || lower.contains("10061") {
        return ("Connection refused — check IP and RTSP port".to_string(), false, false);
    }
    if lower.contains("403") || lower.contains("forbidden") {
        return ("Access forbidden (403)".to_string(), true, true);
    }

    let short = raw.lines().next().unwrap_or("Connection failed");
    let truncated = if short.len() > 80 {
        format!("{}...", &short[..77])
    } else {
        short.to_string()
    };
    (truncated, false, false)
}

/// Normalizes user-entered camera URLs into a valid `rtsp://` URL and extracts
/// any embedded `user:pass@` credentials cleanly.
pub fn normalize_rtsp_input(
    raw: &str,
    default_port: u16,
    default_path: &str,
) -> (String, Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None, None);
    }

    if trimmed.starts_with("test://") {
        return (trimmed.to_string(), None, None);
    }

    let with_scheme = if trimmed.starts_with("rtsp://") || trimmed.starts_with("rtsps://") {
        trimmed.to_string()
    } else if let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        format!("rtsp://{rest}")
    } else {
        format!("rtsp://{trimmed}")
    };

    let Ok(mut parsed) = Url::parse(&with_scheme) else {
        return (with_scheme, None, None);
    };

    let extracted_user = if !parsed.username().is_empty() {
        Some(parsed.username().to_string())
    } else {
        None
    };
    let extracted_pass = parsed.password().map(str::to_string);

    if extracted_user.is_some() || extracted_pass.is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
    }
    if parsed.port().is_none() {
        let _ = parsed.set_port(Some(default_port));
    }
    if (parsed.path().is_empty() || parsed.path() == "/") && !default_path.is_empty() {
        parsed.set_path(default_path);
    }

    (parsed.to_string(), extracted_user, extracted_pass)
}

async fn run_rtsp_session(
    cfg: &CameraConfig,
    tx: &broadcast::Sender<EncodedPacket>,
    telemetry: &Arc<RwLock<CameraTelemetry>>,
) -> Result<()> {
    let url = Url::parse(&cfg.main_rtsp_url)
        .with_context(|| format!("invalid RTSP URL: {}", cfg.main_rtsp_url))?;

    let mut session_opts = SessionOptions::default().user_agent("Overlook/0.1".to_string());
    if let (Some(u), Some(p)) = (cfg.username.clone(), cfg.password.clone()) {
        session_opts = session_opts.creds(Some(Credentials {
            username: u,
            password: p,
        }));
    }

    let mut session = tokio::time::timeout(
        Duration::from_secs(6),
        Session::describe(url, session_opts),
    )
    .await
    .context("RTSP DESCRIBE timed out")??;
    let video_stream_idx = session
        .streams()
        .iter()
        .position(|s| s.media() == "video")
        .context("RTSP stream has no video track")?;

    let encoding_name = session.streams()[video_stream_idx]
        .encoding_name()
        .to_ascii_lowercase();
    let codec = match encoding_name.as_str() {
        "h264" => MediaCodec::H264,
        "h265" | "hevc" => MediaCodec::H265,
        _ => MediaCodec::Unknown,
    };

    session
        .setup(
            video_stream_idx,
            SetupOptions::default().transport(Transport::Tcp(Default::default())),
        )
        .await?;

    let mut demuxed: Demuxed = session
        .play(PlayOptions::default())
        .await?
        .demuxed()?;

    info!(camera = %cfg.id, codec = codec.as_str(), "RTSP stream connected");
    {
        let mut t = telemetry.write().await;
        t.status = CameraStatus::Online;
        t.codec = codec.as_str().to_string();
    }

    let mut window_start = Instant::now();
    let mut frames_in_window: u32 = 0;
    let mut bytes_in_window: usize = 0;
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut cached_extradata: Option<Bytes> = None;

    while let Some(item) = demuxed.next().await {
        let item = item?;
        if let CodecItem::VideoFrame(frame) = item {
            if frame.has_new_parameters() {
                if let Some(ParametersRef::Video(vparams)) =
                    demuxed.streams()[frame.stream_id()].parameters()
                {
                    let (w, h) = vparams.pixel_dimensions();
                    width = w;
                    height = h;
                    cached_extradata = Some(Bytes::copy_from_slice(vparams.extra_data()));
                    let mut t = telemetry.write().await;
                    t.width = w;
                    t.height = h;
                }
            }

            let raw = frame.data();
            let annex_b = avcc_to_annex_b(raw);
            bytes_in_window += annex_b.len();
            frames_in_window += 1;

            let pkt = EncodedPacket {
                camera_id: cfg.id.clone(),
                codec,
                is_keyframe: frame.is_random_access_point(),
                pts_90khz: frame.timestamp().timestamp(),
                received_at: Utc::now(),
                data: annex_b,
                extradata: if frame.is_random_access_point() {
                    cached_extradata.clone()
                } else {
                    None
                },
                width,
                height,
            };

            let _ = tx.send(pkt);

            let elapsed = window_start.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let secs = elapsed.as_secs_f32();
                let mut t = telemetry.write().await;
                t.fps = frames_in_window as f32 / secs;
                t.bitrate_kbps = ((bytes_in_window as f32 * 8.0) / (secs * 1000.0)) as u32;
                t.last_frame_at = Some(Utc::now());
                window_start = Instant::now();
                frames_in_window = 0;
                bytes_in_window = 0;
            }
        }
    }

    Ok(())
}

/// Converts length-prefixed NAL units (4-byte big-endian length, as delivered by `retina`)
/// into Annex-B start-code (`00 00 00 01`) framing for direct muxing/streaming.
fn avcc_to_annex_b(mut src: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(src.len() + 16);
    while src.len() >= 4 {
        let len = u32::from_be_bytes([src[0], src[1], src[2], src[3]]) as usize;
        src = &src[4..];
        if len == 0 || len > src.len() {
            break;
        }
        out.put_slice(&[0, 0, 0, 1]);
        out.put_slice(&src[..len]);
        src = &src[len..];
    }
    out.freeze()
}

/// Synthetic live H.264 feed (`test://...`) backed by FFmpeg `lavfi` for local masonry/UI testing.
async fn run_test_feed_session(
    cfg: &CameraConfig,
    tx: &broadcast::Sender<EncodedPacket>,
    telemetry: &Arc<RwLock<CameraTelemetry>>,
) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    use tokio::process::Command;

    let pattern = cfg
        .main_rtsp_url
        .strip_prefix("test://")
        .unwrap_or("testsrc2");

    let mut cmd = Command::new(overlook_core::resolve_ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-re"]);

    let (feed_w, feed_h) = if let Some(img_path) = pattern.strip_prefix("image:") {
        cmd.args([
            "-loop",
            "1",
            "-framerate",
            "15",
            "-i",
            img_path,
            "-vf",
            "scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2",
        ]);
        (1280u32, 720u32)
    } else {
        let lavfi_src = match pattern {
            "bars" | "driveway" => "smptebars=size=640x360:rate=15",
            "rgb" | "backyard" => "testsrc=size=640x360:rate=15",
            _ => "testsrc2=size=640x360:rate=15",
        };
        cmd.args(["-f", "lavfi", "-i", lavfi_src]);
        (640u32, 360u32)
    };

    let mut child = cmd
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "15",
            "-f",
            "h264",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to spawn ffmpeg for test:// feed")?;

    let mut stdout = child.stdout.take().expect("piped stdout");
    {
        let mut t = telemetry.write().await;
        t.status = CameraStatus::Online;
        t.codec = "h264".to_string();
        t.width = feed_w;
        t.height = feed_h;
        t.last_error = None;
        t.auth_failed = false;
    }

    let mut buf = vec![0u8; 32 * 1024];
    let mut window_start = Instant::now();
    let mut chunks_in_window: u32 = 0;
    let mut bytes_in_window: usize = 0;
    let mut pts: i64 = 0;

    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        let is_keyframe = contains_h264_idr_or_sps(slice);
        bytes_in_window += n;
        chunks_in_window += 1;
        pts += 6000;

        let pkt = EncodedPacket {
            camera_id: cfg.id.clone(),
            codec: MediaCodec::H264,
            is_keyframe,
            pts_90khz: pts,
            received_at: Utc::now(),
            data: Bytes::copy_from_slice(slice),
            extradata: None,
            width: feed_w,
            height: feed_h,
        };
        let _ = tx.send(pkt);

        let elapsed = window_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let secs = elapsed.as_secs_f32();
            let mut t = telemetry.write().await;
            t.fps = (chunks_in_window as f32 / secs).min(15.0);
            t.bitrate_kbps = ((bytes_in_window as f32 * 8.0) / (secs * 1000.0)) as u32;
            t.last_frame_at = Some(Utc::now());
            window_start = Instant::now();
            chunks_in_window = 0;
            bytes_in_window = 0;
        }
    }

    let _ = child.kill().await;
    Ok(())
}

fn contains_h264_idr_or_sps(data: &[u8]) -> bool {
    for w in data.windows(5) {
        if w[0] == 0 && w[1] == 0 && w[2] == 0 && w[3] == 1 {
            let nal_type = w[4] & 0x1F;
            if nal_type == 5 || nal_type == 7 {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_bare_ip_http_and_embedded_credentials() {
        let (u1, user1, pass1) = normalize_rtsp_input("192.0.2.10", 554, "/Preview_01_main");
        assert_eq!(u1, "rtsp://192.0.2.10:554/Preview_01_main");
        assert!(user1.is_none() && pass1.is_none());

        let (u2, user2, pass2) =
            normalize_rtsp_input("http://admin:secret@192.0.2.10/stream1", 554, "/fallback");
        assert_eq!(u2, "rtsp://192.0.2.10:554/stream1");
        assert_eq!(user2.as_deref(), Some("admin"));
        assert_eq!(pass2.as_deref(), Some("secret"));
    }
}
