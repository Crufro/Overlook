use chrono::{DateTime, Duration, Local, Utc};
use egui::{Color32, CornerRadius, Pos2, Rect, Response, RichText, Sense, Stroke, Ui, Vec2};
use overlook_core::{DetectionEvent, RecordingSegment};

use crate::ui_kit::{btn_action, btn_segment, btn_toggle, STATUS_OK};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineZoom {
    OneHour,
    SixHours,
    OneDay,
    SevenDays,
}

impl TimelineZoom {
    pub fn duration(self) -> Duration {
        match self {
            Self::OneHour => Duration::hours(1),
            Self::SixHours => Duration::hours(6),
            Self::OneDay => Duration::hours(24),
            Self::SevenDays => Duration::days(7),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OneHour => "1h",
            Self::SixHours => "6h",
            Self::OneDay => "24h",
            Self::SevenDays => "7d",
        }
    }
    pub fn zoom_in(self) -> Self {
        match self {
            Self::SevenDays => Self::OneDay,
            Self::OneDay => Self::SixHours,
            Self::SixHours | Self::OneHour => Self::OneHour,
        }
    }

    pub fn zoom_out(self) -> Self {
        match self {
            Self::OneHour => Self::SixHours,
            Self::SixHours => Self::OneDay,
            Self::OneDay | Self::SevenDays => Self::SevenDays,
        }
    }
}

pub struct TimelineResult {
    pub clicked_segment: Option<RecordingSegment>,
    pub selected_event: Option<DetectionEvent>,
}

