use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle, Visuals};

pub const BG: Color32 = Color32::from_rgb(13, 16, 22);
pub const PANEL: Color32 = Color32::from_rgb(20, 25, 34);
pub const CARD: Color32 = Color32::from_rgb(29, 36, 48);
pub const RAISED: Color32 = Color32::from_rgb(38, 47, 62);
pub const TEXT: Color32 = Color32::from_rgb(226, 231, 238);
pub const MUTED: Color32 = Color32::from_rgb(140, 151, 168);
pub const ACCENT: Color32 = Color32::from_rgb(240, 160, 48);
pub const ACCENT_DIM: Color32 = Color32::from_rgb(120, 80, 24);
pub const GOOD: Color32 = Color32::from_rgb(92, 196, 120);
pub const BAD: Color32 = Color32::from_rgb(230, 92, 86);
pub const BLUE: Color32 = Color32::from_rgb(86, 156, 240);

pub fn apply(ctx: &egui::Context) {
    let mut style = (*ctx.global_style()).clone();
    let mut v = Visuals::dark();
    v.panel_fill = PANEL;
    v.window_fill = PANEL;
    v.extreme_bg_color = BG;
    v.faint_bg_color = CARD;
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT_DIM;
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.window_corner_radius = CornerRadius::same(10);
    v.text_cursor.blink = false;
    v.window_stroke = Stroke::new(1.0, RAISED);
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        w.corner_radius = CornerRadius::same(6);
    }
    v.widgets.inactive.weak_bg_fill = CARD;
    v.widgets.inactive.bg_fill = CARD;
    v.widgets.hovered.weak_bg_fill = RAISED;
    v.widgets.hovered.bg_fill = RAISED;
    v.widgets.active.weak_bg_fill = ACCENT_DIM;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD);
    style.visuals = v;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size.y = 26.0;
    style.text_styles = [
        (
            TextStyle::Small,
            FontId::new(11.5, FontFamily::Proportional),
        ),
        (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
        (
            TextStyle::Button,
            FontId::new(14.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Heading,
            FontId::new(22.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(13.0, FontFamily::Monospace),
        ),
    ]
    .into();
    ctx.set_global_style(style);
}
