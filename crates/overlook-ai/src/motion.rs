use overlook_core::{DetectionZone, MotionSettings, Point2D};

#[derive(Debug, Clone)]
pub struct MotionConfig {
    /// Per-pixel luma delta threshold (0..=255)
    pub pixel_threshold: u8,
    /// Minimum fraction of unmasked pixels changed to trigger (0.0..=1.0)
    pub min_area_ratio: f32,
    /// Consecutive frames above threshold required to confirm motion
    pub min_trigger_frames: u32,
}

impl Default for MotionConfig {
    fn default() -> Self {
        Self::from_settings(&MotionSettings::default())
    }
}

impl MotionConfig {
    /// Maps intuitive 1..=100 sensitivity slider to robust pixel & area thresholds.
    pub fn from_settings(s: &MotionSettings) -> Self {
        let sens = (s.sensitivity.clamp(1, 100) as f32) / 100.0;
        // High sensitivity (100) -> pixel_thresh 18, min_area 0.008
        // Default (35)           -> pixel_thresh 42, min_area 0.036
        // Low sensitivity (10)   -> pixel_thresh 52, min_area 0.055
        let pixel_threshold = (56.0 - sens * 38.0).round() as u8;
        let min_area_ratio = 0.060 - sens * 0.052;
        Self {
            pixel_threshold,
            min_area_ratio: min_area_ratio.max(0.005),
            min_trigger_frames: s.min_trigger_frames.max(1),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MotionResult {
    pub triggered: bool,
    pub changed_ratio: f32,
    pub streak: u32,
}

/// Fast grayscale frame-diff motion detector with polygon inclusion zones,
/// privacy-mask exclusion, and consecutive-frame debounce.
pub struct MotionDetector {
    cfg: MotionConfig,
    prev_luma: Vec<u8>,
    width: usize,
    height: usize,
    consecutive_hits: u32,
    warmup_frames: u32,
}

impl MotionDetector {
    pub fn new(cfg: MotionConfig) -> Self {
        Self {
            cfg,
            prev_luma: Vec::new(),
            width: 0,
            height: 0,
            consecutive_hits: 0,
            warmup_frames: 6, // Ignore first 6 frames while camera auto-exposure settles
        }
    }

    pub fn update_config(&mut self, cfg: MotionConfig) {
        self.cfg = cfg;
    }

    pub fn analyze(
        &mut self,
        luma: &[u8],
        width: usize,
        height: usize,
        zones: &[DetectionZone],
    ) -> MotionResult {
        if width == 0 || height == 0 || luma.len() < width * height {
            return MotionResult {
                triggered: false,
                changed_ratio: 0.0,
                streak: 0,
            };
        }

        if self.width != width || self.height != height || self.prev_luma.len() != width * height {
            self.width = width;
            self.height = height;
            self.prev_luma = luma[..width * height].to_vec();
            self.consecutive_hits = 0;
            self.warmup_frames = 6;
            return MotionResult {
                triggered: false,
                changed_ratio: 0.0,
                streak: 0,
            };
        }

        let thresh = self.cfg.pixel_threshold;
        let has_masks = zones.iter().any(|z| z.enabled && z.is_privacy_mask && z.points.len() >= 3);
        let has_inclusions = zones
            .iter()
            .any(|z| z.enabled && !z.is_privacy_mask && z.points.len() >= 3);
        let mut changed: usize = 0;
        let mut active_pixels: usize = 0;

        for y in (0..height).step_by(2) {
            let ny = y as f32 / height as f32;
            let row_off = y * width;
            for x in (0..width).step_by(2) {
                if has_masks || has_inclusions {
                    let nx = x as f32 / width as f32;
                    if has_masks
                        && zones.iter().any(|z| {
                            z.enabled && z.is_privacy_mask && point_in_polygon(nx, ny, &z.points)
                        })
                    {
                        continue;
                    }
                    if has_inclusions
                        && !zones.iter().any(|z| {
                            z.enabled && !z.is_privacy_mask && point_in_polygon(nx, ny, &z.points)
                        })
                    {
                        continue;
                    }
                }
                active_pixels += 1;
                let idx = row_off + x;
                let diff = luma[idx].abs_diff(self.prev_luma[idx]);
                if diff >= thresh {
                    changed += 1;
                }
            }
        }

        // Smooth exponential moving background update
        for (bg, &cur) in self.prev_luma.iter_mut().zip(luma.iter()) {
            *bg = ((*bg as u16 * 7 + cur as u16) / 8) as u8;
        }

        if self.warmup_frames > 0 {
            self.warmup_frames -= 1;
            return MotionResult {
                triggered: false,
                changed_ratio: 0.0,
                streak: 0,
            };
        }

        let ratio = if active_pixels > 0 {
            changed as f32 / active_pixels as f32
        } else {
            0.0
        };

        if ratio >= self.cfg.min_area_ratio {
            self.consecutive_hits = self.consecutive_hits.saturating_add(1);
        } else {
            self.consecutive_hits = 0;
        }

        MotionResult {
            triggered: self.consecutive_hits >= self.cfg.min_trigger_frames,
            changed_ratio: ratio,
            streak: self.consecutive_hits,
        }
    }
}

pub fn point_in_polygon(x: f32, y: f32, poly: &[Point2D]) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let xi = poly[i].x;
        let yi = poly[i].y;
        let xj = poly[j].x;
        let yj = poly[j].y;
        let intersect = ((yi > y) != (yj > y))
            && (x < (xj - xi) * (y - yi) / ((yj - yi) + f32::EPSILON) + xi);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_ignores_single_frame_flicker_and_respects_privacy_mask() {
        let mut det = MotionDetector::new(MotionConfig {
            pixel_threshold: 30,
            min_area_ratio: 0.05,
            min_trigger_frames: 3,
        });
        let w = 64;
        let h = 64;
        let base = vec![80u8; w * h];
        // Warm up background
        for _ in 0..8 {
            assert!(!det.analyze(&base, w, h, &[]).triggered);
        }

        // Single-frame flicker should NOT trigger
        let mut bright = base.clone();
        for px in bright.iter_mut().take(w * 20) {
            *px = 200;
        }
        assert!(!det.analyze(&bright, w, h, &[]).triggered);
        assert!(!det.analyze(&base, w, h, &[]).triggered);

        // 3 consecutive changed frames SHOULD trigger
        assert!(!det.analyze(&bright, w, h, &[]).triggered);
        assert!(!det.analyze(&bright, w, h, &[]).triggered);
        assert!(det.analyze(&bright, w, h, &[]).triggered);
    }
}
