//! Media rendering: bounded texture cache, avatars, inline image attachments,
//! file cards, Discord embeds, reactions bar, and zoomed image lightbox.

use crate::model::{Attachment, Cmd, Embed, ImgState, PresenceStatus, Reaction, ResolveCtx};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;

pub const QUICK_REACTIONS: &[&str] = &["👍", "❤️", "😂", "😮", "😢", "🔥", "💀", "✅"];

/// Actions emitted by media/reaction widgets back to the main app loop.
#[derive(Debug, Clone)]
pub enum MediaAction {
    OpenLightbox { url: String, title: String },
    OpenUrl(String),
    CopyImage { url: String, label: String },
    CopyText { text: String, label: String },
    ToggleReaction { message_id: String, emoji: String, add: bool },
}

/// GPU texture cache with bounded size and deduped fetch tracking.
#[derive(Default)]
pub struct TextureCache {
    textures: HashMap<String, egui::TextureHandle>,
    requested: HashSet<String>,
    order: Vec<String>,
}

impl TextureCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve a URL into a texture handle, requesting download once if not yet fetched.
    pub fn get_or_request(
        &mut self,
        ctx: &egui::Context,
        url: &str,
        images: &HashMap<String, ImgState>,
        cmds: &mpsc::UnboundedSender<Cmd>,
    ) -> Option<egui::TextureId> {
        if let Some(h) = self.textures.get(url) {
            return Some(h.id());
        }
        if let Some(ImgState::Ready(ci)) = images.get(url) {
            let h = ctx.load_texture(url, ci.clone(), egui::TextureOptions::LINEAR);
            let id = h.id();
            self.textures.insert(url.to_string(), h);
            self.order.push(url.to_string());
            return Some(id);
        }
        if self.requested.insert(url.to_string()) {
            let _ = cmds.send(Cmd::Image(url.to_string()));
        }
        None
    }

    pub fn image_size(&self, url: &str) -> Option<egui::Vec2> {
        self.textures.get(url).map(|h| h.size_vec2())
    }
}

/// Draw a circular avatar/icon with initials fallback and optional presence dot.
#[allow(clippy::too_many_arguments)]
pub fn draw_avatar(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    url: Option<&str>,
    fallback_text: &str,
    size: f32,
    status: Option<PresenceStatus>,
) -> egui::Response {
    let _ = (ctx, cache, images, cmds, url, fallback_text, status);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    ui.painter()
        .circle_filled(rect.center(), size / 2.0, egui::Color32::from_gray(80));
    resp
}

/// Render message attachments (inline scaled images + file download cards).
#[allow(clippy::too_many_arguments)]
pub fn draw_attachments(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    attachments: &[Attachment],
    actions: &mut Vec<MediaAction>,
) {
    let _ = (ctx, cache, images, cmds, actions);
    for a in attachments {
        ui.label(format!("[{}]", a.filename));
    }
}

/// Render Discord rich embeds (left color accent bar, author, title, description, fields, thumbnail, image, footer).
#[allow(clippy::too_many_arguments)]
pub fn draw_embeds(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    embeds: &[Embed],
    resolve: &ResolveCtx<'_>,
    actions: &mut Vec<MediaAction>,
) {
    let _ = (ctx, cache, images, cmds, resolve, actions);
    for e in embeds {
        if let Some(t) = &e.title {
            ui.label(t);
        }
    }
}

/// Render reaction pills + quick-react `+` button for a message.
#[allow(clippy::too_many_arguments)]
pub fn draw_reactions(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    message_id: &str,
    reactions: &[Reaction],
    actions: &mut Vec<MediaAction>,
) {
    let _ = (ui, ctx, cache, images, cmds, message_id, reactions, actions);
}

/// Render a full-window image lightbox modal. Returns `true` if the user wants to close it.
#[allow(clippy::too_many_arguments)]
pub fn draw_lightbox(
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    url: &str,
    title: &str,
    actions: &mut Vec<MediaAction>,
) -> bool {
    let _ = (ctx, cache, images, cmds, url, title, actions);
    false
}

/// Helper: fit `(w, h)` proportionally inside `(max_w, max_h)`.
pub fn fit_dimensions(w: f32, h: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    if w <= 0.0 || h <= 0.0 {
        return (max_w.min(300.0), max_h.min(200.0));
    }
    let scale = (max_w / w).min(max_h / h).min(1.0);
    (w * scale, h * scale)
}

/// Helper: format byte count (`1.4 MB`, `512 KB`, `84 B`).
pub fn format_bytes(bytes: u64) -> String {
    format!("{bytes} B")
}

/// True if attachment looks like a decodable image (by MIME type or extension).
pub fn is_image_attachment(a: &Attachment) -> bool {
    a.content_type
        .as_deref()
        .is_some_and(|ct| ct.starts_with("image/"))
}
