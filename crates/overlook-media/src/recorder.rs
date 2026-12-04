use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use overlook_core::{Database, RecordingSegment};
use overlook_ingest::{CameraFeedHandle, GopRingBuffer, MediaCodec};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use uuid::Uuid;

/// Direct-to-disk zero-transcode fragmented MP4 (`fMP4`) recorder.
/// Consumes Annex-B packets from `CameraFeedHandle` and muxes to standard fMP4 segments
/// with `-c:v copy` (near-zero CPU).
pub struct DirectRecorder;

impl DirectRecorder {
    pub fn spawn(
        feed: Arc<CameraFeedHandle>,
        db: Database,
        hot_dir: PathBuf,
        segment_seconds: u32,
        pre_trigger_seconds: u32,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut rx = feed.subscribe();
            let mut ring = GopRingBuffer::new(pre_trigger_seconds, 24 * 1024 * 1024);
            let cam_dir = hot_dir.join(&feed.camera_id);
            if let Err(err) = std::fs::create_dir_all(&cam_dir) {
                error!(camera = %feed.camera_id, error = %err, "failed to create recording dir");
                return;
            }

            let mut active: Option<ActiveSegment> = None;

            loop {
                match rx.recv().await {
                    Ok(pkt) => {
                        ring.push(pkt.clone());

                        let should_rotate = active
                            .as_ref()
                            .map(|a| {
                                pkt.is_keyframe
                                    && (Utc::now() - a.start_time).num_seconds()
                                        >= segment_seconds as i64
                            })
                            .unwrap_or(false);

                        if should_rotate {
                            if let Some(seg) = active.take() {
                                seg.finish(&db).await;
                            }
                        }

                        if active.is_none() && pkt.is_keyframe {
                            match ActiveSegment::start(
                                &feed.camera_id,
                                &cam_dir,
                                pkt.codec,
                                pkt.width,
                                pkt.height,
                                &db,
                            )
                            .await
                            {
                                Ok(seg) => active = Some(seg),
                                Err(err) => {
                                    warn!(camera = %feed.camera_id, error = %err, "failed to start fMP4 segment");
                                }
                            }
                        }

                        if let Some(seg) = active.as_mut() {
                            if let Err(err) = seg.write_packet(&pkt.data).await {
                                warn!(camera = %feed.camera_id, error = %err, "segment write failed; rotating");
                                if let Some(broken) = active.take() {
                                    broken.finish(&db).await;
                                }
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(camera = %feed.camera_id, skipped, "recorder lagged behind ingest");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }

            if let Some(seg) = active.take() {
                seg.finish(&db).await;
            }
        })
    }
}

struct ActiveSegment {
    id: Uuid,
    path: PathBuf,
    start_time: chrono::DateTime<Utc>,
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
}

impl ActiveSegment {
    async fn start(
        camera_id: &str,
        cam_dir: &Path,
        codec: MediaCodec,
        width: u32,
        height: u32,
        db: &Database,
    ) -> Result<Self> {
        let id = Uuid::new_v4();
        let start_time = Utc::now();
        let filename = format!("{}_{}.mp4", start_time.format("%Y%m%d_%H%M%S"), &id.to_string()[..8]);
        let path = cam_dir.join(filename);

        let input_fmt = match codec {
            MediaCodec::H265 => "hevc",
            _ => "h264",
        };

        let mut cmd = Command::new(overlook_core::resolve_ffmpeg_bin());
        cmd.kill_on_drop(true)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                input_fmt,
                "-i",
                "pipe:0",
                "-c:v",
                "copy",
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
            ])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = cmd.spawn()?;

        let stdin = child.stdin.take().expect("piped stdin");

        let record = RecordingSegment {
            id,
            camera_id: camera_id.to_string(),
            file_path: path.to_string_lossy().into_owned(),
            start_time,
            end_time: None,
            duration_ms: 0,
            size_bytes: 0,
            codec: codec.as_str().to_string(),
            width,
            height,
            tier: "hot".to_string(),
            locked: false,
        };
        db.insert_segment(&record)?;
        info!(camera = %camera_id, file = %path.display(), "started fMP4 direct-to-disk segment");

        Ok(Self {
            id,
            path,
            start_time,
            child,
            stdin,
        })
    }

    async fn write_packet(&mut self, annex_b: &[u8]) -> Result<()> {
        self.stdin.write_all(annex_b).await?;
        Ok(())
    }

    async fn finish(mut self, db: &Database) {
        drop(self.stdin);
        let _ = self.child.wait().await;
        let end_time = Utc::now();
        let duration_ms = (end_time - self.start_time).num_milliseconds().max(0);
        let size_bytes = std::fs::metadata(&self.path)
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        if let Err(err) = db.finish_segment(self.id, end_time, duration_ms, size_bytes) {
            warn!(error = %err, "failed to finalize segment metadata");
        }
    }
}
