use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use overlook_alerts::AlertDispatcher;
use overlook_core::blueiris_import::{import_from_windows_registry, parse_blueiris_reg_file};
use overlook_core::{CameraConfig, Database, OverlookConfig, ProviderConfig};
use overlook_ingest::{
    discover_onvif_cameras, DiscoveredCamera, IngestManager, MediaCodec, OnvifPtzClient, PtzCommand,
};
use overlook_media::{DirectRecorder, StoragePruner};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio_util::io::ReaderStream;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use tracing::info;

#[derive(Clone)]
pub struct AppState {
    pub config_path: PathBuf,
    pub config: Arc<RwLock<OverlookConfig>>,
    pub db: Database,
    pub ingest: Arc<IngestManager>,
    pub alerts: Arc<AlertDispatcher>,
}

impl AppState {
    pub async fn initialize(config_path: PathBuf) -> Result<Self> {
        let cfg = OverlookConfig::load(&config_path)?;
        let db_path = cfg.storage.data_dir.join("overlook.db");
        let db = Database::open(&db_path)?;

        let ingest = Arc::new(IngestManager::new());
        let alerts = Arc::new(AlertDispatcher::new(30));

        StoragePruner::new(db.clone(), cfg.storage.clone()).spawn();

        for cam in &cfg.cameras {
            if cam.enabled {
                let feed = ingest.start_camera(cam.clone()).await;
                if cam.direct_to_disk {
                    DirectRecorder::spawn(
                        feed,
                        db.clone(),
                        cfg.storage.hot_dir.clone(),
                        cfg.storage.segment_seconds,
                        cfg.storage.pre_trigger_seconds,
                    );
                }
            }
        }

        Ok(Self {
            config_path,
            config: Arc::new(RwLock::new(cfg)),
            db,
            ingest,
            alerts,
        })
    }
}

pub fn build_router(state: AppState, web_dist_dir: Option<PathBuf>, web_ui_enabled: bool) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/auth/status", get(auth_status))
        .route("/auth/verify", post(auth_verify))
        .route("/config", get(get_config).put(update_config))
        .route("/telemetry", get(get_telemetry))
        .route("/cameras", get(list_cameras).post(upsert_camera))
        .route("/cameras/{id}", put(upsert_camera).delete(delete_camera))
        .route("/cameras/{id}/live.mp4", get(live_mp4_stream))
        .route("/cameras/{id}/ptz", post(camera_ptz))
        .route("/discover", post(discover_cameras))
        .route("/import/blueiris", post(import_blueiris))
        .route("/segments", get(list_segments))
        .route("/segments/lock", post(lock_segments))
        .route("/segments/delete", post(delete_segments))
        .route("/events", get(list_events))
        .route("/providers/test", post(test_provider))
        .with_state(state);

    let mut app = Router::new()
        .nest("/api", api)
        .layer(CorsLayer::permissive());

    if web_ui_enabled {
        if let Some(dir) = web_dist_dir.filter(|p| p.exists()) {
            info!(dir = %dir.display(), "serving optional web frontend");
            app = app.fallback_service(ServeDir::new(dir));
        }
    }

    app
}

pub async fn serve(config_path: PathBuf, web_dist_dir: Option<PathBuf>) -> Result<()> {
    let state = AppState::initialize(config_path).await?;
    let (bind_addr, port, web_ui_enabled) = {
        let cfg = state.config.read().await;
        (
            cfg.server.bind_addr.clone(),
            cfg.server.port,
            cfg.server.web_ui_enabled,
        )
    };
    let addr: SocketAddr = format!("{bind_addr}:{port}").parse()?;
    let app = build_router(state, web_dist_dir, web_ui_enabled);
    info!(%addr, web_ui_enabled, "Overlook server listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[derive(Serialize)]
struct HealthResponse {
    app: &'static str,
    version: &'static str,
    status: &'static str,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        app: "Overlook",
        version: env!("CARGO_PKG_VERSION"),
        status: "ok",
    })
}

async fn get_config(State(state): State<AppState>) -> Json<OverlookConfig> {
    Json(state.config.read().await.clone())
}

