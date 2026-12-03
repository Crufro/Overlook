use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VendorPreset {
    pub vendor: &'static str,
    pub rtsp_port: u16,
    pub main_path: &'static str,
    pub sub_path: &'static str,
    pub onvif_port: u16,
}

pub const VENDOR_PRESETS: &[VendorPreset] = &[
    VendorPreset {
        vendor: "Reolink",
        rtsp_port: 554,
        main_path: "/h264Preview_01_main",
        sub_path: "/h264Preview_01_sub",
        onvif_port: 8000,
    },
    VendorPreset {
        vendor: "Reolink (H.265 / 4K)",
        rtsp_port: 554,
        main_path: "/Preview_01_main",
        sub_path: "/Preview_01_sub",
        onvif_port: 8000,
    },
    VendorPreset {
        vendor: "Hikvision",
        rtsp_port: 554,
        main_path: "/Streaming/Channels/101",
        sub_path: "/Streaming/Channels/102",
        onvif_port: 80,
    },
    VendorPreset {
        vendor: "Dahua / Amcrest / Lorex",
        rtsp_port: 554,
        main_path: "/cam/realmonitor?channel=1&subtype=0",
        sub_path: "/cam/realmonitor?channel=1&subtype=1",
        onvif_port: 80,
    },
    VendorPreset {
        vendor: "Axis",
        rtsp_port: 554,
        main_path: "/axis-media/media.amp?streamprofile=Quality",
        sub_path: "/axis-media/media.amp?streamprofile=Balanced",
        onvif_port: 80,
    },
    VendorPreset {
        vendor: "TP-Link Tapo",
        rtsp_port: 554,
        main_path: "/stream1",
        sub_path: "/stream2",
        onvif_port: 2020,
    },
    VendorPreset {
        vendor: "Uniview (UNV)",
        rtsp_port: 554,
        main_path: "/media/video1",
        sub_path: "/media/video2",
        onvif_port: 80,
    },
    VendorPreset {
        vendor: "UniFi Protect",
        rtsp_port: 7447,
        main_path: "/stream",
        sub_path: "/stream_low",
        onvif_port: 80,
    },
    VendorPreset {
        vendor: "Wyze / Thingino",
        rtsp_port: 554,
        main_path: "/ch0",
        sub_path: "/ch1",
        onvif_port: 80,
    },
    VendorPreset {
        vendor: "Generic ONVIF",
        rtsp_port: 554,
        main_path: "/stream1",
        sub_path: "/stream2",
        onvif_port: 80,
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredCamera {
    pub ip: String,
    pub vendor: String,
    pub model: Option<String>,
    pub onvif_url: Option<String>,
    pub suggested_main_rtsp: String,
    pub suggested_sub_rtsp: Option<String>,
    pub rtsp_server_banner: Option<String>,
}

/// Sends an ONVIF WS-Discovery multicast probe (`239.255.255.250:3702`) and
/// collects responding IP cameras within `timeout`.
pub async fn discover_onvif_cameras(timeout: Duration) -> Result<Vec<DiscoveredCamera>> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).await?;
    sock.set_broadcast(true)?;

    let msg_id = Uuid::new_v4();
    let probe_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope"
            xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing"
            xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"
            xmlns:dn="http://www.onvif.org/ver10/network/wsdl">
  <e:Header>
    <w:MessageID>uuid:{msg_id}</w:MessageID>
    <w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>
    <w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action>
  </e:Header>
  <e:Body>
    <d:Probe>
      <d:Types>dn:NetworkVideoTransmitter</d:Types>
    </d:Probe>
  </e:Body>
</e:Envelope>"#
    );

    let multicast = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 3702);
    let _ = sock.send_to(probe_xml.as_bytes(), multicast).await;

    let mut found: HashMap<String, DiscoveredCamera> = HashMap::new();
    let mut buf = vec![0u8; 8192];
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let rem = deadline - now;
        match tokio::time::timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, addr))) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                let ip = addr.ip().to_string();
                let cam = parse_ws_discovery_response(&ip, &text);
                found.entry(ip).or_insert(cam);
            }
            _ => break,
        }
    }

    // Enrich discovered cameras with RTSP OPTIONS banner if port 554 is open
    let mut results = Vec::with_capacity(found.len());
    for (_, mut cam) in found {
        if let Ok(Some(banner)) = probe_rtsp_server_banner(&cam.ip, 554, Duration::from_millis(600)).await {
            let detected = fingerprint_vendor(&banner);
            if cam.vendor == "Generic ONVIF" && detected != "Generic ONVIF" {
                cam.vendor = detected.to_string();
                let preset = preset_for_vendor(&cam.vendor);
                cam.suggested_main_rtsp = format!("rtsp://{}:{}{}", cam.ip, preset.rtsp_port, preset.main_path);
                cam.suggested_sub_rtsp = Some(format!("rtsp://{}:{}{}", cam.ip, preset.rtsp_port, preset.sub_path));
            }
            cam.rtsp_server_banner = Some(banner);
        }
        results.push(cam);
    }

    results.sort_by(|a, b| a.ip.cmp(&b.ip));
    Ok(results)
}

