use egui::{Button, Color32, CornerRadius, Response, RichText, Stroke, Ui, Vec2};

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

/// 1. Primary Commit / Create Action (high-contrast neutral-light fill)
pub fn btn_primary(ui: &mut Ui, label: &str, min_size: Option<Vec2>) -> Response {
    let b = Button::new(RichText::new(label).size(12.5).strong().color(BG_CANVAS))
        .fill(ACCENT)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6));
    match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    }
}

/// 2. Secondary Utility / Navigation / Open-Window Action
pub fn btn_action(ui: &mut Ui, label: &str, min_size: Option<Vec2>) -> Response {
    let b = Button::new(RichText::new(label).size(12.0).color(TEXT_PRIMARY))
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(6));
    match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    }
}

/// 2b. External Window / Launch Action (subtle steel-blue text dash)
pub fn btn_launch(ui: &mut Ui, label: &str) -> Response {
    ui.add(
        Button::new(RichText::new(label).size(12.0).color(ACCENT_BRIGHT))
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_INPUT))
            .corner_radius(CornerRadius::same(6)),
    )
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
    match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    }
}

/// 3b. Compact borderless tab / segmented item (inside a segmented well or header nav)
pub fn btn_segment(ui: &mut Ui, label: &str, active: bool) -> Response {
    ui.add(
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
    )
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
    match min_size {
        Some(sz) => ui.add_sized(sz, b),
        None => ui.add(b),
    }
}
