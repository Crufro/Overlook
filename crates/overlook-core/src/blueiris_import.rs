use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};

use crate::config::CameraConfig;
use crate::model::RecordingMode;

/// Reads Blue Iris camera configurations directly from the Windows Registry
/// (`HKLM\SOFTWARE\Perspective Software\Blue Iris\Cameras`), read-only.
#[cfg(windows)]
pub fn import_from_windows_registry() -> Result<Vec<CameraConfig>> {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let cams_key = hklm
        .open_subkey(r"SOFTWARE\Perspective Software\Blue Iris\Cameras")
        .context("Blue Iris registry key not found under HKLM")?;

    let mut cameras = Vec::new();
    for cam_key_name in cams_key.enum_keys().filter_map(|k| k.ok()) {
        let Ok(sub) = cams_key.open_subkey(&cam_key_name) else {
            continue;
        };
        let ip: String = sub.get_value("ip").unwrap_or_default();
        if ip.trim().is_empty() {
            continue;
        }
        let rtsp_port: u32 = sub.get_value("rtspport").unwrap_or(554);
        let rtsp_port = if rtsp_port == 0 { 554 } else { rtsp_port as u16 };
        let main_path: String = sub
            .get_value("ip_path")
            .unwrap_or_else(|_| "/".to_string());
        let sub_path: String = sub.get_value("ip_path2").unwrap_or_default();
        let fullname: String = sub.get_value("fullname").unwrap_or_default();
        let shortname: String = sub.get_value("shortname").unwrap_or_default();
        let enabled_dw: u32 = sub.get_value("enabled").unwrap_or(1);
        let onvif_port: u32 = sub.get_value("onvifport").unwrap_or(0);

        let name = if !fullname.trim().is_empty() {
            fullname
        } else if !shortname.trim().is_empty() {
            shortname
        } else {
            cam_key_name.clone()
        };

        cameras.push(CameraConfig {
            id: sanitize_id(&cam_key_name),
            name,
            enabled: enabled_dw != 0,
            vendor: guess_vendor_from_path(&main_path),
            main_rtsp_url: build_rtsp_url(&ip, rtsp_port, &main_path),
            sub_rtsp_url: if sub_path.trim().is_empty() {
                None
            } else {
                Some(build_rtsp_url(&ip, rtsp_port, &sub_path))
            },
            username: sub
                .get_value::<String, _>("user")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            password: None,
            onvif_url: if onvif_port > 0 {
                Some(format!("http://{ip}:{onvif_port}/onvif/device_service"))
            } else {
                None
            },
            recording_mode: RecordingMode::ContinuousPlusAlerts,
            direct_to_disk: true,
            audio_enabled: true,
            motion: crate::config::MotionSettings::default(),
            capabilities: crate::config::CameraCapabilities::default(),
            zones: Vec::new(),
            groups: Vec::new(),
        });
    }

    cameras.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(cameras)
}

#[cfg(not(windows))]
pub fn import_from_windows_registry() -> Result<Vec<CameraConfig>> {
    anyhow::bail!("Windows Registry import is only supported on Windows")
}

/// Parses a Blue Iris `.reg` export (UTF-16LE with BOM or UTF-8) and extracts
/// camera definitions without modifying any Blue Iris files or registry keys.
pub fn parse_blueiris_reg_file(path: &Path) -> Result<Vec<CameraConfig>> {
    let raw_bytes =
        std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let text = decode_reg_text(&raw_bytes);
    Ok(parse_blueiris_reg_str(&text))
}

fn decode_reg_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

