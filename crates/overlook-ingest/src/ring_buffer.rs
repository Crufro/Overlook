use std::collections::VecDeque;

use bytes::Bytes;
use chrono::{DateTime, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCodec {
    H264,
    H265,
    Aac,
    Unknown,
}

impl MediaCodec {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Aac => "aac",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub camera_id: String,
    pub codec: MediaCodec,
    pub is_keyframe: bool,
    pub pts_90khz: i64,
    pub received_at: DateTime<Utc>,
    /// Annex-B or codec-native zero-copy payload
    pub data: Bytes,
    /// Optional SPS/PPS/VPS extradata attached on keyframes
    pub extradata: Option<Bytes>,
    pub width: u32,
    pub height: u32,
}

/// Bounded GOP-aligned ring buffer for pre-trigger recording.
/// Drops whole oldest GOPs so any flushed buffer always starts cleanly on a keyframe.
pub struct GopRingBuffer {
    packets: VecDeque<EncodedPacket>,
    max_duration_secs: i64,
    max_bytes: usize,
    current_bytes: usize,
}

impl GopRingBuffer {
    pub fn new(max_duration_secs: u32, max_bytes: usize) -> Self {
        Self {
            packets: VecDeque::with_capacity(512),
            max_duration_secs: max_duration_secs as i64,
            max_bytes,
            current_bytes: 0,
        }
    }

    pub fn push(&mut self, pkt: EncodedPacket) {
        self.current_bytes += pkt.data.len();
        let now = pkt.received_at;
        self.packets.push_back(pkt);
        self.evict_if_needed(now);
    }

    fn evict_if_needed(&mut self, now: DateTime<Utc>) {
        while self.packets.len() > 2 {
            let too_old = self
                .packets
                .front()
                .map(|p| (now - p.received_at).num_seconds() > self.max_duration_secs)
                .unwrap_or(false);
            let too_big = self.current_bytes > self.max_bytes;
            if !too_old && !too_big {
                break;
            }
            // Find the next keyframe after index 0 so we evict a whole GOP
            if let Some(next_kf) = self.packets.iter().skip(1).position(|p| p.is_keyframe) {
                let drop_count = next_kf + 1;
                for _ in 0..drop_count {
                    if let Some(old) = self.packets.pop_front() {
                        self.current_bytes = self.current_bytes.saturating_sub(old.data.len());
                    }
                }
            } else {
                break;
            }
        }
    }

    pub fn snapshot(&self) -> Vec<EncodedPacket> {
        self.packets.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }
}
