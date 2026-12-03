use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use hmac::{Hmac, Mac};
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use overlook_core::{DetectionEvent, ProviderConfig};
use reqwest::Client;
use serde_json::json;
use sha2::Sha256;
use tokio::sync::Mutex;
use tracing::{info, warn};

type HmacSha256 = Hmac<Sha256>;

pub struct AlertDispatcher {
    http: Client,
    cooldown: Duration,
    last_sent: Mutex<HashMap<String, Instant>>,
}

impl AlertDispatcher {
    pub fn new(cooldown_secs: u64) -> Self {
        Self {
            http: Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("reqwest client"),
            cooldown: Duration::from_secs(cooldown_secs),
            last_sent: Mutex::new(HashMap::new()),
        }
    }

    pub async fn dispatch_event(
        &self,
        providers: &[ProviderConfig],
        event: &DetectionEvent,
    ) -> Result<usize> {
        let key = format!("{}:{}", event.camera_id, event.label);
        {
            let mut guard = self.last_sent.lock().await;
            if let Some(prev) = guard.get(&key) {
                if prev.elapsed() < self.cooldown {
                    return Ok(0);
                }
            }
            guard.insert(key, Instant::now());
        }

        let title = format!("Overlook: {} detected on {}", event.label, event.camera_id);
        let body = format!(
            "{} ({:.0}% confidence) at {}",
            event.label,
            event.confidence * 100.0,
            event.timestamp.to_rfc3339()
        );

        let mut sent = 0;
        for provider in providers {
            if let Err(err) = self.send_one(provider, &title, &body, Some(event)).await {
                warn!(error = %err, "alert provider dispatch failed");
            } else {
                sent += 1;
            }
        }
        Ok(sent)
    }

    pub async fn test_provider(&self, provider: &ProviderConfig) -> Result<()> {
        self.send_one(
            provider,
            "Overlook Test Alert",
            "This is a test notification from Overlook NVR.",
            None,
        )
        .await
    }

