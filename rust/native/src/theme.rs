//! Authentic Discord dark theme palette, Visuals configuration, and reusable UI accents.

use crate::model::PresenceStatus;
use eframe::egui::{self, Color32};

pub const BG_RAIL: Color32 = Color32::from_rgb(30, 31, 34);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(43, 45, 49);
pub const BG_CHAT: Color32 = Color32::from_rgb(49, 51, 56);
pub const BG_INPUT: Color32 = Color32::from_rgb(56, 58, 64);
pub const BG_HOVER: Color32 = Color32::from_rgb(46, 48, 53);
pub const BG_SELECTED: Color32 = Color32::from_rgb(64, 66, 73);
pub const BG_EMBED: Color32 = Color32::from_rgb(43, 45, 49);
pub const BG_CODE: Color32 = Color32::from_rgb(30, 31, 34);

pub const BLURPLE: Color32 = Color32::from_rgb(88, 101, 242);
pub const BLURPLE_SOFT: Color32 = Color32::from_rgba_premultiplied(17, 19, 46, 48);
pub const LINK_BLUE: Color32 = Color32::from_rgb(0, 168, 252);
pub const SNIPE_RED: Color32 = Color32::from_rgb(242, 63, 66);
pub const SNIPE_RED_BG: Color32 = Color32::from_rgba_premultiplied(25, 6, 7, 26);
pub const GHOST_ORANGE: Color32 = Color32::from_rgb(240, 178, 50);
pub const GHOST_ORANGE_BG: Color32 = Color32::from_rgba_premultiplied(30, 22, 6, 32);
pub const MENTION_BG: Color32 = Color32::from_rgba_premultiplied(24, 18, 5, 26);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(242, 243, 245);
pub const TEXT_NORMAL: Color32 = Color32::from_rgb(219, 222, 225);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(148, 155, 164);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(114, 118, 125);

/// Discord mention pill: #c9cdfb on blurple at 30%.
pub const MENTION_TEXT: Color32 = Color32::from_rgb(201, 205, 251);
pub const MENTION_PILL_BG: Color32 = Color32::from_rgb(60, 66, 112);
/// Chromium's dark-theme selection blue, as seen in Discord.
pub const TEXT_SELECTION: Color32 = Color32::from_rgb(38, 79, 120);
pub const BOOST_PINK: Color32 = Color32::from_rgb(255, 115, 250);
pub const ONLINE: Color32 = Color32::from_rgb(35, 165, 89);
pub const IDLE: Color32 = Color32::from_rgb(240, 178, 50);
pub const DND: Color32 = Color32::from_rgb(242, 63, 66);
pub const OFFLINE: Color32 = Color32::from_rgb(128, 132, 142);