async fn update_config(
    State(state): State<AppState>,
    Json(new_cfg): Json<OverlookConfig>,
) -> Result<Json<OverlookConfig>, (StatusCode, String)> {
    new_cfg
        .save(&state.config_path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    *state.config.write().await = new_cfg.clone();
    Ok(Json(new_cfg))
}

async fn get_telemetry(
    State(state): State<AppState>,
) -> Json<Vec<overlook_core::CameraTelemetry>> {
    Json(state.ingest.all_telemetry().await)
}

async fn list_cameras(State(state): State<AppState>) -> Json<Vec<CameraConfig>> {
    Json(state.config.read().await.cameras.clone())
}

async fn upsert_camera(
    State(state): State<AppState>,
    Json(cam): Json<CameraConfig>,
) -> Result<Json<CameraConfig>, (StatusCode, String)> {
    let (hot_dir, seg_secs, pre_secs) = {
        let mut cfg = state.config.write().await;
        if let Some(existing) = cfg.cameras.iter_mut().find(|c| c.id == cam.id) {
            *existing = cam.clone();
        } else {
            cfg.cameras.push(cam.clone());
        }
        cfg.save(&state.config_path)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        (
            cfg.storage.hot_dir.clone(),
            cfg.storage.segment_seconds,
            cfg.storage.pre_trigger_seconds,
        )
    };

    if cam.enabled {
        let feed = state.ingest.start_camera(cam.clone()).await;
        if cam.direct_to_disk {
            DirectRecorder::spawn(feed, state.db.clone(), hot_dir, seg_secs, pre_secs);
        }
    } else {
        state.ingest.stop_camera(&cam.id).await;
    }

    Ok(Json(cam))
}

async fn delete_camera(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    state.ingest.stop_camera(&id).await;
    let mut cfg = state.config.write().await;
    cfg.cameras.retain(|c| c.id != id);
    cfg.save(&state.config_path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn discover_cameras() -> Result<Json<Vec<DiscoveredCamera>>, (StatusCode, String)> {
    let found = discover_onvif_cameras(std::time::Duration::from_secs(3))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(found))
}

#[derive(Deserialize)]
struct BlueIrisImportReq {
    reg_path: Option<PathBuf>,
}

async fn import_blueiris(
    State(state): State<AppState>,
    Json(req): Json<BlueIrisImportReq>,
) -> Result<Json<Vec<CameraConfig>>, (StatusCode, String)> {
    let imported = if let Some(path) = req.reg_path {
        parse_blueiris_reg_file(&path)
    } else {
        import_from_windows_registry()
    }
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let mut cfg = state.config.write().await;
    for cam in &imported {
        if !cfg.cameras.iter().any(|c| c.id == cam.id) {
            cfg.cameras.push(cam.clone());
        }
    }
    cfg.save(&state.config_path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(imported))
}

#[derive(Deserialize)]
struct SegmentQuery {
    camera_id: Option<String>,
    limit: Option<i64>,
}

async fn list_segments(
    State(state): State<AppState>,
    Query(q): Query<SegmentQuery>,
) -> Result<Json<Vec<overlook_core::RecordingSegment>>, (StatusCode, String)> {
    let segs = state
        .db
        .list_segments(q.camera_id.as_deref(), q.limit.unwrap_or(100))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(segs))
}

#[derive(Deserialize)]
struct EventQuery {
    camera_id: Option<String>,
    label: Option<String>,
    limit: Option<i64>,
}

async fn list_events(
    State(state): State<AppState>,
    Query(q): Query<EventQuery>,
) -> Result<Json<Vec<overlook_core::DetectionEvent>>, (StatusCode, String)> {
    let events = state
        .db
        .list_events(q.camera_id.as_deref(), q.label.as_deref(), q.limit.unwrap_or(100))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(events))
}

#[derive(Serialize)]
struct AuthStatusResp {
    has_pin: bool,
    require_pin_on_boot: bool,
    require_pin_for_locked_clips: bool,
    require_pin_for_bulk_delete: bool,
}

async fn auth_status(State(state): State<AppState>) -> Json<AuthStatusResp> {
    let sec = &state.config.read().await.security;
    Json(AuthStatusResp {
        has_pin: sec.has_pin(),
        require_pin_on_boot: sec.require_pin_on_boot,
        require_pin_for_locked_clips: sec.require_pin_for_locked_clips,
        require_pin_for_bulk_delete: sec.require_pin_for_bulk_delete,
    })
}

#[derive(Deserialize)]
struct AuthVerifyReq {
    pin: String,
}

