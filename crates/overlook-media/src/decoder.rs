use std::process::Stdio;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use overlook_ingest::{CameraFeedHandle, MediaCodec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub luma: Vec<u8>,
    pub timestamp: DateTime<Utc>,
    pub frame_seq: u64,
}

/// Hardware-accelerated (D3D11VA / NVDEC / QSV / VAAPI) preview & AI frame decoder.
/// Scales frames to `target_w x target_h` at `max_fps` to keep GPU/CPU/RAM usage minimal.
pub struct HwPreviewDecoder;

impl HwPreviewDecoder {
    pub fn spawn(
        feed: Arc<CameraFeedHandle>,
        latest_frame: Arc<RwLock<Option<DecodedFrame>>>,
        hw_decode: String,
        target_w: u32,
        target_h: u32,
        max_fps: u32,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut rx = feed.subscribe();
            let mut seq: u64 = 0;

            loop {
                // Wait for first keyframe before spawning decoder so codec parameters are known
                let first_pkt = loop {
                    match rx.recv().await {
                        Ok(pkt) if pkt.is_keyframe => break pkt,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    }
                };

                let input_fmt = match first_pkt.codec {
                    MediaCodec::H265 => "hevc",
                    _ => "h264",
                };

                let mut cmd = Command::new(overlook_core::resolve_ffmpeg_bin());
                cmd.kill_on_drop(true)
                    .args(["-hide_banner", "-loglevel", "error"]);
                #[cfg(windows)]
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                if hw_decode != "none" && !hw_decode.is_empty() {
                    cmd.args(["-hwaccel", &hw_decode]);
                }
                cmd.args([
                    "-f",
                    input_fmt,
                    "-i",
                    "pipe:0",
                    "-vf",
                    &format!(
                        "fps={max_fps},scale={target_w}:{target_h}:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:color=0x09090b"
                    ),
                    "-pix_fmt",
                    "rgba",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());

                let Ok(mut child) = cmd.spawn() else {
                    warn!(camera = %feed.camera_id, "failed to spawn preview decoder");
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    continue;
                };

                let mut stdin = child.stdin.take().expect("piped stdin");
                let mut stdout = child.stdout.take().expect("piped stdout");

                let frame_bytes = (target_w * target_h * 4) as usize;
                let latest_clone = latest_frame.clone();
                let reader_task = tokio::spawn(async move {
                    let mut buf = vec![0u8; frame_bytes];
                    while stdout.read_exact(&mut buf).await.is_ok() {
                        seq = seq.wrapping_add(1);
                        let luma = rgba_to_luma(&buf);
                        let frame = DecodedFrame {
                            width: target_w,
                            height: target_h,
                            rgba: buf.clone(),
                            luma,
                            timestamp: Utc::now(),
                            frame_seq: seq,
                        };
                        *latest_clone.write().await = Some(frame);
                    }
                });

                if stdin.write_all(&first_pkt.data).await.is_ok() {
                    loop {
                        match rx.recv().await {
                            Ok(pkt) => {
                                if stdin.write_all(&pkt.data).await.is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                drop(stdin);
                                let _ = child.kill().await;
                                reader_task.abort();
                                return;
                            }
                        }
                    }
                }

                drop(stdin);
                let _ = child.kill().await;
                reader_task.abort();
                debug!(camera = %feed.camera_id, "preview decoder restarted");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        })
    }
}

/// Fast Rec.601 integer luma conversion (no floating point in inner loop).
pub fn rgba_to_luma(rgba: &[u8]) -> Vec<u8> {
    let mut luma = Vec::with_capacity(rgba.len() / 4);
    for px in rgba.chunks_exact(4) {
        let y = ((77 * px[0] as u32 + 150 * px[1] as u32 + 29 * px[2] as u32) >> 8) as u8;
        luma.push(y);
    }
    luma
}
