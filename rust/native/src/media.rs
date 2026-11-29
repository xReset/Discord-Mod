//! Media rendering: bounded texture cache, avatars, inline image attachments,
//! file cards, Discord embeds, reactions bar, and zoomed image lightbox.

use crate::model::{Attachment, Cmd, Embed, ImgState, PresenceStatus, Reaction, ResolveCtx};
use crate::{markdown, theme};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;

pub const QUICK_REACTIONS: &[&str] = &["👍", "❤️", "😂", "😮", "😢", "🔥", "💀", "✅"];

/// Actions emitted by media/reaction widgets back to the main app loop.
#[derive(Debug, Clone)]
pub enum MediaAction {
    OpenLightbox {
        url: String,
        title: String,
    },
    OpenUrl(String),
    FavoriteGif {
        url: String,
        src: String,
        width: u32,
        height: u32,
    },
    CopyImage {
        url: String,
        label: String,
    },
    CopyText {
        text: String,
        label: String,
    },
    ToggleReaction {
        message_id: String,
        emoji: String,
        add: bool,
    },
}

/// GPU texture cache with bounded size and deduped fetch tracking.
#[derive(Default)]
pub struct TextureCache {
    textures: HashMap<String, egui::TextureHandle>,
    requested: HashSet<String>,
    pinned: HashSet<String>,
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
        self.get_or_request_pinned(ctx, url, images, cmds, false)
    }

    /// Pin server icons permanently; hits move to the most recently used end.
    pub fn get_or_request_pinned(
        &mut self,
        ctx: &egui::Context,
        url: &str,
        images: &HashMap<String, ImgState>,
        cmds: &mpsc::UnboundedSender<Cmd>,
        pinned: bool,
    ) -> Option<egui::TextureId> {
        if pinned {
            self.pinned.insert(url.to_owned());
        }
        if let Some(h) = self.textures.get(url) {
            let id = h.id();
            self.order.retain(|entry| entry != url);
            self.order.push(url.to_owned());
            return Some(id);
        }
        if let Some(ImgState::Ready(ci)) = images.get(url) {
            let h = ctx.load_texture(url, ci.clone(), egui::TextureOptions::LINEAR);
            let id = h.id();
            while self.textures.len() >= 1024 {
                let Some(index) = self
                    .order
                    .iter()
                    .position(|entry| !self.pinned.contains(entry))
                else {
                    // Keep the bound even when every resident texture is pinned.
                    return None;
                };
                let oldest = self.order.remove(index);
                self.textures.remove(&oldest);
                self.requested.remove(&oldest);
            }
            self.textures.insert(url.to_string(), h);
            self.order.push(url.to_string());
            return Some(id);
        }
        if self.requested.insert(url.to_string()) {
            let _ = cmds.send(Cmd::Image(url.to_string()));
        }
        None
    }

    pub fn retry_url(&mut self, url: &str) {
        self.requested.remove(url);
    }

    pub fn image_size(&self, url: &str) -> Option<egui::Vec2> {
        self.textures.get(url).map(|h| h.size_vec2())
    }
}