/// Interactive scrubbing timeline with event highlighting, mouse-wheel zoom,
/// prev/next event jump, hover crosshair tooltip, and per-camera focus filtering.
pub fn draw_timeline(
    ui: &mut Ui,
    zoom: &mut TimelineZoom,
    playhead: &mut DateTime<Utc>,
    segments: &[RecordingSegment],
    events: &[DetectionEvent],
    focus_camera: Option<(&str, &str)>,
) -> TimelineResult {
    let mut result = TimelineResult {
        clicked_segment: None,
        selected_event: None,
    };

    let filtered_segs: Vec<&RecordingSegment> = match focus_camera {
        Some((cam_id, _)) => segments.iter().filter(|s| s.camera_id == cam_id).collect(),
        None => segments.iter().collect(),
    };
    let filtered_events: Vec<&DetectionEvent> = match focus_camera {
        Some((cam_id, _)) => events.iter().filter(|e| e.camera_id == cam_id).collect(),
        None => events.iter().collect(),
    };

    let now = Utc::now();
    let span = zoom.duration();
    let start = now - span;
    let total_secs = span.num_seconds().max(1) as f64;

    // Find closest event near the current playhead for highlight pill
    let snap_window = Duration::seconds((total_secs * 0.015).max(10.0) as i64);
    let active_event = filtered_events
        .iter()
        .copied()
        .filter(|e| e.timestamp >= start && e.timestamp <= now)
        .min_by_key(|e| (e.timestamp - *playhead).num_seconds().abs())
        .filter(|e| (e.timestamp - *playhead).abs() <= snap_window);

    // Top control strip of timeline
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(
            RichText::new("TIMELINE")
                .size(10.5)
                .strong()
                .color(Color32::from_rgb(113, 113, 122)),
        );
        if let Some((_, cam_name)) = focus_camera {
            ui.label(
                RichText::new(format!("• {cam_name}"))
                    .size(11.0)
                    .color(Color32::from_rgb(125, 170, 220)),
            );
        }

        for z in [
            TimelineZoom::OneHour,
            TimelineZoom::SixHours,
            TimelineZoom::OneDay,
            TimelineZoom::SevenDays,
        ] {
            if btn_segment(ui, z.label(), *zoom == z).clicked() {
                *zoom = z;
            }
        }

        ui.separator();

        // Prev / Next event scrubbing buttons
        if btn_action(ui, "< Prev Event", None).clicked() {
            if let Some(prev) = filtered_events
                .iter()
                .copied()
                .filter(|e| e.timestamp < *playhead - Duration::seconds(1))
                .max_by_key(|e| e.timestamp)
            {
                *playhead = prev.timestamp;
                result.selected_event = Some(prev.clone());
            }
        }
        if btn_action(ui, "Next Event >", None).clicked() {
            if let Some(next) = filtered_events
                .iter()
                .copied()
                .filter(|e| e.timestamp > *playhead + Duration::seconds(1))
                .min_by_key(|e| e.timestamp)
            {
                *playhead = next.timestamp;
                result.selected_event = Some(next.clone());
            }
        }

        if let Some(ev) = active_event {
            let col = event_color(&ev.label);
            egui::Frame::new()
                .fill(col.linear_multiply(0.18))
                .stroke(Stroke::new(1.0_f32, col.linear_multiply(0.7)))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}  {}  {:.0}%",
                            ev.camera_id,
                            ev.label.to_uppercase(),
                            ev.confidence * 100.0
                        ))
                        .size(11.0)
                        .strong()
                        .color(col),
                    );
                });
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let is_live = (Utc::now() - *playhead).num_seconds().abs() <= 5;
            if btn_toggle(ui, "LIVE", is_live, Some(STATUS_OK), None).clicked() {
                *playhead = Utc::now();
            }

            let local_ph: DateTime<Local> = (*playhead).into();
            ui.label(
                RichText::new(local_ph.format("%Y-%m-%d  %H:%M:%S").to_string())
                    .monospace()
                    .size(11.5)
                    .color(Color32::from_rgb(212, 212, 216)),
            );
        });
    });

    ui.add_space(6.0);

    let desired = Vec2::new(ui.available_width(), 54.0);
    let (rect, response): (Rect, Response) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    let painter = ui.painter_at(rect);

    // Track surface (Neutral dark greyscale)
    painter.rect_filled(rect, 6.0, Color32::from_rgb(15, 15, 18));
    painter.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0_f32, Color32::from_rgb(41, 41, 47)),
        egui::StrokeKind::Inside,
    );

    // Time grid ticks & labels (generous bottom band so labels are never clipped)
    let tick_count = 8;
    let label_y = rect.bottom() - 15.0;
    for i in 0..=tick_count {
        let frac = i as f32 / tick_count as f32;
        let x = rect.left() + frac * rect.width();
        if i > 0 && i < tick_count {
            painter.line_segment(
                [Pos2::new(x, rect.top() + 2.0), Pos2::new(x, label_y - 2.0)],
                Stroke::new(1.0_f32, Color32::from_rgb(28, 28, 35)),
            );
        }
        let tick_time: DateTime<Local> =
            (start + Duration::seconds((total_secs * frac as f64) as i64)).into();
        let fmt = if matches!(zoom, TimelineZoom::SevenDays) {
            "%m/%d"
        } else {
            "%H:%M"
        };
        if i < tick_count {
            painter.text(
                Pos2::new(x + 5.0, label_y + 1.0),
                egui::Align2::LEFT_TOP,
                tick_time.format(fmt).to_string(),
                egui::FontId::monospace(10.0),
                Color32::from_rgb(130, 130, 142),
            );
        }
    }

    // Recorded segment bars
    let bar_top = rect.top() + 10.0;
    let bar_bottom = label_y - 6.0;
    for seg in &filtered_segs {
        let seg_end = seg
            .end_time
            .unwrap_or_else(|| seg.start_time + Duration::milliseconds(seg.duration_ms.max(5000)));
        if seg_end < start || seg.start_time > now {
            continue;
        }
        let x1 = time_to_x(seg.start_time.max(start), start, total_secs, rect);
        let x2 = time_to_x(seg_end.min(now), start, total_secs, rect).max(x1 + 3.0);
        let seg_rect = Rect::from_min_max(Pos2::new(x1, bar_top), Pos2::new(x2, bar_bottom));
        let color = if seg.tier == "cold" {
            Color32::from_rgba_unmultiplied(59, 130, 246, 175)
        } else {
            Color32::from_rgba_unmultiplied(16, 185, 129, 180)
        };
        painter.rect_filled(seg_rect, 2.0, color);
        if seg.locked {
            painter.line_segment(
                [Pos2::new(x1, bar_top), Pos2::new(x2, bar_top)],
                Stroke::new(2.0_f32, Color32::from_rgb(234, 179, 8)),
            );
        }
    }

    // Mouse-wheel semantic zoom directly over timeline track
    let hover_pos = response.hover_pos();
    if response.hovered() {
        let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll_y > 6.0 {
            *zoom = zoom.zoom_in();
        } else if scroll_y < -6.0 {
            *zoom = zoom.zoom_out();
        }
    }

    // Event highlights & pins (with glow halo for active/hovered event)
    let mut hovered_event: Option<&DetectionEvent> = None;

    for ev in &filtered_events {
        if ev.timestamp < start || ev.timestamp > now {
            continue;
        }
        let x = time_to_x(ev.timestamp, start, total_secs, rect);
        let color = event_color(&ev.label);
        let is_active = active_event.map(|a| a.id == ev.id).unwrap_or(false);
        let is_hovered = hover_pos.map(|p| (p.x - x).abs() <= 7.0).unwrap_or(false);
        if is_hovered {
            hovered_event = Some(*ev);
        }

        if is_active || is_hovered {
            let halo = Rect::from_min_max(
                Pos2::new((x - 6.0).max(rect.left()), rect.top() + 2.0),
                Pos2::new((x + 6.0).min(rect.right()), bar_bottom + 2.0),
            );
            painter.rect_filled(halo, 3.0, color.linear_multiply(0.28));
        }

        painter.line_segment(
            [Pos2::new(x, rect.top() + 3.0), Pos2::new(x, bar_bottom + 2.0)],
            Stroke::new(if is_active || is_hovered { 2.6_f32 } else { 1.8_f32 }, color),
        );
        painter.circle_filled(
            Pos2::new(x, rect.top() + 6.0),
            if is_active || is_hovered { 3.8 } else { 2.8 },
            color,
        );
    }

    // Hover crosshair & crisp floating tooltip
    if let Some(hp) = hover_pos {
        if rect.contains(hp) {
            painter.line_segment(
                [Pos2::new(hp.x, rect.top() + 1.0), Pos2::new(hp.x, label_y - 1.0)],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 90)),
            );
            let frac = ((hp.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
            let hover_time: DateTime<Local> =
                (start + Duration::seconds((total_secs * frac) as i64)).into();
            let tip = if let Some(ev) = hovered_event {
                format!(
                    "{}\n{} - {} ({:.0}%)",
                    hover_time.format("%H:%M:%S"),
                    ev.camera_id,
                    ev.label.to_uppercase(),
                    ev.confidence * 100.0
                )
            } else {
                hover_time.format("%Y-%m-%d %H:%M:%S").to_string()
            };
            response.clone().on_hover_text(tip);
        }
    }

    // Scrubbing interaction (smooth drag across events & cameras)
    if let Some(pointer) = response.interact_pointer_pos() {
        if response.clicked() || response.dragged() {
            let frac = ((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
            let target = start + Duration::seconds((total_secs * frac) as i64);
            *playhead = target;

            if let Some(ev) = hovered_event {
                result.selected_event = Some(ev.clone());
            }

            if response.clicked() {
                for seg in &filtered_segs {
                    let seg_end = seg.end_time.unwrap_or(now);
                    if target >= seg.start_time && target <= seg_end {
                        result.clicked_segment = Some((*seg).clone());
                        break;
                    }
                }
            }
        }
    }

    // Playhead
    let px = time_to_x((*playhead).clamp(start, now), start, total_secs, rect);
    painter.line_segment(
        [Pos2::new(px, rect.top() + 1.0), Pos2::new(px, rect.bottom() - 1.0)],
        Stroke::new(2.0_f32, Color32::WHITE),
    );
    painter.circle_filled(Pos2::new(px, rect.top() + 3.0), 3.0, Color32::WHITE);

    result
}

fn event_color(label: &str) -> Color32 {
    match label {
        "bookmark" => Color32::from_rgb(250, 204, 21),
        "person" => Color32::from_rgb(244, 63, 94),
        "vehicle" => Color32::from_rgb(245, 158, 11),
        "animal" => Color32::from_rgb(168, 85, 247),
        _ => Color32::from_rgb(56, 189, 248),
    }
}

fn time_to_x(t: DateTime<Utc>, start: DateTime<Utc>, total_secs: f64, rect: Rect) -> f32 {
    let dt = (t - start).num_milliseconds() as f64 / 1000.0;
    let frac = (dt / total_secs).clamp(0.0, 1.0) as f32;
    rect.left() + frac * rect.width()
}