/// Apply the Discord dark theme visuals and scale to the egui context.
/// Adds the Phosphor (fill) icon font used for Discord-style icons.
/// Discord-style text selection (blue highlight, white text) for chat and the composer.
/// Scoped to a Ui so selected buttons elsewhere keep the grey selection fill.
pub fn text_selection_visuals(ui: &mut egui::Ui) {
    let v = ui.visuals_mut();
    v.selection.bg_fill = TEXT_SELECTION;
    v.selection.stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
}

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Fill);
    // Windows fallbacks so fancy-Unicode names (math letters, symbols, CJK, Indic, syllabics,
    // historic scripts) render instead of boxes. (file, collection index)
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let fallbacks = [
        ("segoeui.ttf", 0),
        ("seguisym.ttf", 0),
        ("cambria.ttc", 1), // Cambria Math: 𝓜𝓪𝓽𝓱 alphanumerics
        ("seguihis.ttf", 0),
        ("gadugi.ttf", 0),
        ("ebrima.ttf", 0),
        ("Nirmala.ttc", 0),
        ("LeelawUI.ttf", 0),
        ("mmrtext.ttf", 0),
        ("malgun.ttf", 0),
        ("YuGothR.ttc", 0),
        ("msyh.ttc", 0),
    ];
    for (file, index) in fallbacks {
        let path = std::path::Path::new(&windir).join("Fonts").join(file);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mut data = egui::FontData::from_owned(bytes);
        data.index = index;
        fonts
            .font_data
            .insert(file.to_owned(), std::sync::Arc::new(data));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push(file.to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

pub fn apply_discord_theme(ctx: &egui::Context, scale: f32) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_CHAT;
    visuals.window_fill = BG_SIDEBAR;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.faint_bg_color = BG_HOVER;
    visuals.override_text_color = Some(TEXT_NORMAL);
    visuals.hyperlink_color = LINK_BLUE;
    visuals.selection.bg_fill = BG_SELECTED;
    visuals.selection.stroke = egui::Stroke::new(1.0, BLURPLE);
    visuals.window_corner_radius = egui::CornerRadius::same(8);
    visuals.menu_corner_radius = egui::CornerRadius::same(4);
    visuals.window_stroke = egui::Stroke::new(1.0, BG_RAIL);
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(4);
        widget.bg_stroke = egui::Stroke::new(1.0, BG_RAIL);
        widget.fg_stroke = egui::Stroke::new(1.0, TEXT_NORMAL);
        widget.expansion = 0.0;
    }
    visuals.widgets.noninteractive.bg_fill = BG_CHAT;
    visuals.widgets.noninteractive.weak_bg_fill = BG_CHAT;
    visuals.widgets.inactive.bg_fill = BG_INPUT;
    visuals.widgets.inactive.weak_bg_fill = BG_INPUT;
    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
    visuals.widgets.hovered.fg_stroke.color = TEXT_PRIMARY;
    visuals.widgets.active.bg_fill = BG_SELECTED;
    visuals.widgets.active.weak_bg_fill = BG_SELECTED;
    visuals.widgets.active.bg_stroke.color = BLURPLE;
    visuals.widgets.open = visuals.widgets.active;
    ctx.set_visuals(visuals);
    // Presses up to 10 px off a widget still hit it (egui snaps to the nearest one), so a
    // slightly-off drag on a message still starts a text selection.
    ctx.all_styles_mut(|style| style.interaction.interact_radius = 10.0);
    ctx.set_pixels_per_point(if scale.is_finite() {
        scale.clamp(0.8, 2.0)
    } else {
        1.0
    });
}

pub fn presence_color(status: PresenceStatus) -> Color32 {
    match status {
        PresenceStatus::Online => ONLINE,
        PresenceStatus::Idle => IDLE,
        PresenceStatus::Dnd => DND,
        PresenceStatus::Offline => OFFLINE,
    }
}

/// Paint a small presence status indicator circle with a dark cutout border.
pub fn paint_status_dot(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    status: PresenceStatus,
    border_bg: Color32,
) {
    painter.circle_filled(center, radius + 1.5, border_bg);
    painter.circle_filled(center, radius, presence_color(status));
    match status {
        PresenceStatus::Idle => {
            painter.circle_filled(
                center + egui::vec2(-radius * 0.35, -radius * 0.35),
                radius * 0.8,
                border_bg,
            );
        }
        PresenceStatus::Dnd => {
            painter.line_segment(
                [
                    center - egui::vec2(radius * 0.55, 0.0),
                    center + egui::vec2(radius * 0.55, 0.0),
                ],
                egui::Stroke::new(radius * 0.35, border_bg),
            );
        }
        PresenceStatus::Offline => {
            painter.circle_filled(center, radius * 0.55, border_bg);
        }
        PresenceStatus::Online => {}
    }
}

/// Paint a red unread mention count pill (e.g. `3`).
pub fn draw_mention_badge(ui: &mut egui::Ui, count: u32) {
    if count == 0 {
        return;
    }
    let text = if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    };
    let galley =
        ui.painter()
            .layout_no_wrap(text, egui::FontId::proportional(11.0), Color32::WHITE);
    let size = egui::vec2((galley.size().x + 10.0).max(16.0), 16.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(rect, 8, SNIPE_RED);
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, Color32::WHITE);
}

