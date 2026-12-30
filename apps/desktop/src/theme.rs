//! Colours and faces for what the window draws itself: menus, messages and the
//! file list. The pages bring their own style sheet.
use kurouter_core::ui_tokens::{self, Rgb};
use egui::{Color32, Stroke, Vec2};

const fn rgb(c: Rgb) -> Color32 {
    Color32::from_rgb(c.r, c.g, c.b)
}

pub const BG_APP: Color32 = rgb(ui_tokens::BG_APP);
pub const BG_SECTION: Color32 = rgb(ui_tokens::BG_SECTION);
pub const TEXT_HEADING: Color32 = rgb(ui_tokens::TEXT_HEADING);
pub const BG_CARD: Color32 = rgb(ui_tokens::BG_CARD);
pub const BG_INPUT: Color32 = rgb(ui_tokens::BG_INPUT);
pub const BORDER_SUBTLE: Color32 = rgb(ui_tokens::BORDER_SUBTLE);
pub const BORDER_CARD: Color32 = rgb(ui_tokens::BORDER_CARD);
pub const BORDER_CONTROL: Color32 = rgb(ui_tokens::BORDER_CONTROL);
pub const BORDER_HOVER: Color32 = rgb(ui_tokens::BORDER_HOVER);
pub const TEXT_PRIMARY: Color32 = rgb(ui_tokens::TEXT_PRIMARY);
pub const TEXT_MUTED: Color32 = rgb(ui_tokens::TEXT_MUTED);
pub const PRIMARY: Color32 = rgb(ui_tokens::PRIMARY);
pub const PRIMARY_BG: Color32 = rgb(ui_tokens::PRIMARY_BG);
pub const SELECTION_BG: Color32 = rgb(ui_tokens::SELECTION_BG);

pub const FACE: &[u8] = include_bytes!("../../../assets/ui-font.ttf");
pub const BOLD_FACE: &[u8] = include_bytes!("../../../assets/ui-bold.otf");

pub fn bold_family() -> egui::FontFamily {
    egui::FontFamily::Name("ui-bold".into())
}

pub fn bold_font(size: f32) -> egui::FontId {
    egui::FontId::new(size, bold_family())
}

pub fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::light();
    // No override_text_color: it would also paint hint text and selected rows in
    // body color. Labels use the non-interactive text color instead.
    visuals.weak_text_color = Some(TEXT_MUTED);
    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.faint_bg_color = BG_APP;
    visuals.window_corner_radius = 10.into();
    visuals.menu_corner_radius = 8.into();
    visuals.window_shadow = egui::Shadow::NONE;
    visuals.popup_shadow = egui::Shadow::NONE;
    visuals.window_stroke = Stroke::new(1.0, BORDER_CARD);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
    ] {
        widget.corner_radius = 6.into();
        widget.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
        widget.bg_fill = BG_CARD;
        widget.weak_bg_fill = BG_CARD;
        widget.bg_stroke = Stroke::new(1.0, BORDER_CONTROL);
    }
    visuals.widgets.hovered.bg_fill = BG_SECTION;
    visuals.widgets.hovered.weak_bg_fill = BG_SECTION;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
    visuals.widgets.active.bg_fill = PRIMARY_BG;
    visuals.widgets.active.weak_bg_fill = PRIMARY_BG;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, PRIMARY);
    visuals.widgets.open.corner_radius = 6.into();
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, PRIMARY);
    visuals.widgets.open.bg_fill = PRIMARY_BG;
    visuals.widgets.open.weak_bg_fill = PRIMARY_BG;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, PRIMARY);
    visuals.selection.bg_fill = SELECTION_BG;
    visuals.selection.stroke = Stroke::new(1.0, PRIMARY);
    visuals.hyperlink_color = PRIMARY;
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.animation_time = 0.0;
        style.spacing.item_spacing = Vec2::new(10.0, 6.0);
        style.spacing.button_padding = Vec2::new(10.0, 6.0);
        style.spacing.interact_size.y = 30.0;
        for (text, size) in [
            (egui::TextStyle::Heading, 20.0),
            (egui::TextStyle::Body, 15.0),
            (egui::TextStyle::Button, 14.5),
            (egui::TextStyle::Small, 12.5),
            (egui::TextStyle::Monospace, 13.5),
        ] {
            let family = if text == egui::TextStyle::Monospace {
                egui::FontFamily::Monospace
            } else {
                egui::FontFamily::Proportional
            };
            style
                .text_styles
                .insert(text, egui::FontId::new(size, family));
        }
    });
}
