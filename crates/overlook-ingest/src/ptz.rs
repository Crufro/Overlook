use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use chrono::Utc;
use overlook_core::CameraConfig;
use reqwest::Client;
use sha1::{Digest, Sha1};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub enum PtzCommand {
    /// Continuous pan/tilt/zoom velocity in -1.0..=1.0
    ContinuousMove { pan: f32, tilt: f32, zoom: f32 },
    /// Stop all active pan/tilt/zoom motion
    Stop,
    /// Move to a saved preset token
    GotoPreset { token: String },
    /// Save current camera position as a named preset
    SetPreset { name: String },
    /// Toggle camera spotlight / floodlight / IR auxiliary output
    SetLight { on: bool },
}

pub struct OnvifPtzClient {
    http: Client,
}

impl OnvifPtzClient {
    pub fn new() -> Self {
        Self {
            http: Client::builder()
                .timeout(Duration::from_secs(4))
                .build()
                .expect("reqwest ptz client"),
        }
    }

    pub async fn send(&self, cam: &CameraConfig, cmd: PtzCommand) -> Result<()> {
        let endpoint = resolve_ptz_endpoint(cam)?;
        let profile = cam
            .capabilities
            .onvif_profile_token
            .as_deref()
            .unwrap_or("Profile_1");

        let body = build_ptz_soap_body(profile, &cmd);
        let envelope = build_soap_envelope(
            cam.username.as_deref(),
            cam.password.as_deref(),
            &body,
        );

        let resp = self
            .http
            .post(&endpoint)
            .header("Content-Type", "application/soap+xml; charset=utf-8")
            .body(envelope)
            .send()
            .await
            .with_context(|| format!("ONVIF PTZ request failed to {endpoint}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("ONVIF PTZ error ({status}): {}", text.lines().next().unwrap_or(""));
        }
        Ok(())
    }
}

impl Default for OnvifPtzClient {
    fn default() -> Self {
        Self::new()
    }
}

pub fn resolve_ptz_endpoint(cam: &CameraConfig) -> Result<String> {
    if let Some(url) = cam.onvif_url.as_deref().filter(|s| !s.trim().is_empty()) {
        return Ok(url.replace("device_service", "ptz_service"));
    }
    let parsed = url::Url::parse(&cam.main_rtsp_url)
        .context("camera has no valid ONVIF or RTSP host")?;
    let host = parsed.host_str().context("missing camera host")?;
    let port = if cam
        .vendor
        .as_deref()
        .map(|v| v.to_ascii_lowercase().contains("reolink"))
        .unwrap_or(false)
    {
        8000
    } else if cam
        .vendor
        .as_deref()
        .map(|v| v.to_ascii_lowercase().contains("tapo"))
        .unwrap_or(false)
    {
        2020
    } else {
        80
    };
    Ok(format!("http://{host}:{port}/onvif/ptz_service"))
}

pub fn build_ptz_soap_body(profile_token: &str, cmd: &PtzCommand) -> String {
    match cmd {
        PtzCommand::ContinuousMove { pan, tilt, zoom } => {
            let p = pan.clamp(-1.0, 1.0);
            let t = tilt.clamp(-1.0, 1.0);
            let z = zoom.clamp(-1.0, 1.0);
            format!(
                r#"<tptz:ContinuousMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema">
  <tptz:ProfileToken>{profile_token}</tptz:ProfileToken>
  <tptz:Velocity>
    <tt:PanTilt x="{p:.2}" y="{t:.2}"/>
    <tt:Zoom x="{z:.2}"/>
  </tptz:Velocity>
</tptz:ContinuousMove>"#
            )
        }
        PtzCommand::Stop => format!(
            r#"<tptz:Stop xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl">
  <tptz:ProfileToken>{profile_token}</tptz:ProfileToken>
  <tptz:PanTilt>true</tptz:PanTilt>
  <tptz:Zoom>true</tptz:Zoom>
</tptz:Stop>"#
        ),
        PtzCommand::GotoPreset { token } => format!(
            r#"<tptz:GotoPreset xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl">
  <tptz:ProfileToken>{profile_token}</tptz:ProfileToken>
  <tptz:PresetToken>{token}</tptz:PresetToken>
</tptz:GotoPreset>"#
        ),
        PtzCommand::SetPreset { name } => format!(
            r#"<tptz:SetPreset xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl">
  <tptz:ProfileToken>{profile_token}</tptz:ProfileToken>
  <tptz:PresetName>{name}</tptz:PresetName>
</tptz:SetPreset>"#
        ),
        PtzCommand::SetLight { on } => {
            let state = if *on { "on" } else { "off" };
            format!(
                r#"<tptz:SendAuxiliaryCommand xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl">
  <tptz:ProfileToken>{profile_token}</tptz:ProfileToken>
  <tptz:AuxiliaryData>tt:light|{state}</tptz:AuxiliaryData>
</tptz:SendAuxiliaryCommand>"#
            )
        }
    }
}

/// Builds an ONVIF SOAP 1.2 envelope with WS-UsernameToken SHA-1 PasswordDigest when credentials exist.
pub fn build_soap_envelope(user: Option<&str>, pass: Option<&str>, body_xml: &str) -> String {
    let security_header = if let Some(username) = user.filter(|u| !u.is_empty()) {
        let password = pass.unwrap_or("");
        let nonce_raw = Uuid::new_v4().as_bytes().to_vec();
        let created = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

        let mut hasher = Sha1::new();
        hasher.update(&nonce_raw);
        hasher.update(created.as_bytes());
        hasher.update(password.as_bytes());
        let digest = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
        let nonce_b64 = base64::engine::general_purpose::STANDARD.encode(&nonce_raw);

        format!(
            r#"<s:Header>
  <Security s:mustUnderstand="1" xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">
    <UsernameToken>
      <Username>{username}</Username>
      <Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest}</Password>
      <Nonce EncodingType="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary">{nonce_b64}</Nonce>
      <Created xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">{created}</Created>
    </UsernameToken>
  </Security>
</s:Header>"#
        )
    } else {
        String::new()
    };

    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">
{security_header}
<s:Body>
{body_xml}
</s:Body>
</s:Envelope>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_onvif_ptz_and_light_soap_envelopes() {
        let move_xml = build_ptz_soap_body(
            "Profile_1",
            &PtzCommand::ContinuousMove {
                pan: 0.5,
                tilt: -0.25,
                zoom: 0.1,
            },
        );
        assert!(move_xml.contains("tptz:ContinuousMove"));
        assert!(move_xml.contains(r#"x="0.50" y="-0.25""#));

        let light_xml = build_ptz_soap_body("Profile_1", &PtzCommand::SetLight { on: true });
        assert!(light_xml.contains("tt:light|on"));

        let env = build_soap_envelope(Some("admin"), Some("pass123"), &move_xml);
        assert!(env.contains("<Username>admin</Username>"));
        assert!(env.contains("PasswordDigest"));
    }
}