/// Draw a server icon whose texture survives cache eviction.
#[allow(clippy::too_many_arguments)]
pub fn draw_server_icon(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    url: Option<&str>,
    fallback_text: &str,
    size: f32,
) -> egui::Response {
    if let Some(url) = url {
        cache.get_or_request_pinned(ctx, url, images, cmds, true);
    }
    draw_avatar(ui, ctx, cache, images, cmds, url, fallback_text, size, None)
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
    let texture = url.and_then(|url| cache.get_or_request(ctx, url, images, cmds));
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    if let Some(texture) = texture {
        egui::Image::new((texture, rect.size()))
            .corner_radius(egui::CornerRadius::same((size / 2.0).min(255.0) as u8))
            .paint_at(ui, rect);
    } else {
        let hash = fallback_text
            .bytes()
            .fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
        let color = egui::Color32::from_rgb(
            70 + (hash % 110) as u8,
            70 + ((hash >> 8) % 110) as u8,
            70 + ((hash >> 16) % 110) as u8,
        );
        ui.painter().circle_filled(rect.center(), size / 2.0, color);
        let initials: String = fallback_text
            .split_whitespace()
            .filter_map(|s| s.chars().next())
            .take(2)
            .flat_map(char::to_uppercase)
            .collect();
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            if initials.is_empty() { "?" } else { &initials },
            egui::FontId::proportional(size * 0.38),
            theme::TEXT_PRIMARY,
        );
    }
    if let Some(status) = status {
        theme::paint_status_dot(
            ui.painter(),
            rect.right_bottom() - egui::vec2(size * 0.13, size * 0.13),
            size * 0.13,
            status,
            theme::BG_CHAT,
        );
    }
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
    for a in attachments {
        ui.push_id(&a.id, |ui| {
            if is_image_attachment(a) {
                inline_image(
                    ui,
                    ctx,
                    cache,
                    images,
                    cmds,
                    &a.url,
                    &a.filename,
                    a.width.zip(a.height),
                    egui::vec2(420.0, 300.0),
                    actions,
                );
            } else {
                egui::Frame::new()
                    .fill(theme::BG_EMBED)
                    .corner_radius(6)
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("📄").size(28.0));
                            ui.vertical(|ui| {
                                if ui.link(&a.filename).clicked() {
                                    actions.push(MediaAction::OpenUrl(a.url.clone()));
                                }
                                ui.label(
                                    egui::RichText::new(format_bytes(a.size))
                                        .small()
                                        .color(theme::TEXT_MUTED),
                                );
                            });
                        });
                    });
            }
        });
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
    for (index, e) in embeds.iter().enumerate() {
        ui.push_id(index, |ui| {
            if e.kind == "gifv" {
                if let Some(src) = e.thumbnail_url.as_deref().or(e.image_url.as_deref()) {
                    inline_image(
                        ui,
                        ctx,
                        cache,
                        images,
                        cmds,
                        src,
                        "GIF",
                        e.image_size,
                        egui::vec2(400.0, 300.0),
                        actions,
                    );
                    if ui.small_button("★").on_hover_text("Favorite GIF").clicked() {
                        let (width, height) = e
                            .image_size
                            .or_else(|| cache.image_size(src).map(|s| (s.x as u32, s.y as u32)))
                            .unwrap_or((0, 0));
                        actions.push(MediaAction::FavoriteGif {
                            url: e.url.as_deref().unwrap_or(src).to_owned(),
                            src: src.to_owned(),
                            width,
                            height,
                        });
                    }
                }
                return;
            }
            let frame = egui::Frame::new()
                .fill(theme::BG_EMBED)
                .corner_radius(4)
                .inner_margin(12.0);
            let response = frame
                .show(ui, |ui| {
                    ui.set_max_width(420.0_f32.min(ui.available_width()));
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            if e.thumbnail_url.is_some() {
                                ui.set_max_width((ui.available_width() - 88.0).max(40.0));
                            }
                            if let Some(author) = &e.author_name {
                                ui.horizontal(|ui| {
                                    if let Some(icon) = &e.author_icon {
                                        draw_avatar(
                                            ui,
                                            ctx,
                                            cache,
                                            images,
                                            cmds,
                                            Some(icon),
                                            author,
                                            20.0,
                                            None,
                                        );
                                    }
                                    ui.label(
                                        egui::RichText::new(author)
                                            .strong()
                                            .color(theme::TEXT_PRIMARY),
                                    );
                                });
                            }
                            if let Some(title) = &e.title {
                                if let Some(url) = &e.url {
                                    if ui.link(egui::RichText::new(title).strong()).clicked() {
                                        actions.push(MediaAction::OpenUrl(url.clone()));
                                    }
                                } else {
                                    ui.label(egui::RichText::new(title).strong());
                                }
                            }
                            if let Some(description) = &e.description {
                                ui.label(markdown::message_job(
                                    description,
                                    theme::TEXT_NORMAL,
                                    resolve,
                                ));
                            }
                        });
                        if let Some(url) = &e.thumbnail_url {
                            inline_image(
                                ui,
                                ctx,
                                cache,
                                images,
                                cmds,
                                url,
                                "Thumbnail",
                                None,
                                egui::vec2(80.0, 80.0),
                                actions,
                            );
                        }
                    });
                    egui::Grid::new("embed_fields")
                        .num_columns(3)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            let mut column = 0;
                            for field in &e.fields {
                                if !field.inline && column != 0 {
                                    ui.end_row();
                                    column = 0;
                                }
                                ui.vertical(|ui| {
                                    ui.set_max_width(if field.inline { 125.0 } else { 396.0 });
                                    ui.label(egui::RichText::new(&field.name).strong());
                                    ui.label(markdown::message_job(
                                        &field.value,
                                        theme::TEXT_NORMAL,
                                        resolve,
                                    ));
                                });
                                column += 1;
                                if !field.inline || column == 3 {
                                    ui.end_row();
                                    column = 0;
                                }
                            }
                        });
                    if let Some(url) = &e.image_url {
                        inline_image(
                            ui,
                            ctx,
                            cache,
                            images,
                            cmds,
                            url,
                            e.title.as_deref().unwrap_or("Embed image"),
                            e.image_size,
                            egui::vec2(400.0, 300.0),
                            actions,
                        );
                    }
                    let footer = [e.footer_text.as_deref(), e.timestamp.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" • ");
                    if !footer.is_empty() {
                        ui.label(egui::RichText::new(footer).small().color(theme::TEXT_MUTED));
                    }
                })
                .response;
            let color = e.color.unwrap_or(0x1e1f22);
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    response.rect.min,
                    egui::pos2(response.rect.left() + 4.0, response.rect.bottom()),
                ),
                2.0,
                egui::Color32::from_rgb((color >> 16) as u8, (color >> 8) as u8, color as u8),
            );
        });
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
    ui.push_id(message_id, |ui| {
        ui.horizontal_wrapped(|ui| {
            for reaction in reactions {
                let texture = reaction
                    .custom_url()
                    .and_then(|url| cache.get_or_request(ctx, &url, images, cmds));
                let text = format!("{} {}", reaction.emoji_name, reaction.count);
                let mut button = if let Some(texture) = texture {
                    egui::Button::image_and_text(
                        egui::Image::new((texture, egui::vec2(18.0, 18.0))),
                        reaction.count.to_string(),
                    )
                } else {
                    egui::Button::new(text)
                };
                button = button
                    .corner_radius(10)
                    .fill(if reaction.me {
                        theme::BLURPLE_SOFT
                    } else {
                        theme::BG_EMBED
                    })
                    .stroke(egui::Stroke::new(
                        1.0,
                        if reaction.me {
                            theme::BLURPLE
                        } else {
                            theme::BG_SELECTED
                        },
                    ));
                if ui.add(button).clicked() {
                    actions.push(MediaAction::ToggleReaction {
                        message_id: message_id.into(),
                        emoji: reaction.api_key(),
                        add: !reaction.me,
                    });
                }
            }
            ui.menu_button("+", |ui| {
                ui.horizontal(|ui| {
                    for emoji in QUICK_REACTIONS {
                        if ui.button(*emoji).clicked() {
                            let me = reactions.iter().any(|r| r.api_key() == *emoji && r.me);
                            actions.push(MediaAction::ToggleReaction {
                                message_id: message_id.into(),
                                emoji: (*emoji).into(),
                                add: !me,
                            });
                            ui.close();
                        }
                    }
                });
            });
        });
    });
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
    let texture = cache.get_or_request(ctx, url, images, cmds);
    let modal = egui::Modal::new(egui::Id::new("media_lightbox"))
        .backdrop_color(egui::Color32::from_black_alpha(235))
        .frame(egui::Frame::new().inner_margin(12.0))
        .show(ctx, |ui| {
            let bounds = ctx.screen_rect().size() - egui::vec2(64.0, 120.0);
            if let Some(texture) = texture {
                let size = cache.image_size(url).unwrap_or(egui::vec2(420.0, 300.0));
                let (w, h) = fit_dimensions(size.x, size.y, bounds.x.max(1.0), bounds.y.max(1.0));
                ui.add(egui::Image::new((texture, egui::vec2(w, h))));
            } else {
                ui.spinner();
                ui.label("Loading image…");
            }
            ui.label(egui::RichText::new(title).color(theme::TEXT_PRIMARY));
            ui.horizontal(|ui| {
                if ui.button("Copy Image").clicked() {
                    actions.push(MediaAction::CopyImage {
                        url: url.into(),
                        label: title.into(),
                    });
                }
                if ui.button("Open in Browser").clicked() {
                    actions.push(MediaAction::OpenUrl(url.into()));
                }
                ui.button("Close").clicked()
            })
            .inner
        });
    modal.inner || modal.should_close()
}