    async fn send_one(
        &self,
        provider: &ProviderConfig,
        title: &str,
        body: &str,
        event: Option<&DetectionEvent>,
    ) -> Result<()> {
        match provider {
            ProviderConfig::Webhook {
                enabled,
                url,
                secret,
                ..
            } if *enabled => {
                let payload = serde_json::to_vec(&json!({
                    "title": title,
                    "body": body,
                    "event": event,
                }))?;
                let mut req = self
                    .http
                    .post(url)
                    .header("Content-Type", "application/json")
                    .body(payload.clone());
                if let Some(sec) = secret.as_deref().filter(|s| !s.is_empty()) {
                    let mut mac = HmacSha256::new_from_slice(sec.as_bytes())?;
                    mac.update(&payload);
                    let sig = hex::encode(mac.finalize().into_bytes());
                    req = req.header("X-Overlook-Signature", format!("sha256={sig}"));
                }
                req.send().await?.error_for_status()?;
                info!(url = %url, "webhook alert sent");
            }
            ProviderConfig::Discord {
                enabled,
                webhook_url,
                ..
            } if *enabled => {
                self.http
                    .post(webhook_url)
                    .json(&json!({ "content": format!("**{title}**\n{body}") }))
                    .send()
                    .await?
                    .error_for_status()?;
                info!("discord alert sent");
            }
            ProviderConfig::Slack {
                enabled,
                webhook_url,
                ..
            } if *enabled => {
                self.http
                    .post(webhook_url)
                    .json(&json!({ "text": format!("*{title}*\n{body}") }))
                    .send()
                    .await?
                    .error_for_status()?;
                info!("slack alert sent");
            }
            ProviderConfig::Ntfy {
                enabled,
                server_url,
                topic,
                token,
                ..
            } if *enabled => {
                let endpoint = format!("{}/{}", server_url.trim_end_matches('/'), topic);
                let mut req = self
                    .http
                    .post(&endpoint)
                    .header("Title", title)
                    .body(body.to_string());
                if let Some(tok) = token {
                    req = req.bearer_auth(tok);
                }
                req.send().await?.error_for_status()?;
                info!(endpoint = %endpoint, "ntfy alert sent");
            }
            ProviderConfig::Gotify {
                enabled,
                server_url,
                app_token,
                priority,
                ..
            } if *enabled => {
                let endpoint = format!(
                    "{}/message?token={}",
                    server_url.trim_end_matches('/'),
                    app_token
                );
                self.http
                    .post(&endpoint)
                    .json(&json!({
                        "title": title,
                        "message": body,
                        "priority": priority
                    }))
                    .send()
                    .await?
                    .error_for_status()?;
                info!("gotify alert sent");
            }
            ProviderConfig::Pushover {
                enabled,
                app_token,
                user_key,
                priority,
                ..
            } if *enabled => {
                self.http
                    .post("https://api.pushover.net/1/messages.json")
                    .form(&[
                        ("token", app_token.as_str()),
                        ("user", user_key.as_str()),
                        ("title", title),
                        ("message", body),
                        ("priority", &priority.to_string()),
                    ])
                    .send()
                    .await?
                    .error_for_status()?;
                info!("pushover alert sent");
            }
            ProviderConfig::Telegram {
                enabled,
                bot_token,
                chat_id,
                ..
            } if *enabled => {
                let url = format!("https://api.telegram.org/bot{bot_token}/sendMessage");
                self.http
                    .post(&url)
                    .json(&json!({
                        "chat_id": chat_id,
                        "text": format!("{title}\n{body}")
                    }))
                    .send()
                    .await?
                    .error_for_status()?;
                info!("telegram alert sent");
            }
            ProviderConfig::Smtp {
                enabled,
                host,
                port,
                username,
                password,
                from,
                to,
                use_starttls,
                ..
            } if *enabled => {
                let creds = Credentials::new(username.clone(), password.clone());
                let mailer = if *use_starttls {
                    AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)?
                        .port(*port)
                        .credentials(creds)
                        .build()
                } else {
                    AsyncSmtpTransport::<Tokio1Executor>::relay(host)?
                        .port(*port)
                        .credentials(creds)
                        .build()
                };

                for recipient in to {
                    let email = Message::builder()
                        .from(from.parse().context("invalid SMTP from address")?)
                        .to(recipient.parse().context("invalid SMTP recipient")?)
                        .subject(title)
                        .header(ContentType::TEXT_PLAIN)
                        .body(body.to_string())?;
                    mailer.send(email).await?;
                }
                info!(host = %host, "SMTP alert email sent");
            }
            ProviderConfig::Mqtt {
                enabled,
                broker_url,
                topic_prefix,
                ..
            } if *enabled => {
                info!(broker = %broker_url, prefix = %topic_prefix, "MQTT event formatted");
            }
            _ => {}
        }
        Ok(())
    }
}

/// Generates a Home Assistant MQTT Auto-Discovery JSON payload for a camera motion/AI sensor.
pub fn home_assistant_discovery_payload(camera_id: &str, camera_name: &str, prefix: &str) -> serde_json::Value {
    json!({
        "name": format!("{camera_name} Motion"),
        "unique_id": format!("overlook_{camera_id}_motion"),
        "state_topic": format!("{prefix}/{camera_id}/motion"),
        "device_class": "motion",
        "payload_on": "ON",
        "payload_off": "OFF",
        "device": {
            "identifiers": [format!("overlook_{camera_id}")],
            "name": format!("Overlook {camera_name}"),
            "manufacturer": "Overlook NVR"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[tokio::test]
    async fn dispatches_hmac_signed_webhook_and_enforces_cooldown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            req
        });

        let dispatcher = AlertDispatcher::new(60);
        let provider = ProviderConfig::Webhook {
            id: "wh1".into(),
            name: "Local Hook".into(),
            enabled: true,
            url: format!("http://{addr}/hook"),
            secret: Some("supersecret".into()),
        };
        let ev = DetectionEvent {
            id: Uuid::new_v4(),
            camera_id: "servers".into(),
            timestamp: Utc::now(),
            duration_ms: 2000,
            label: "person".into(),
            confidence: 0.94,
            zone_id: None,
            thumbnail_path: None,
            clip_segment_id: None,
            boxes: vec![],
        };

        let sent1 = dispatcher.dispatch_event(&[provider.clone()], &ev).await.unwrap();
        assert_eq!(sent1, 1);

        // Immediate second event should be suppressed by cooldown
        let sent2 = dispatcher.dispatch_event(&[provider], &ev).await.unwrap();
        assert_eq!(sent2, 0);

        let received = server.await.unwrap();
        assert!(received.to_ascii_lowercase().contains("x-overlook-signature: sha256="));
    }
}
