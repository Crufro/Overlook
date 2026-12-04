use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use overlook_ai::{MotionConfig, MotionDetector};
use overlook_alerts::AlertDispatcher;
use overlook_core::{
    CameraConfig, CameraTelemetry, Database, DetectionEvent, OverlookConfig, RecordingMode,
};
use overlook_ingest::{scan_lan_for_cameras, DiscoveredCamera, IngestManager, OnvifPtzClient, PtzCommand};
use overlook_media::{
    DecodedFrame, DirectRecorder, HwPreviewDecoder, MaintenanceStats, StoragePruner,
};
use tokio::runtime::Runtime;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{error, info};
use uuid::Uuid;

pub struct CameraRuntime {
    pub latest_frame: Arc<RwLock<Option<DecodedFrame>>>,
    pub auto_recording: bool,
    tasks: Vec<JoinHandle<()>>,
}

impl CameraRuntime {
    pub fn stop(&self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct ScanState {
    pub scanning: bool,
    pub results: Vec<DiscoveredCamera>,
}

pub struct OverlookEngine {
    pub rt: Runtime,
    pub config_path: PathBuf,
    pub config: Arc<RwLock<OverlookConfig>>,
    pub db: Database,
    pub ingest: Arc<IngestManager>,
    pub alerts: Arc<AlertDispatcher>,
    pub ptz: Arc<OnvifPtzClient>,
    pub runtimes: Arc<RwLock<HashMap<String, CameraRuntime>>>,
    pub manual_recorders: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    pub armed: Arc<AtomicBool>,
    pub scan_state: Arc<Mutex<ScanState>>,
    pub ffmpeg_available: bool,
    web_server_task: Mutex<Option<JoinHandle<()>>>,
}

impl OverlookEngine {
    pub fn start(config_path: PathBuf) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let cfg = OverlookConfig::load(&config_path)?;
        let db = Database::open(&cfg.storage.data_dir.join("overlook.db"))?;
        if let Ok(fixed) = db.reconcile_orphaned_segments() {
            if fixed > 0 {
                info!(fixed, "reconciled orphaned recording segments from previous run");
            }
        }
        let ingest = Arc::new(IngestManager::new());
        let alerts = Arc::new(AlertDispatcher::new(30));
        let ptz = Arc::new(OnvifPtzClient::new());
        let runtimes: Arc<RwLock<HashMap<String, CameraRuntime>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let manual_recorders = Arc::new(Mutex::new(HashMap::new()));
        let armed = Arc::new(AtomicBool::new(true));
        let scan_state = Arc::new(Mutex::new(ScanState::default()));
        let ffmpeg_available = std::process::Command::new(overlook_core::resolve_ffmpeg_bin())
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        let config = Arc::new(RwLock::new(cfg.clone()));

        rt.spawn({
            let db = db.clone();
            let storage = cfg.storage.clone();
            async move {
                StoragePruner::new(db, storage).spawn();
            }
        });

        let engine = Self {
            rt,
            config_path,
            config,
            db,
            ingest,
            alerts,
            ptz,
            runtimes,
            manual_recorders,
            armed,
            scan_state,
            ffmpeg_available,
            web_server_task: Mutex::new(None),
        };

        if cfg.server.web_ui_enabled {
            engine.sync_web_server(true);
        }

        for cam in &cfg.cameras {
            if cam.enabled {
                engine.start_camera(cam.clone());
            }
        }

        Ok(engine)
    }

    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Relaxed)
    }

    pub fn toggle_armed(&self) -> bool {
        let prev = self.armed.fetch_xor(true, Ordering::Relaxed);
        !prev
    }

    pub fn sync_web_server(&self, enabled: bool) {
        let mut guard = self.web_server_task.lock().expect("web task lock");
        if let Some(handle) = guard.take() {
            handle.abort();
        }
        if enabled {
            let cfg_path = self.config_path.clone();
            let handle = self.rt.spawn(async move {
                if let Err(err) =
                    overlook_server::serve(cfg_path, Some(PathBuf::from("apps/ui/dist"))).await
                {
                    error!(error = %err, "optional web server stopped");
                }
            });
            *guard = Some(handle);
        }
    }

    pub fn start_network_scan(&self) {
        {
            let mut st = self.scan_state.lock().expect("scan lock");
            if st.scanning {
                return;
            }
            st.scanning = true;
            st.results.clear();
        }
        let state_arc = self.scan_state.clone();
        self.rt.spawn(async move {
            let results = scan_lan_for_cameras(Duration::from_millis(1400))
                .await
                .unwrap_or_default();
            let mut st = state_arc.lock().expect("scan lock");
            st.results = results;
            st.scanning = false;
        });
    }

    pub fn scan_snapshot(&self) -> ScanState {
        self.scan_state.lock().expect("scan lock").clone()
    }

    /// Toggles on-demand manual direct-to-disk recording for a specific camera.
    /// Automatically splits files at `storage.segment_seconds`.
    pub fn toggle_manual_recording(&self, cam_id: &str) -> bool {
        let mut guard = self.manual_recorders.lock().expect("manual rec lock");
        if let Some(handle) = guard.remove(cam_id) {
            handle.abort();
            info!(camera = %cam_id, "manual recording stopped");
            return false;
        }
        drop(guard);

        let ingest = self.ingest.clone();
        let db = self.db.clone();
        let cfg = self.rt.block_on(async { self.config.read().await.clone() });
        let id_owned = cam_id.to_string();
        let feed_opt = self.rt.block_on(async move { ingest.get_feed(&id_owned).await });

        if let Some(feed) = feed_opt {
            let handle = self.rt.spawn(async move {
                let rec = DirectRecorder::spawn(
                    feed,
                    db,
                    cfg.storage.hot_dir,
                    cfg.storage.segment_seconds,
                    cfg.storage.pre_trigger_seconds,
                );
                let _ = rec.await;
            });
            self.manual_recorders
                .lock()
                .expect("manual rec lock")
                .insert(cam_id.to_string(), handle);
            info!(camera = %cam_id, "manual recording started");
            true
        } else {
            false
        }
    }

    pub fn recording_cameras(&self) -> HashSet<String> {
        let mut set: HashSet<String> = self
            .manual_recorders
            .lock()
            .expect("manual rec lock")
            .keys()
            .cloned()
            .collect();
        let rts = self.runtimes.clone();
        let auto_ids: Vec<String> = self.rt.block_on(async move {
            rts.read()
                .await
                .iter()
                .filter(|(_, rt)| rt.auto_recording)
                .map(|(k, _)| k.clone())
                .collect()
        });
        set.extend(auto_ids);
        set
    }

    pub fn is_manual_recording(&self, cam_id: &str) -> bool {
        self.manual_recorders
            .lock()
            .expect("manual rec lock")
            .contains_key(cam_id)
    }

    /// Saves an instant JPEG snapshot of the camera's latest decoded frame.
    pub fn take_snapshot(&self, cam_id: &str) -> anyhow::Result<PathBuf> {
        let frame = self
            .latest_frame_for(cam_id)
            .ok_or_else(|| anyhow::anyhow!("No live frame available for {cam_id}"))?;
        let alerts_dir = self
            .rt
            .block_on(async { self.config.read().await.storage.alerts_dir.clone() });
        std::fs::create_dir_all(&alerts_dir)?;
        let path = alerts_dir.join(format!(
            "snap_{}_{}.jpg",
            cam_id,
            Utc::now().format("%Y%m%d_%H%M%S")
        ));
        save_rgba_jpeg(&frame.rgba, frame.width, frame.height, &path)?;
        Ok(path)
    }

    pub fn start_camera(&self, cam: CameraConfig) {
        let ingest = self.ingest.clone();
        let db = self.db.clone();
        let config = self.config.clone();
        let alerts = self.alerts.clone();
        let runtimes = self.runtimes.clone();
        let armed = self.armed.clone();

        self.rt.spawn(async move {
            {
                let mut guard = runtimes.write().await;
                if let Some(old) = guard.remove(&cam.id) {
                    old.stop();
                }
            }

            if !cam.enabled {
                ingest.stop_camera(&cam.id).await;
                return;
            }

            let cfg_snap = config.read().await.clone();
            let feed = ingest.start_camera(cam.clone()).await;
            let latest_frame = Arc::new(RwLock::new(None));
            let mut tasks = Vec::new();
            let mut auto_recording = false;

            // 1. Direct-to-disk fMP4 recorder (Continuous / Continuous+Alerts)
            if cam.direct_to_disk
                && matches!(
                    cam.recording_mode,
                    RecordingMode::Continuous | RecordingMode::ContinuousPlusAlerts
                )
            {
                auto_recording = true;
                tasks.push(DirectRecorder::spawn(
                    feed.clone(),
                    db.clone(),
                    cfg_snap.storage.hot_dir.clone(),
                    cfg_snap.storage.segment_seconds,
                    cam.motion.pre_event_padding_secs.max(cfg_snap.storage.pre_trigger_seconds),
                ));
            }

            // 2. Hardware-accelerated (D3D11VA) preview + motion frame decoder
            tasks.push(HwPreviewDecoder::spawn(
                feed.clone(),
                latest_frame.clone(),
                cfg_snap.ai.hw_decode.clone(),
                640,
                360,
                12,
            ));

            // 3. Real-time motion & event worker with per-camera sensitivity, debounce & JPEG thumbnails
            let lf_clone = latest_frame.clone();
            let cam_id = cam.id.clone();
            let zones = cam.zones.clone();
            let motion_cfg = MotionConfig::from_settings(&cam.motion);
            let cooldown_secs = cam.motion.cooldown_secs.max(5);
            let post_pad_ms = (cam.motion.post_event_padding_secs as i64) * 1000;
            let alerts_dir = cfg_snap.storage.alerts_dir.clone();
            let providers = cfg_snap.providers.clone();
            let ai_enabled = cfg_snap.ai.enabled;
            tasks.push(tokio::spawn(async move {
                let mut detector = MotionDetector::new(motion_cfg);
                let mut last_seq: u64 = 0;
                let mut last_event_at = tokio::time::Instant::now() - Duration::from_secs(300);
                let mut ticker = tokio::time::interval(Duration::from_millis(250));
                loop {
                    ticker.tick().await;
                    if !ai_enabled || !armed.load(Ordering::Relaxed) {
                        continue;
                    }
                    let frame_opt = lf_clone.read().await.clone();
                    let Some(frame) = frame_opt else {
                        continue;
                    };
                    if frame.frame_seq == last_seq {
                        continue;
                    }
                    last_seq = frame.frame_seq;

                    let res = detector.analyze(
                        &frame.luma,
                        frame.width as usize,
                        frame.height as usize,
                        &zones,
                    );
                    if res.triggered && last_event_at.elapsed() >= Duration::from_secs(cooldown_secs)
                    {
                        last_event_at = tokio::time::Instant::now();
                        let ev_id = Uuid::new_v4();
                        let thumb_path = {
                            let _ = std::fs::create_dir_all(&alerts_dir);
                            let p = alerts_dir.join(format!("ev_{}.jpg", &ev_id.to_string()[..12]));
                            if save_rgba_jpeg(&frame.rgba, frame.width, frame.height, &p).is_ok() {
                                Some(p.to_string_lossy().into_owned())
                            } else {
                                None
                            }
                        };

                        let ev = DetectionEvent {
                            id: ev_id,
                            camera_id: cam_id.clone(),
                            timestamp: Utc::now(),
                            duration_ms: post_pad_ms.max(3000),
                            label: "motion".to_string(),
                            confidence: (res.changed_ratio * 8.0).clamp(0.50, 0.99),
                            zone_id: None,
                            thumbnail_path: thumb_path,
                            clip_segment_id: None,
                            boxes: Vec::new(),
                        };
                        let _ = db.insert_event(&ev);
                        let _ = alerts.dispatch_event(&providers, &ev).await;
                        info!(camera = %cam_id, ratio = res.changed_ratio, "motion event logged");
                    }
                }
            }));

            runtimes.write().await.insert(
                cam.id.clone(),
                CameraRuntime {
                    latest_frame,
                    auto_recording,
                    tasks,
                },
            );
        });
    }

    pub fn stop_camera(&self, cam_id: String) {
        if let Some(h) = self
            .manual_recorders
            .lock()
            .expect("manual rec lock")
            .remove(&cam_id)
        {
            h.abort();
        }
        let ingest = self.ingest.clone();
        let runtimes = self.runtimes.clone();
        self.rt.spawn(async move {
            if let Some(rt) = runtimes.write().await.remove(&cam_id) {
                rt.stop();
            }
            ingest.stop_camera(&cam_id).await;
        });
    }

    pub fn telemetry_snapshot(&self) -> HashMap<String, CameraTelemetry> {
        let ingest = self.ingest.clone();
        self.rt.block_on(async move {
            ingest
                .all_telemetry()
                .await
                .into_iter()
                .map(|t| (t.camera_id.clone(), t))
                .collect()
        })
    }

    pub fn latest_frame_for(&self, cam_id: &str) -> Option<DecodedFrame> {
        let runtimes = self.runtimes.clone();
        let id = cam_id.to_string();
        self.rt.block_on(async move {
            let guard = runtimes.read().await;
            let rt = guard.get(&id)?;
            rt.latest_frame.read().await.clone()
        })
    }

    pub fn run_storage_cleanup(&self, cfg: &OverlookConfig) -> anyhow::Result<MaintenanceStats> {
        StoragePruner::new(self.db.clone(), cfg.storage.clone()).run_maintenance_cycle()
    }

    pub fn send_ptz(&self, cam: CameraConfig, cmd: PtzCommand) {
        let ptz = self.ptz.clone();
        self.rt.spawn(async move {
            if let Err(err) = ptz.send(&cam, cmd).await {
                tracing::warn!(camera = %cam.id, error = %err, "ONVIF PTZ command failed");
            }
        });
    }

    pub fn shutdown(&self) {
        let runtimes = self.runtimes.clone();
        self.rt.block_on(async move {
            let mut guard = runtimes.write().await;
            for (_, rt) in guard.drain() {
                rt.stop();
            }
        });
        if let Ok(mut man) = self.manual_recorders.lock() {
            for (_, h) in man.drain() {
                h.abort();
            }
        }
        if let Ok(mut web) = self.web_server_task.lock() {
            if let Some(h) = web.take() {
                h.abort();
            }
        }
        let _ = self.db.reconcile_orphaned_segments();
    }
}

pub fn save_rgba_jpeg(rgba: &[u8], width: u32, height: u32, path: &Path) -> anyhow::Result<()> {
    let img = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| anyhow::anyhow!("invalid RGBA frame dimensions"))?;
    let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
    let mut out = std::fs::File::create(path)?;
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
    enc.encode_image(&rgb)?;
    Ok(())
}
