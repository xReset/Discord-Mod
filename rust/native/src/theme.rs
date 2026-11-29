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
pub const BLURPLE_SOFT: Color32 = Color32::from_rgba_premultiplied(88, 101, 242, 48);
pub const LINK_BLUE: Color32 = Color32::from_rgb(0, 168, 252);
pub const SNIPE_RED: Color32 = Color32::from_rgb(242, 63, 66);
pub const SNIPE_RED_BG: Color32 = Color32::from_rgba_premultiplied(242, 63, 66, 26);
pub const GHOST_ORANGE: Color32 = Color32::from_rgb(240, 178, 50);
pub const GHOST_ORANGE_BG: Color32 = Color32::from_rgba_premultiplied(240, 178, 50, 32);
pub const MENTION_BG: Color32 = Color32::from_rgba_premultiplied(240, 178, 50, 26);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(242, 243, 245);
pub const TEXT_NORMAL: Color32 = Color32::from_rgb(219, 222, 225);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(148, 155, 164);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(114, 118, 125);

pub const ONLINE: Color32 = Color32::from_rgb(35, 165, 89);
pub const IDLE: Color32 = Color32::from_rgb(240, 178, 50);
pub const DND: Color32 = Color32::from_rgb(242, 63, 66);
pub const OFFLINE: Color32 = Color32::from_rgb(128, 132, 142);

/// Apply the Discord dark theme visuals and scale to the egui context.
pub fn apply_discord_theme(ctx: &egui::Context, scale: f32) {
    ctx.set_visuals(egui::Visuals::dark());
    ctx.set_pixels_per_point(scale.clamp(0.8, 2.0));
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
}

/// Paint a red unread mention count pill (e.g. `3`).
pub fn draw_mention_badge(ui: &mut egui::Ui, count: u32) {
    if count == 0 {
        return;
    }
    let text = if count > 99 { "99+".to_string() } else { count.to_string() };
    ui.label(egui::RichText::new(text).color(SNIPE_RED).small().strong());
}

/// Draw a horizontal date divider (`─── November 29, 2026 ───`).
pub fn draw_date_divider(ui: &mut egui::Ui, label: &str) {
    ui.separator();
    ui.label(egui::RichText::new(label).color(TEXT_MUTED).small());
}
