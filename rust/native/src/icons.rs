//! Discord-style icon buttons drawn with the Phosphor (fill) icon font.

use crate::theme;
use eframe::egui;
pub use egui_phosphor::fill as ph;

/// How an icon button is tinted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Muted grey, white on hover (header tools).
    Normal,
    /// Toggled on (e.g. member list shown): always white.
    Active,
    /// Red with a slash (muted mic, deafened).
    Slashed,
}

/// A 32x32 Discord icon button with hover plate and tooltip.
pub fn icon_button(ui: &mut egui::Ui, icon: &str, tone: Tone, tip: &str) -> egui::Response {
    icon_button_sized(ui, icon, tone, tip, 32.0, 20.0)
}

pub fn icon_button_sized(
    ui: &mut egui::Ui,
    icon: &str,
    tone: Tone,
    tip: &str,
    box_size: f32,
    icon_size: f32,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(box_size, box_size), egui::Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.painter().rect_filled(rect, 4.0, theme::BG_SELECTED);
    }
    let color = match tone {
        Tone::Slashed => theme::SNIPE_RED,
        Tone::Active => theme::TEXT_PRIMARY,
        Tone::Normal if hovered => theme::TEXT_NORMAL,
        Tone::Normal => theme::TEXT_MUTED,
    };
    paint_icon(ui.painter(), rect.center(), icon, icon_size, color);
    if tone == Tone::Slashed {
        paint_slash(
            ui.painter(),
            rect.shrink(box_size * 0.2),
            if hovered {
                theme::BG_SELECTED
            } else {
                theme::BG_RAIL
            },
        );
    }
    resp.on_hover_text(tip)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn paint_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    icon: &str,
    size: f32,
    color: egui::Color32,
) {
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        icon,
        egui::FontId::proportional(size),
        color,
    );
}

/// Discord's red diagonal slash over a muted/deafened icon; `bg` cuts a gap around it.
pub fn paint_slash(painter: &egui::Painter, rect: egui::Rect, bg: egui::Color32) {
    let a = rect.left_top();
    let b = rect.right_bottom();
    painter.line_segment([a, b], egui::Stroke::new(5.0, bg));
    painter.line_segment([a, b], egui::Stroke::new(2.2, theme::SNIPE_RED));
}

/// Channel kind icon as Discord shows it in the sidebar and header.
pub fn channel_icon(kind: crate::model::ChanKind) -> &'static str {
    use crate::model::ChanKind::*;
    match kind {
        Text => ph::HASH,
        Announcement => ph::MEGAPHONE,
        Voice => ph::SPEAKER_HIGH,
        Stage => ph::BROADCAST,
        Media => ph::IMAGES,
        Thread => ph::CHAT_TEXT,
        Forum => ph::CHATS_CIRCLE,
        Dm | GroupDm => ph::AT,
    }
}