/// A shared image widget keeps attachment and embed interactions identical.
#[allow(clippy::too_many_arguments)]
fn inline_image(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    url: &str,
    title: &str,
    dimensions: Option<(u32, u32)>,
    bounds: egui::Vec2,
    actions: &mut Vec<MediaAction>,
) {
    let texture = cache.get_or_request(ctx, url, images, cmds);
    let size = cache
        .image_size(url)
        .or_else(|| dimensions.map(|(w, h)| egui::vec2(w as f32, h as f32)))
        .unwrap_or(egui::vec2(300.0, 200.0));
    let (w, h) = fit_dimensions(
        size.x,
        size.y,
        bounds.x.min(ui.available_width()).max(1.0),
        bounds.y,
    );
    let response = if let Some(texture) = texture {
        ui.add(
            egui::Image::new((texture, egui::vec2(w, h)))
                .corner_radius(6)
                .sense(egui::Sense::click()),
        )
    } else {
        let (rect, response) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
        ui.painter().rect_filled(rect, 6.0, theme::BG_INPUT);
        let label = if matches!(images.get(url), Some(ImgState::Failed)) {
            "Image unavailable"
        } else {
            "Loading image…"
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(14.0),
            theme::TEXT_MUTED,
        );
        response
    };
    if response.clicked() {
        actions.push(MediaAction::OpenLightbox {
            url: url.into(),
            title: title.into(),
        });
    }
    response.context_menu(|ui| {
        if ui.button("Copy Image").clicked() {
            actions.push(MediaAction::CopyImage {
                url: url.into(),
                label: title.into(),
            });
            ui.close();
        }
        if ui.button("Copy Link").clicked() {
            actions.push(MediaAction::CopyText {
                text: url.into(),
                label: "Image link".into(),
            });
            ui.close();
        }
        if ui.button("Open in Browser").clicked() {
            actions.push(MediaAction::OpenUrl(url.into()));
            ui.close();
        }
    });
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
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        value /= 1024.0;
        unit = next;
        if value < 1024.0 {
            break;
        }
    }
    if value.fract() < 0.05 {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_dimensions_fit_without_upscaling() {
        assert_eq!(fit_dimensions(840.0, 600.0, 420.0, 300.0), (420.0, 300.0));
        assert_eq!(fit_dimensions(50.0, 100.0, 420.0, 300.0), (50.0, 100.0));
        assert_eq!(fit_dimensions(0.0, 0.0, 80.0, 80.0), (80.0, 80.0));
    }

    #[test]
    fn media_byte_units() {
        assert_eq!(format_bytes(84), "84 B");
        assert_eq!(format_bytes(512 * 1024), "512 KB");
        assert_eq!(format_bytes(1_468_006), "1.4 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1 GB");
    }

    #[test]
    fn media_image_detection() {
        let mut a = Attachment {
            id: String::new(),
            filename: "photo.JPG".into(),
            url: String::new(),
            proxy_url: String::new(),
            content_type: None,
            size: 0,
            width: None,
            height: None,
        };
        assert!(is_image_attachment(&a));
        a.filename = "document.pdf".into();
        assert!(!is_image_attachment(&a));
        a.content_type = Some("image/webp".into());
        assert!(is_image_attachment(&a));
    }

    #[test]
    fn media_cache_evicts_oldest_and_deduplicates_requests() {
        let ctx = egui::Context::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut cache = TextureCache::new();
        let mut images = HashMap::new();
        cache.get_or_request(&ctx, "missing", &images, &tx);
        cache.get_or_request(&ctx, "missing", &images, &tx);
        assert!(matches!(rx.try_recv(), Ok(Cmd::Image(_))));
        assert!(rx.try_recv().is_err());
        images.insert("missing".into(), ImgState::Failed);
        cache.retry_url("missing");
        cache.get_or_request(&ctx, "missing", &images, &tx);
        assert!(matches!(rx.try_recv(), Ok(Cmd::Image(url)) if url == "missing"));
        for n in 0..1025 {
            let url = n.to_string();
            images.insert(
                url.clone(),
                ImgState::Ready(egui::ColorImage::new([1, 1], vec![egui::Color32::WHITE])),
            );
            assert!(cache.get_or_request(&ctx, &url, &images, &tx).is_some());
        }
        assert_eq!(cache.textures.len(), 1024);
        assert!(!cache.textures.contains_key("0"));
        assert!(cache.textures.contains_key("1024"));
        let id = cache.get_or_request(&ctx, "240", &images, &tx);
        assert_eq!(cache.get_or_request(&ctx, "240", &images, &tx), id);
    }

    #[test]
    fn media_cache_preserves_pinned_and_recently_used_textures() {
        let ctx = egui::Context::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut cache = TextureCache::new();
        let images: HashMap<_, _> = (0..2050)
            .map(|n| {
                (
                    n.to_string(),
                    ImgState::Ready(egui::ColorImage::new([1, 1], vec![egui::Color32::WHITE])),
                )
            })
            .collect();
        // Pin an existing texture, rather than only testing insertion-time pinning.
        for n in 0..1024 {
            cache.get_or_request(&ctx, &n.to_string(), &images, &tx);
        }
        cache.get_or_request_pinned(&ctx, "0", &images, &tx, true);
        cache.get_or_request(&ctx, "1", &images, &tx);
        cache.get_or_request(&ctx, "1024", &images, &tx);
        cache.get_or_request(&ctx, "1025", &images, &tx);
        assert_eq!(cache.textures.len(), 1024);
        assert!(cache.textures.contains_key("0"));
        assert!(cache.textures.contains_key("1"));
        assert!(!cache.textures.contains_key("2"));
        assert!(!cache.textures.contains_key("3"));
        assert_eq!(cache.order.len(), 1024);
        for n in 1026..2050 {
            cache.get_or_request(&ctx, &n.to_string(), &images, &tx);
        }
        assert!(cache.textures.contains_key("0"));
        assert!(!cache.textures.contains_key("1"));
        assert_eq!(cache.textures.len(), 1024);
    }

    #[test]
    fn media_gifv_preview_and_favorite() {
        for thumbnail in [true, false] {
            let ctx = egui::Context::default();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut cache = TextureCache::new();
            let images = HashMap::new();
            let embed = Embed {
                kind: "gifv".into(),
                url: Some("https://example.com/gif".into()),
                thumbnail_url: thumbnail.then(|| "preview".into()),
                image_url: Some("image".into()),
                image_size: Some((320, 180)),
                title: Some("Rich title should not render".into()),
                ..Embed::default()
            };
            let mut actions = Vec::new();
            let mut render = |input| {
                ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        draw_embeds(
                            ui,
                            ctx,
                            &mut cache,
                            &images,
                            &tx,
                            std::slice::from_ref(&embed),
                            &ResolveCtx::empty(),
                            &mut actions,
                        );
                    });
                })
            };
            let output = render(egui::RawInput::default());
            let text: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::epaint::Shape::Text(text) = &shape.shape {
                        Some(text)
                    } else {
                        None
                    }
                })
                .collect();
            assert!(!text
                .iter()
                .any(|s| s.galley.text() == "Rich title should not render"));
            let star = text
                .iter()
                .find(|s| s.galley.text() == "★")
                .expect("favorite button");
            let pos = star.pos + star.galley.size() / 2.0;
            for pressed in [true, false] {
                let _ = render(egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::default(),
                        },
                    ],
                    ..egui::RawInput::default()
                });
            }
            assert!(
                matches!(rx.try_recv(), Ok(Cmd::Image(src)) if src == if thumbnail { "preview" } else { "image" })
            );
            assert!(
                matches!(actions.as_slice(), [MediaAction::FavoriteGif { url, src, width: 320, height: 180 }]
                if url == "https://example.com/gif" && src == if thumbnail { "preview" } else { "image" })
            );
        }
    }
}

/// True if attachment looks like a decodable image (by MIME type or extension).
pub fn is_image_attachment(a: &Attachment) -> bool {
    a.content_type
        .as_deref()
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("image/"))
        || a.filename.rsplit('.').next().is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
            )
        })
}
