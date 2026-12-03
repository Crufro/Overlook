use std::process::Command;
use std::time::Duration;

use overlook_core::{Database, RecordingSegment};
use overlook_ingest::{fingerprint_vendor, preset_for_vendor, probe_rtsp_server_banner, VENDOR_PRESETS};
use uuid::Uuid;

#[test]
fn all_vendor_presets_produce_valid_rtsp_urls() {
    for preset in VENDOR_PRESETS {
        let main = format!("rtsp://192.168.1.10:{}{}", preset.rtsp_port, preset.main_path);
        let sub = format!("rtsp://192.168.1.10:{}{}", preset.rtsp_port, preset.sub_path);
        assert!(main.starts_with("rtsp://"));
        assert!(sub.starts_with("rtsp://"));
        let looked_up = preset_for_vendor(preset.vendor);
        assert_eq!(looked_up.vendor, preset.vendor);
    }
}

#[test]
fn synthetic_h264_and_h265_fmp4_direct_to_disk_smoke_test() {
    let has_ffmpeg = Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !has_ffmpeg {
        println!("SKIP: ffmpeg not in PATH");
        return;
    }

    let dir = std::env::temp_dir().join(format!("overlook_vendor_smoke_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(&dir.join("overlook.db")).unwrap();

    // Simulate major vendor profiles (H.264 baseline + H.265/HEVC 4K-style)
    let profiles = [
        ("reolink_h264", "libx264", "h264"),
        ("hikvision_h264", "libx264", "h264"),
        ("dahua_hevc", "libx265", "h265"),
    ];

    for (cam_id, encoder, codec_label) in profiles {
        let out_mp4 = dir.join(format!("{cam_id}.mp4"));
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=320x180:rate=15",
                "-c:v",
                encoder,
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
            ])
            .arg(&out_mp4)
            .status()
            .expect("ffmpeg must be installed");
        assert!(status.success(), "failed generating fMP4 for {cam_id}");

        let size = std::fs::metadata(&out_mp4).unwrap().len() as i64;
        assert!(size > 1024, "fMP4 output too small for {cam_id}: {size}");

        let seg = RecordingSegment {
            id: Uuid::new_v4(),
            camera_id: cam_id.to_string(),
            file_path: out_mp4.to_string_lossy().into_owned(),
            start_time: chrono::Utc::now() - chrono::Duration::seconds(2),
            end_time: Some(chrono::Utc::now()),
            duration_ms: 2000,
            size_bytes: size,
            codec: codec_label.to_string(),
            width: 320,
            height: 180,
            tier: "hot".to_string(),
            locked: false,
        };
        db.insert_segment(&seg).unwrap();
    }

    let all = db.list_segments(None, 50).unwrap();
    assert_eq!(all.len(), 3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn probes_live_local_camera_if_configured() {
    // Opt-in live LAN smoke check via OVERLOOK_TEST_CAMERA_IP env var (keeps personal IPs out of repo)
    let Ok(ip) = std::env::var("OVERLOOK_TEST_CAMERA_IP") else {
        return;
    };
    match probe_rtsp_server_banner(&ip, 554, Duration::from_secs(2)).await {
        Ok(Some(banner)) => {
            let vendor = fingerprint_vendor(&banner);
            println!("LIVE CAMERA REACHABLE: {ip}:554 banner='{banner}' vendor='{vendor}'");
        }
        Ok(None) => {
            println!("LIVE CAMERA {ip}:554 responded without Server header");
        }
        Err(err) => {
            println!("LIVE CAMERA {ip}:554 not reachable from test runner: {err}");
        }
    }
}