#[derive(Serialize)]
struct AuthVerifyResp {
    ok: bool,
}

async fn auth_verify(
    State(state): State<AppState>,
    Json(req): Json<AuthVerifyReq>,
) -> Json<AuthVerifyResp> {
    let ok = state.config.read().await.security.verify_pin(&req.pin);
    Json(AuthVerifyResp { ok })
}

#[derive(Deserialize)]
struct PtzReq {
    action: String,
    pan: Option<f32>,
    tilt: Option<f32>,
    zoom: Option<f32>,
    on: Option<bool>,
    token: Option<String>,
}

async fn camera_ptz(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PtzReq>,
) -> Result<StatusCode, (StatusCode, String)> {
    let cam = state
        .config
        .read()
        .await
        .cameras
        .iter()
        .find(|c| c.id == id)
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, "camera not found".to_string()))?;

    let cmd = match req.action.as_str() {
        "move" => PtzCommand::ContinuousMove {
            pan: req.pan.unwrap_or(0.0),
            tilt: req.tilt.unwrap_or(0.0),
            zoom: req.zoom.unwrap_or(0.0),
        },
        "stop" => PtzCommand::Stop,
        "light" => PtzCommand::SetLight {
            on: req.on.unwrap_or(false),
        },
        "preset" => PtzCommand::GotoPreset {
            token: req.token.unwrap_or_default(),
        },
        _ => return Err((StatusCode::BAD_REQUEST, "unknown ptz action".to_string())),
    };

    OnvifPtzClient::new()
        .send(&cam, cmd)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
struct LockSegmentsReq {
    ids: Vec<uuid::Uuid>,
    locked: bool,
    pin: Option<String>,
}

async fn lock_segments(
    State(state): State<AppState>,
    Json(req): Json<LockSegmentsReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !req.locked {
        let sec = &state.config.read().await.security;
        if sec.has_pin()
            && sec.require_pin_for_locked_clips
            && !sec.verify_pin(req.pin.as_deref().unwrap_or(""))
        {
            return Err((StatusCode::UNAUTHORIZED, "PIN required to unlock".to_string()));
        }
    }
    let updated = state
        .db
        .set_segments_locked(&req.ids, req.locked)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({ "updated": updated })))
}

#[derive(Deserialize)]
struct DeleteSegmentsReq {
    ids: Vec<uuid::Uuid>,
    pin: Option<String>,
}

async fn delete_segments(
    State(state): State<AppState>,
    Json(req): Json<DeleteSegmentsReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    {
        let sec = &state.config.read().await.security;
        if req.ids.len() > 1
            && sec.has_pin()
            && sec.require_pin_for_bulk_delete
            && !sec.verify_pin(req.pin.as_deref().unwrap_or(""))
        {
            return Err((StatusCode::UNAUTHORIZED, "PIN required for bulk delete".to_string()));
        }
    }
    let (deleted, skipped_locked) = state
        .db
        .delete_segments_with_files(&req.ids, false)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({
        "deleted": deleted,
        "skipped_locked": skipped_locked
    })))
}

async fn test_provider(
    State(state): State<AppState>,
    Json(provider): Json<ProviderConfig>,
) -> Result<StatusCode, (StatusCode, String)> {
    state
        .alerts
        .test_provider(&provider)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(StatusCode::OK)
}

/// Zero-transcode live fragmented MP4 stream fed directly from `overlook-ingest`.
async fn live_mp4_stream(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    let feed = state
        .ingest
        .get_feed(&id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "camera feed not active".to_string()))?;

    let mut rx = feed.subscribe();
    let codec = feed.telemetry.read().await.codec.clone();
    let input_fmt = if codec == MediaCodec::H265.as_str() {
        "hevc"
    } else {
        "h264"
    };

    let mut child = Command::new(overlook_core::resolve_ffmpeg_bin())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "+nobuffer+flush_packets",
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
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");

    tokio::spawn(async move {
        let mut saw_keyframe = false;
        while let Ok(pkt) = rx.recv().await {
            if !saw_keyframe {
                if !pkt.is_keyframe {
                    continue;
                }
                saw_keyframe = true;
            }
            if stdin.write_all(&pkt.data).await.is_err() {
                break;
            }
        }
        drop(stdin);
        let _ = child.kill().await;
    });

    let stream = ReaderStream::new(stdout);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}