/// Hybrid LAN camera scanner: runs ONVIF WS-Discovery AND a fast parallel TCP/554
/// sweep across the local `/24` subnet so cameras with ONVIF disabled (e.g. default
/// Reolink/Tapo/Wyze) are still discovered automatically in < 1.5 seconds.
pub async fn scan_lan_for_cameras(timeout: Duration) -> Result<Vec<DiscoveredCamera>> {
    let mut found: HashMap<String, DiscoveredCamera> = HashMap::new();

    // 1. Run ONVIF WS-Discovery and local subnet /24 RTSP sweep concurrently
    let local_ip = detect_local_ipv4();
    let onvif_fut = discover_onvif_cameras(timeout);

    let rtsp_fut = async move {
        let Some(ipv4) = local_ip else {
            return Vec::new();
        };
        let octets = ipv4.octets();
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(64));
        let mut handles = Vec::with_capacity(254);

        for host in 1u8..=254u8 {
            if host == octets[3] {
                continue;
            }
            let ip = format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], host);
            let sem_clone = sem.clone();
            handles.push(tokio::spawn(async move {
                let _permit = sem_clone.acquire().await.ok()?;
                let banner = probe_rtsp_server_banner(&ip, 554, Duration::from_millis(450))
                    .await
                    .ok()??;
                let vendor = fingerprint_vendor(&banner).to_string();
                let preset = preset_for_vendor(&vendor);
                Some(DiscoveredCamera {
                    ip: ip.clone(),
                    vendor,
                    model: None,
                    onvif_url: None,
                    suggested_main_rtsp: format!(
                        "rtsp://{}:{}{}",
                        ip, preset.rtsp_port, preset.main_path
                    ),
                    suggested_sub_rtsp: Some(format!(
                        "rtsp://{}:{}{}",
                        ip, preset.rtsp_port, preset.sub_path
                    )),
                    rtsp_server_banner: Some(banner),
                })
            }));
        }

        let mut out = Vec::new();
        for h in handles {
            if let Ok(Some(cam)) = h.await {
                out.push(cam);
            }
        }
        out
    };

    let (onvif_res, rtsp_cams) = tokio::join!(onvif_fut, rtsp_fut);
    if let Ok(onvif_cams) = onvif_res {
        for cam in onvif_cams {
            found.insert(cam.ip.clone(), cam);
        }
    }
    for cam in rtsp_cams {
        found.entry(cam.ip.clone()).or_insert(cam);
    }

    let mut results: Vec<DiscoveredCamera> = found.into_values().collect();
    results.sort_by(|a, b| a.ip.cmp(&b.ip));
    Ok(results)
}

fn detect_local_ipv4() -> Option<Ipv4Addr> {
    // Non-routing UDP connect trick to ask the OS which local IPv4 interface reaches the LAN
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() => Some(v4),
        _ => None,
    }
}

/// Probes a specific IP:port with an RTSP `OPTIONS` request to verify connectivity
/// and capture the camera's `Server:` header for vendor identification.
pub async fn probe_rtsp_server_banner(
    ip: &str,
    port: u16,
    timeout: Duration,
) -> Result<Option<String>> {
    let addr = format!("{ip}:{port}");
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(&addr)).await??;
    let req = format!("OPTIONS rtsp://{ip}:{port}/ RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: Overlook/0.1\r\n\r\n");
    tokio::time::timeout(timeout, stream.write_all(req.as_bytes())).await??;

    let mut resp = vec![0u8; 2048];
    let n = tokio::time::timeout(timeout, stream.read(&mut resp)).await??;
    let text = String::from_utf8_lossy(&resp[..n]);
    for line in text.lines() {
        if let Some(val) = line.strip_prefix("Server:").or_else(|| line.strip_prefix("server:")) {
            return Ok(Some(val.trim().to_string()));
        }
    }
    if text.starts_with("RTSP/1.") {
        return Ok(Some("RTSP/1.0".to_string()));
    }
    Ok(None)
}

