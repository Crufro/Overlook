use egui::{Button, Color32, CornerRadius, CursorIcon, Response, RichText, Stroke, StrokeKind, Ui, Vec2};

pub const BG_CANVAS: Color32 = Color32::from_rgb(12, 12, 14);
pub const BG_PANEL: Color32 = Color32::from_rgb(19, 19, 22);
pub const BG_CARD: Color32 = Color32::from_rgb(27, 27, 31);
pub const BG_INPUT: Color32 = Color32::from_rgb(15, 15, 18);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(41, 41, 47);
pub const BORDER_INPUT: Color32 = Color32::from_rgb(58, 58, 68);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 236, 240);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(156, 156, 166);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(104, 104, 114);
pub const ACCENT: Color32 = Color32::from_rgb(228, 228, 234);
pub const ACCENT_BRIGHT: Color32 = Color32::from_rgb(125, 170, 220);
pub const STATUS_OK: Color32 = Color32::from_rgb(52, 211, 153);
pub const WARN_AMBER: Color32 = Color32::from_rgb(234, 179, 8);
pub const ERR_ROSE: Color32 = Color32::from_rgb(239, 68, 68);

/// Paints a smooth, subtle light hover sheen + crisp highlight rim over any button response.
pub fn paint_hover_sheen(ui: &Ui, resp: &Response, radius: f32, light_surface: bool) {
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("hover_sheen"), resp.hovered(), 0.11);
    if t > 0.005 {
        let painter = ui.painter();
        let fill_alpha = if light_surface {
            (t * 42.0).round() as u8
        } else {
            (t * 20.0).round() as u8
        };
        let rim_alpha = if light_surface {
            (t * 65.0).round() as u8
        } else {
            (t * 52.0).round() as u8
        };
        painter.rect_filled(
            resp.rect,
            radius,
            Color32::from_rgba_unmultiplied(255, 255, 255, fill_alpha),
        );
        painter.rect_stroke(
            resp.rect,
            radius,
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, rim_alpha)),
            StrokeKind::Inside,
        );
    }
}

/// 1. Primary Commit / Create Action (high-contrast neutral-light fill)
pub fn btn_primary(ui: &mut Ui, label: &str, min_size: Option<Vec2>) -> Response {
    let b = Button::new(RichText::new(label).size(12.5).strong().color(BG_CANVAS))
        .fill(ACCENT)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6));
    let resp = match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    };
    paint_hover_sheen(ui, &resp, 6.0, true);
    resp
}

/// 2. Secondary Utility / Navigation / Open-Window Action
pub fn btn_action(ui: &mut Ui, label: &str, min_size: Option<Vec2>) -> Response {
    let b = Button::new(RichText::new(label).size(12.0).color(TEXT_PRIMARY))
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(6));
    let resp = match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    };
    paint_hover_sheen(ui, &resp, 6.0, false);
    resp
}

/// 2b. External Window / Launch Action (subtle steel-blue text dash)
pub fn btn_launch(ui: &mut Ui, label: &str) -> Response {
    let resp = ui.add(
        Button::new(RichText::new(label).size(12.0).color(ACCENT_BRIGHT))
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
            .corner_radius(CornerRadius::same(6)),
    );
    paint_hover_sheen(ui, &resp, 6.0, false);
    resp
}

/// 3. Stateful Toggle / Tab / Segmented Control Pill
pub fn btn_toggle(
    ui: &mut Ui,
    label: &str,
    active: bool,
    accent: Option<Color32>,
    min_size: Option<Vec2>,
) -> Response {
    let (fill, stroke, text_col) = if active {
        match accent {
            Some(c) => (
                c.linear_multiply(0.14),
                Stroke::new(1.0_f32, c.linear_multiply(0.55)),
                c,
            ),
            None => (BG_CARD, Stroke::new(1.0_f32, BORDER_INPUT), TEXT_PRIMARY),
        }
    } else {
        (Color32::TRANSPARENT, Stroke::new(1.0_f32, BORDER_SUBTLE), TEXT_SECONDARY)
    };
    let b = Button::new(RichText::new(label).size(12.0).color(text_col))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6));
    let resp = match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    };
    paint_hover_sheen(ui, &resp, 6.0, false);
    resp
}

/// 3b. Compact borderless tab / segmented item (inside a segmented well or header nav)
pub fn btn_segment(ui: &mut Ui, label: &str, active: bool) -> Response {
    let resp = ui.add(
        Button::new(RichText::new(label).size(12.0).color(if active {
            TEXT_PRIMARY
        } else {
            TEXT_MUTED
        }))
        .fill(if active { BG_CARD } else { Color32::TRANSPARENT })
        .stroke(if active {
            Stroke::new(1.0_f32, BORDER_SUBTLE)
        } else {
            Stroke::NONE
        })
        .corner_radius(CornerRadius::same(5)),
    );
    paint_hover_sheen(ui, &resp, 5.0, false);
    resp
}

/// 4. Destructive Action (`solid = false` for initial trigger, `solid = true` for confirmation)
pub fn btn_danger(ui: &mut Ui, label: &str, solid: bool, min_size: Option<Vec2>) -> Response {
    let (fill, stroke, text_col) = if solid {
        (ERR_ROSE, Stroke::NONE, Color32::WHITE)
    } else {
        (
            Color32::from_rgba_unmultiplied(239, 68, 68, 18),
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(239, 68, 68, 70)),
            ERR_ROSE,
        )
    };
    let b = Button::new(RichText::new(label).size(12.0).color(text_col))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6));
    let resp = match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    };
    paint_hover_sheen(ui, &resp, 6.0, solid);
    resp
}