pub fn parse_blueiris_reg_str(content: &str) -> Vec<CameraConfig> {
    let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current_cam: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            let header = &line[1..line.len() - 1];
            current_cam = extract_camera_section_name(header);
            continue;
        }
        let Some(cam_key) = current_cam.as_ref() else {
            continue;
        };
        if let Some((k, v)) = parse_reg_kv(line) {
            sections
                .entry(cam_key.clone())
                .or_default()
                .insert(k.to_lowercase(), v);
        }
    }

    let mut cameras = Vec::new();
    for (cam_key, kv) in sections {
        let Some(ip) = kv.get("ip").filter(|s| !s.is_empty()) else {
            continue;
        };
        let rtsp_port = kv
            .get("rtspport")
            .and_then(|s| parse_dword_or_int(s))
            .unwrap_or(554);
        let main_path = kv
            .get("ip_path")
            .cloned()
            .unwrap_or_else(|| "/".to_string());
        let sub_path = kv.get("ip_path2").filter(|s| !s.is_empty()).cloned();

        let main_rtsp_url = build_rtsp_url(ip, rtsp_port, &main_path);
        let sub_rtsp_url = sub_path.map(|p| build_rtsp_url(ip, rtsp_port, &p));

        let name = kv
            .get("fullname")
            .or_else(|| kv.get("shortname"))
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| cam_key.clone());

        let enabled = kv
            .get("enabled")
            .and_then(|s| parse_dword_or_int(s))
            .map(|v| v != 0)
            .unwrap_or(true);

        let onvif_port = kv.get("onvifport").and_then(|s| parse_dword_or_int(s));
        let onvif_url = onvif_port.map(|p| format!("http://{ip}:{p}/onvif/device_service"));

        cameras.push(CameraConfig {
            id: sanitize_id(&cam_key),
            name,
            enabled,
            vendor: guess_vendor_from_path(&main_path),
            main_rtsp_url,
            sub_rtsp_url,
            username: kv.get("user").filter(|s| !s.is_empty()).cloned(),
            password: None, // Blue Iris encrypts passwords in registry; user enters or supplies via UI
            onvif_url,
            recording_mode: RecordingMode::ContinuousPlusAlerts,
            direct_to_disk: true,
            audio_enabled: true,
            motion: crate::config::MotionSettings::default(),
            capabilities: crate::config::CameraCapabilities::default(),
            zones: Vec::new(),
            groups: Vec::new(),
        });
    }

    cameras.sort_by(|a, b| a.id.cmp(&b.id));
    cameras
}

fn extract_camera_section_name(header: &str) -> Option<String> {
    let marker = "\\Cameras\\";
    let idx = header.find(marker)?;
    let rest = &header[idx + marker.len()..];
    if rest.is_empty() || rest.contains('\\') {
        return None;
    }
    Some(rest.to_string())
}

fn parse_reg_kv(line: &str) -> Option<(String, String)> {
    let mut parts = line.splitn(2, '=');
    let raw_key = parts.next()?.trim();
    let raw_val = parts.next()?.trim();
    if !raw_key.starts_with('"') || !raw_key.ends_with('"') {
        return None;
    }
    let key = raw_key[1..raw_key.len() - 1].to_string();
    let val = if raw_val.starts_with('"') && raw_val.ends_with('"') && raw_val.len() >= 2 {
        raw_val[1..raw_val.len() - 1]
            .replace("\\\\", "\\")
            .replace("\\\"", "\"")
    } else {
        raw_val.to_string()
    };
    Some((key, val))
}

fn parse_dword_or_int(raw: &str) -> Option<u16> {
    if let Some(hex) = raw.strip_prefix("dword:") {
        u16::from_str_radix(hex, 16).ok()
    } else {
        raw.parse::<u16>().ok()
    }
}

fn build_rtsp_url(ip: &str, port: u16, path: &str) -> String {
    if ip.starts_with("rtsp://") {
        return ip.to_string();
    }
    let clean_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    format!("rtsp://{ip}:{port}{clean_path}")
}

fn guess_vendor_from_path(path: &str) -> Option<String> {
    let p = path.to_ascii_lowercase();
    if p.contains("preview_01") || p.contains("h264preview") || p.contains("h265preview") {
        Some("Reolink".to_string())
    } else if p.contains("streaming/channels") {
        Some("Hikvision".to_string())
    } else if p.contains("cam/realmonitor") {
        Some("Dahua / Amcrest".to_string())
    } else if p.contains("axis-media") {
        Some("Axis".to_string())
    } else if p.contains("stream1") && !p.contains("media") {
        Some("TP-Link Tapo".to_string())
    } else {
        None
    }
}

fn sanitize_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_reg_camera() {
        let sample = r#"
[HKEY_LOCAL_MACHINE\SOFTWARE\Perspective Software\Blue Iris\Cameras\FrontDoor]
"ip"="192.168.1.50"
"ip_path"="/h264Preview_01_main"
"rtspport"=dword:0000022a
"fullname"="Front Door"
"enabled"=dword:00000001
"#;
        let cams = parse_blueiris_reg_str(sample);
        assert_eq!(cams.len(), 1);
        assert_eq!(cams[0].id, "frontdoor");
        assert_eq!(cams[0].name, "Front Door");
        assert_eq!(cams[0].main_rtsp_url, "rtsp://192.168.1.50:554/h264Preview_01_main");
    }

    #[cfg(windows)]
    #[test]
    fn reads_local_blueiris_registry_if_installed() {
        if let Ok(cams) = import_from_windows_registry() {
            println!("Found {} Blue Iris camera(s) in registry:", cams.len());
            for c in &cams {
                println!("  - id={} name={} url={}", c.id, c.name, c.main_rtsp_url);
            }
            assert!(!cams.is_empty());
        }
    }
}