pub fn parse_ws_discovery_response(ip: &str, xml: &str) -> DiscoveredCamera {
    let xaddrs = extract_xml_tag(xml, "XAddrs");
    let scopes = extract_xml_tag(xml, "Scopes").unwrap_or_default();
    let onvif_url = xaddrs
        .as_deref()
        .and_then(|s| s.split_whitespace().next())
        .map(str::to_string);

    let model = scopes
        .split_whitespace()
        .find_map(|s| s.strip_prefix("onvif://www.onvif.org/hardware/"))
        .map(|s| s.replace("%20", " "));

    let vendor = fingerprint_vendor(&scopes).to_string();
    let preset = preset_for_vendor(&vendor);

    DiscoveredCamera {
        ip: ip.to_string(),
        vendor,
        model,
        onvif_url,
        suggested_main_rtsp: format!("rtsp://{}:{}{}", ip, preset.rtsp_port, preset.main_path),
        suggested_sub_rtsp: Some(format!("rtsp://{}:{}{}", ip, preset.rtsp_port, preset.sub_path)),
        rtsp_server_banner: None,
    }
}

pub fn fingerprint_vendor(hint: &str) -> &'static str {
    let h = hint.to_ascii_lowercase();
    if h.contains("reolink") {
        "Reolink"
    } else if h.contains("hikvision") || h.contains("hik") {
        "Hikvision"
    } else if h.contains("dahua") || h.contains("amcrest") || h.contains("lorex") {
        "Dahua / Amcrest / Lorex"
    } else if h.contains("axis") {
        "Axis"
    } else if h.contains("tapo") || h.contains("tp-link") {
        "TP-Link Tapo"
    } else if h.contains("uniview") || h.contains("unv") {
        "Uniview (UNV)"
    } else if h.contains("ubnt") || h.contains("unifi") || h.contains("ubiquiti") {
        "UniFi Protect"
    } else if h.contains("wyze") || h.contains("thingino") {
        "Wyze / Thingino"
    } else {
        "Generic ONVIF"
    }
}

pub fn preset_for_vendor(vendor: &str) -> &'static VendorPreset {
    VENDOR_PRESETS
        .iter()
        .find(|p| p.vendor.eq_ignore_ascii_case(vendor))
        .unwrap_or(&VENDOR_PRESETS[VENDOR_PRESETS.len() - 1])
}

fn extract_xml_tag(xml: &str, local_name: &str) -> Option<String> {
    let open_end = xml
        .find(&format!(":{local_name}>"))
        .or_else(|| xml.find(&format!("<{local_name}>")))?;
    let content_start = xml[open_end..].find('>')? + open_end + 1;
    let rest = &xml[content_start..];
    let close_idx = rest
        .find(&format!(":{local_name}>"))
        .or_else(|| rest.find(&format!("</{local_name}>")))?;
    let val = &rest[..close_idx];
    // Strip trailing "</prefix" if matched ":local_name>"
    let cleaned = val.rsplit_once("</").map(|(before, _)| before).unwrap_or(val);
    Some(cleaned.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reolink_onvif_probe_response() {
        let sample_xml = r#"
        <SOAP-ENV:Envelope>
          <SOAP-ENV:Body>
            <d:ProbeMatches>
              <d:ProbeMatch>
                <d:Scopes>onvif://www.onvif.org/name/Reolink onvif://www.onvif.org/hardware/RLC-810A</d:Scopes>
                <d:XAddrs>http://192.0.2.10:8000/onvif/device_service</d:XAddrs>
              </d:ProbeMatch>
            </d:ProbeMatches>
          </SOAP-ENV:Body>
        </SOAP-ENV:Envelope>"#;

        let cam = parse_ws_discovery_response("192.0.2.10", sample_xml);
        assert_eq!(cam.vendor, "Reolink");
        assert_eq!(cam.model.as_deref(), Some("RLC-810A"));
        assert_eq!(cam.onvif_url.as_deref(), Some("http://192.0.2.10:8000/onvif/device_service"));
        assert_eq!(cam.suggested_main_rtsp, "rtsp://192.0.2.10:554/h264Preview_01_main");
    }

    #[test]
    fn fingerprints_major_camera_vendors() {
        assert_eq!(fingerprint_vendor("Hikvision-Webs"), "Hikvision");
        assert_eq!(fingerprint_vendor("Dahua Rtsp Server"), "Dahua / Amcrest / Lorex");
        assert_eq!(fingerprint_vendor("AXIS M1065-LW"), "Axis");
        assert_eq!(fingerprint_vendor("TP-Link Tapo C200"), "TP-Link Tapo");
        assert_eq!(fingerprint_vendor("Unknown"), "Generic ONVIF");
    }
}
