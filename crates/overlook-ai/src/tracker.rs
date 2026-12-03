use overlook_core::BoundingBox;

#[derive(Debug, Clone)]
struct TrackState {
    id: u64,
    bbox: BoundingBox,
    missed_frames: u32,
    hits: u32,
    stationary_frames: u32,
}

/// Lightweight IoU / ByteTrack-style multi-object tracker.
/// Assigns persistent `track_id`s across frames and suppresses stationary objects
/// (e.g., parked cars) from re-triggering alerts.
pub struct ObjectTracker {
    next_id: u64,
    tracks: Vec<TrackState>,
    iou_threshold: f32,
    max_missed: u32,
    stationary_delta: f32,
}

impl ObjectTracker {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            tracks: Vec::new(),
            iou_threshold: 0.30,
            max_missed: 15,
            stationary_delta: 0.015,
        }
    }

    /// Updates active tracks with new frame detections and returns tracked boxes
    /// along with `newly_active` detections that are moving (not stationary).
    pub fn update(&mut self, detections: Vec<BoundingBox>) -> (Vec<BoundingBox>, Vec<BoundingBox>) {
        let mut matched_tracks = vec![false; self.tracks.len()];
        let mut out_all = Vec::with_capacity(detections.len());
        let mut moving_alerts = Vec::new();

        for mut det in detections {
            let mut best_idx = None;
            let mut best_iou = self.iou_threshold;

            for (idx, tr) in self.tracks.iter().enumerate() {
                if matched_tracks[idx] || tr.bbox.label != det.label {
                    continue;
                }
                let score = iou(&tr.bbox, &det);
                if score > best_iou {
                    best_iou = score;
                    best_idx = Some(idx);
                }
            }

            if let Some(idx) = best_idx {
                matched_tracks[idx] = true;
                let tr = &mut self.tracks[idx];
                let moved = (tr.bbox.x - det.x).abs() > self.stationary_delta
                    || (tr.bbox.y - det.y).abs() > self.stationary_delta;
                if moved {
                    tr.stationary_frames = 0;
                } else {
                    tr.stationary_frames += 1;
                }
                det.track_id = Some(tr.id);
                tr.bbox = det.clone();
                tr.missed_frames = 0;
                tr.hits += 1;

                if tr.stationary_frames < 5 {
                    moving_alerts.push(det.clone());
                }
                out_all.push(det);
            } else {
                let id = self.next_id;
                self.next_id += 1;
                det.track_id = Some(id);
                self.tracks.push(TrackState {
                    id,
                    bbox: det.clone(),
                    missed_frames: 0,
                    hits: 1,
                    stationary_frames: 0,
                });
                moving_alerts.push(det.clone());
                out_all.push(det);
            }
        }

        // Age unmatched tracks
        for (idx, tr) in self.tracks.iter_mut().enumerate() {
            if idx < matched_tracks.len() && !matched_tracks[idx] {
                tr.missed_frames += 1;
            }
        }
        self.tracks.retain(|tr| tr.missed_frames <= self.max_missed);

        (out_all, moving_alerts)
    }
}

impl Default for ObjectTracker {
    fn default() -> Self {
        Self::new()
    }
}

pub fn iou(a: &BoundingBox, b: &BoundingBox) -> f32 {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.w).min(b.x + b.w);
    let y2 = (a.y + a.h).min(b.y + b.h);
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    if inter <= 0.0 {
        return 0.0;
    }
    let area_a = a.w.max(0.0) * a.h.max(0.0);
    let area_b = b.w.max(0.0) * b.h.max(0.0);
    inter / (area_a + area_b - inter + f32::EPSILON)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_stationary_parked_car_after_five_frames() {
        let mut tracker = ObjectTracker::new();
        let parked = BoundingBox {
            x: 0.2,
            y: 0.3,
            w: 0.25,
            h: 0.2,
            label: "vehicle".into(),
            confidence: 0.92,
            track_id: None,
        };

        let mut last_alerts = Vec::new();
        for _ in 0..8 {
            let (all, alerts) = tracker.update(vec![parked.clone()]);
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].track_id, Some(1));
            last_alerts = alerts;
        }
        assert!(last_alerts.is_empty(), "stationary vehicle should stop alerting");
    }
}