/// Draw a horizontal date divider (`─── November 29, 2026 ───`).
pub fn draw_date_divider(ui: &mut egui::Ui, label: &str) {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(12.0),
        TEXT_MUTED,
    );
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), galley.size().y + 16.0),
        egui::Sense::hover(),
    );
    let center = rect.center();
    let half_label = galley.size().x * 0.5;
    let stroke = egui::Stroke::new(1.0, BG_SELECTED);
    if half_label + 8.0 < rect.width() * 0.5 {
        ui.painter().line_segment(
            [
                egui::pos2(rect.left(), center.y),
                egui::pos2(center.x - half_label - 8.0, center.y),
            ],
            stroke,
        );
        ui.painter().line_segment(
            [
                egui::pos2(center.x + half_label + 8.0, center.y),
                egui::pos2(rect.right(), center.y),
            ],
            stroke,
        );
    }
    ui.painter()
        .galley(center - galley.size() * 0.5, galley, TEXT_MUTED);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_visuals_and_scale_are_applied() {
        let ctx = egui::Context::default();
        for (requested, expected) in [(0.1, 0.8), (1.25, 1.25), (4.0, 2.0), (f32::NAN, 1.0)] {
            apply_discord_theme(&ctx, requested);
            let _ = ctx.run(egui::RawInput::default(), |_| {});
            assert_eq!(ctx.pixels_per_point(), expected);
        }
        let style = ctx.style();
        let visuals = &style.visuals;
        assert!(visuals.dark_mode);
        assert_eq!(visuals.panel_fill, BG_CHAT);
        assert_eq!(visuals.window_fill, BG_SIDEBAR);
        assert_eq!(visuals.extreme_bg_color, BG_INPUT);
        assert_eq!(visuals.faint_bg_color, BG_HOVER);
        assert_eq!(visuals.selection.bg_fill, BG_SELECTED);
        assert_eq!(visuals.selection.stroke.color, BLURPLE);
        assert_eq!(visuals.widgets.hovered.bg_fill, BG_HOVER);
        assert_eq!(visuals.widgets.active.bg_fill, BG_SELECTED);
    }

    #[test]
    fn accents_paint_badge_divider_and_presence_details() {
        let ctx = egui::Context::default();
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let cursor = ui.cursor();
                draw_mention_badge(ui, 0);
                assert_eq!(ui.cursor(), cursor);
                draw_mention_badge(ui, 123);
                draw_date_divider(ui, "November 29, 2026");
                for (index, status) in [
                    PresenceStatus::Online,
                    PresenceStatus::Idle,
                    PresenceStatus::Dnd,
                    PresenceStatus::Offline,
                ]
                .into_iter()
                .enumerate()
                {
                    paint_status_dot(
                        ui.painter(),
                        egui::pos2(20.0 + index as f32 * 20.0, 100.0),
                        5.0,
                        status,
                        BG_CHAT,
                    );
                }
            });
        });
        let shapes: Vec<_> = output.shapes.iter().map(|shape| &shape.shape).collect();
        assert!(shapes
            .iter()
            .any(|shape| matches!(shape, egui::Shape::Rect(rect) if rect.fill == SNIPE_RED)));
        assert!(shapes
            .iter()
            .any(|shape| matches!(shape, egui::Shape::Text(text) if text.galley.text() == "99+")));
        assert!(shapes.iter().any(|shape| matches!(shape, egui::Shape::Text(text) if text.galley.text() == "November 29, 2026")));
        assert_eq!(
            shapes
                .iter()
                .filter(|shape| matches!(shape, egui::Shape::LineSegment { .. }))
                .count(),
            3
        );
        for color in [ONLINE, IDLE, DND, OFFLINE] {
            assert!(shapes
                .iter()
                .any(|shape| matches!(shape, egui::Shape::Circle(circle) if circle.fill == color)));
        }
    }
}
