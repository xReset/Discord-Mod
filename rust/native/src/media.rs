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
    FetchReactors {
        message_id: String,
        emoji: String,
        key: String,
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
    /// Animated textures: frames, per-frame delays (ms) and total loop length (ms).
    anims: HashMap<String, (Vec<egui::TextureHandle>, Vec<u32>, u32)>,
    /// Bytes per resident entry and their total, for the GPU memory budget.
    bytes: HashMap<String, usize>,
    used_bytes: usize,
    /// URLs uploaded this frame (their CPU pixels can be freed) and URLs evicted (must re-load).
    pub uploaded: Vec<String>,
    pub evicted: Vec<String>,
    /// Pixel sizes of every image ever loaded; kept after eviction so layout never jumps.
    sizes: HashMap<String, egui::Vec2>,
    /// Frame each entry was last drawn; entries drawn this frame are never evicted.
    last_used: HashMap<String, u64>,
    pass: u64,
}

/// GPU texture budget. The OpenGL driver keeps a system-RAM shadow of each texture, so this
/// bounds process memory too.
const TEXTURE_BYTE_BUDGET: usize = 160 << 20;

fn image_bytes(img: &egui::ColorImage) -> usize {
    img.size[0] * img.size[1] * 4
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
        self.pass = ctx.cumulative_pass_nr();
        self.last_used.insert(url.to_owned(), self.pass);
        if let Some((frames, delays, total)) = self.anims.get(url) {
            let now_ms = (ctx.input(|i| i.time) * 1000.0) as u64 % u64::from((*total).max(1));
            let (mut acc, mut index) = (0u64, frames.len() - 1);
            for (i, d) in delays.iter().enumerate() {
                acc += u64::from(*d);
                if now_ms < acc {
                    index = i;
                    break;
                }
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(
                acc.saturating_sub(now_ms).max(10),
            ));
            let id = frames[index].id();
            self.order.retain(|entry| entry != url);
            self.order.push(url.to_owned());
            return Some(id);
        }
        if let Some(ImgState::Animated(frames)) = images.get(url) {
            let size: usize = frames.iter().map(|(img, _)| image_bytes(img)).sum();
            if !self.evict_for_new(size) {
                return None;
            }
            let handles: Vec<_> = frames
                .iter()
                .enumerate()
                .map(|(i, (img, _))| {
                    ctx.load_texture(
                        format!("{url}#{i}"),
                        img.clone(),
                        egui::TextureOptions::LINEAR,
                    )
                })
                .collect();
            let delays: Vec<u32> = frames.iter().map(|(_, d)| *d).collect();
            let total = delays.iter().sum::<u32>().max(1);
            let id = handles[0].id();
            self.sizes.insert(url.to_owned(), handles[0].size_vec2());
            self.anims.insert(url.to_owned(), (handles, delays, total));
            self.order.push(url.to_owned());
            self.bytes.insert(url.to_owned(), size);
            self.used_bytes += size;
            self.uploaded.push(url.to_owned());
            ctx.request_repaint();
            return Some(id);
        }
        if let Some(h) = self.textures.get(url) {
            let id = h.id();
            self.order.retain(|entry| entry != url);
            self.order.push(url.to_owned());
            return Some(id);
        }
        if let Some(ImgState::Ready(ci)) = images.get(url) {
            let size = image_bytes(ci);
            if !self.evict_for_new(size) {
                return None;
            }
            let h = ctx.load_texture(url, ci.clone(), egui::TextureOptions::LINEAR);
            let id = h.id();
            self.sizes.insert(url.to_owned(), h.size_vec2());
            self.textures.insert(url.to_string(), h);
            self.order.push(url.to_string());
            self.bytes.insert(url.to_owned(), size);
            self.used_bytes += size;
            self.uploaded.push(url.to_owned());
            return Some(id);
        }
        if self.requested.insert(url.to_string()) {
            let _ = cmds.send(Cmd::Image(url.to_string()));
        }
        None
    }

    /// Make room for one more entry of `new_bytes`: at most 1024 entries (animated GIFs count
    /// once per 8 frames) and `TEXTURE_BYTE_BUDGET` bytes. Least recently used goes first.
    fn evict_for_new(&mut self, new_bytes: usize) -> bool {
        const TEXTURE_BUDGET: usize = 1024;
        loop {
            let used = self.textures.len()
                + self
                    .anims
                    .values()
                    .map(|(f, _, _)| f.len().div_ceil(8))
                    .sum::<usize>();
            if used < TEXTURE_BUDGET && self.used_bytes + new_bytes <= TEXTURE_BYTE_BUDGET {
                return true;
            }
            let pass = self.pass;
            let Some(index) = self.order.iter().position(|e| {
                !self.pinned.contains(e) && self.last_used.get(e) != Some(&pass)
            }) else {
                // Keep the bound even when every resident texture is pinned.
                return false;
            };
            let oldest = self.order.remove(index);
            self.textures.remove(&oldest);
            self.anims.remove(&oldest);
            self.requested.remove(&oldest);
            self.last_used.remove(&oldest);
            self.used_bytes -= self.bytes.remove(&oldest).unwrap_or(0);
            self.evicted.push(oldest);
        }
    }

    pub fn retry_url(&mut self, url: &str) {
        self.requested.remove(url);
    }

    pub fn image_size(&self, url: &str) -> Option<egui::Vec2> {
        self.textures
            .get(url)
            .or_else(|| self.anims.get(url).map(|(f, _, _)| &f[0]))
            .map(|h| h.size_vec2())
            .or_else(|| self.sizes.get(url).copied())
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
    revealed: &mut std::collections::HashSet<String>,
) {
    for a in attachments {
        ui.push_id(&a.id, |ui| {
            let spoiler_key = format!("att:{}", a.id);
            if a.filename.starts_with("SPOILER_") && !revealed.contains(&spoiler_key) {
                let size = a
                    .width
                    .zip(a.height)
                    .map(|(w, h)| fit_dimensions(w as f32, h as f32, 420.0, 300.0))
                    .unwrap_or((300.0, 170.0));
                let (rect, resp) = ui.allocate_exact_size(
                    egui::vec2(size.0.max(120.0), size.1.max(60.0)),
                    egui::Sense::click(),
                );
                ui.painter().rect_filled(rect, 8.0, theme::BG_RAIL);
                let pill = egui::Rect::from_center_size(rect.center(), egui::vec2(84.0, 28.0));
                ui.painter()
                    .rect_filled(pill, 14.0, egui::Color32::from_black_alpha(200));
                ui.painter().text(
                    pill.center(),
                    egui::Align2::CENTER_CENTER,
                    "SPOILER",
                    egui::FontId::proportional(13.0),
                    theme::TEXT_PRIMARY,
                );
                if resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    revealed.insert(spoiler_key);
                }
                return;
            }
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
                if is_gif_url(&a.filename) || a.content_type.as_deref() == Some("image/gif") {
                    favorite_gif_button(ui, cache, &a.url, &a.url, a.width.zip(a.height), actions);
                }
            } else {
                egui::Frame::new()
                    .fill(theme::BG_EMBED)
                    .corner_radius(6)
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let ct = a.content_type.as_deref().unwrap_or("");
                            let icon = if ct.starts_with("video/") {
                                crate::icons::ph::FILE_VIDEO
                            } else if ct.starts_with("audio/") {
                                crate::icons::ph::FILE_AUDIO
                            } else {
                                crate::icons::ph::FILE_TEXT
                            };
                            ui.label(egui::RichText::new(icon).size(34.0).color(theme::LINK_BLUE));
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
    // Discord merges image-only embeds that share the first embed's URL into one gallery.
    let mut consumed = vec![false; embeds.len()];
    for (index, e) in embeds.iter().enumerate() {
        if consumed[index] {
            continue;
        }
        let mut gallery: Vec<&Embed> = Vec::new();
        if let Some(url) = &e.url {
            for (j, other) in embeds.iter().enumerate().skip(index + 1) {
                if other.url.as_ref() == Some(url)
                    && other.image_url.is_some()
                    && other.title.is_none()
                    && other.description.is_none()
                {
                    consumed[j] = true;
                    gallery.push(other);
                }
            }
        }
        ui.push_id(index, |ui| {
            draw_one_embed(ui, ctx, cache, images, cmds, e, &gallery, resolve, actions)
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_one_embed(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    e: &Embed,
    gallery: &[&Embed],
    resolve: &ResolveCtx<'_>,
    actions: &mut Vec<MediaAction>,
) {
    if e.kind == "gifv" {
        let still = e.thumbnail_url.as_deref().or(e.image_url.as_deref());
        // Prefer Tenor's animated GIF rendition unless it already failed to load.
        let animated = still.and_then(tenor_gif_url);
        let src = match (&animated, still) {
            (Some(gif), _) if !matches!(images.get(gif), Some(ImgState::Failed)) => {
                Some(gif.as_str())
            }
            (_, s) => s,
        };
        if let Some(src) = src {
            inline_image(
                ui,
                ctx,
                cache,
                images,
                cmds,
                src,
                "GIF",
                e.image_size.or(e.thumbnail_size),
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
    // Bare image link: Discord shows just the image, no card.
    if e.kind == "image" && e.title.is_none() && e.description.is_none() {
        if let Some(src) = e.thumbnail_url.as_deref().or(e.image_url.as_deref()) {
            inline_image(
                ui,
                ctx,
                cache,
                images,
                cmds,
                src,
                "Image",
                e.thumbnail_size.or(e.image_size),
                egui::vec2(400.0, 300.0),
                actions,
            );
        }
        return;
    }
    let is_video = e.kind == "video" || (e.video_url.is_some() && e.kind != "rich");
    // Videos and articles show the thumbnail large under the text instead of at the side.
    let big_thumb = is_video || e.kind == "article";
    let side_thumb = e.thumbnail_url.as_deref().filter(|_| !big_thumb);
    let mut no_spoilers = std::collections::HashSet::new();
    let response = egui::Frame::new()
        .fill(theme::BG_EMBED)
        .corner_radius(4)
        .inner_margin(egui::Margin {
            left: 16,
            right: 16,
            top: 10,
            bottom: 12,
        })
        .show(ui, |ui| {
            ui.set_max_width(432.0_f32.min(ui.available_width()));
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    if side_thumb.is_some() {
                        ui.set_max_width((ui.available_width() - 96.0).max(40.0));
                    }
                    if let Some(provider) = &e.provider_name {
                        ui.label(
                            egui::RichText::new(provider)
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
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
                                    24.0,
                                    None,
                                );
                            }
                            let text = egui::RichText::new(author)
                                .strong()
                                .size(13.0)
                                .color(theme::TEXT_PRIMARY);
                            if let Some(url) = &e.author_url {
                                if ui
                                    .add(egui::Label::new(text).sense(egui::Sense::click()))
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    actions.push(MediaAction::OpenUrl(url.clone()));
                                }
                            } else {
                                ui.label(text);
                            }
                        });
                    }
                    if let Some(title) = &e.title {
                        let text = egui::RichText::new(title).strong().size(15.0);
                        if let Some(url) = &e.url {
                            if ui
                                .add(
                                    egui::Label::new(text.color(theme::LINK_BLUE))
                                        .sense(egui::Sense::click()),
                                )
                                .on_hover_text(url)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                actions.push(MediaAction::OpenUrl(url.clone()));
                            }
                        } else {
                            ui.label(text.color(theme::TEXT_PRIMARY));
                        }
                    }
                    if let Some(description) = &e.description {
                        let blocks = markdown::parse_markdown(description, resolve);
                        if let Some(url) = markdown::render_markdown(
                            ui,
                            &blocks,
                            Some(theme::TEXT_NORMAL),
                            "embed",
                            &mut no_spoilers,
                            &mut |u| cache.get_or_request(ctx, u, images, cmds),
                        ) {
                            actions.push(MediaAction::OpenUrl(url));
                        }
                    }
                    // Fields: inline fields share a row, up to three.
                    let mut row: Vec<&crate::model::EmbedField> = Vec::new();
                    let flush = |ui: &mut egui::Ui,
                                 row: &mut Vec<&crate::model::EmbedField>,
                                 cache: &mut TextureCache,
                                 actions: &mut Vec<MediaAction>| {
                        if row.is_empty() {
                            return;
                        }
                        let w = (ui.available_width() / row.len() as f32 - 8.0).max(60.0);
                        ui.horizontal_top(|ui| {
                            for f in row.drain(..) {
                                ui.vertical(|ui| {
                                    ui.set_width(w);
                                    ui.label(
                                        egui::RichText::new(&f.name)
                                            .strong()
                                            .size(13.0)
                                            .color(theme::TEXT_PRIMARY),
                                    );
                                    let blocks = markdown::parse_markdown(&f.value, resolve);
                                    let mut sp = std::collections::HashSet::new();
                                    if let Some(url) = markdown::render_markdown(
                                        ui,
                                        &blocks,
                                        Some(theme::TEXT_NORMAL),
                                        "field",
                                        &mut sp,
                                        &mut |u| cache.get_or_request(ctx, u, images, cmds),
                                    ) {
                                        actions.push(MediaAction::OpenUrl(url));
                                    }
                                });
                            }
                        });
                    };
                    for f in &e.fields {
                        if !f.inline || row.len() == 3 {
                            flush(ui, &mut row, cache, actions);
                        }
                        row.push(f);
                        if !f.inline {
                            flush(ui, &mut row, cache, actions);
                        }
                    }
                    flush(ui, &mut row, cache, actions);
                });
                if let Some(url) = side_thumb {
                    inline_image(
                        ui,
                        ctx,
                        cache,
                        images,
                        cmds,
                        url,
                        "Thumbnail",
                        e.thumbnail_size,
                        egui::vec2(80.0, 80.0),
                        actions,
                    );
                }
            });

            // Main image, gallery images, or a video thumbnail with a play button.
            if let Some(url) = &e.image_url {
                if gallery.is_empty() {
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
                    if is_gif_url(url) {
                        let page = e.url.as_deref().unwrap_or(url);
                        favorite_gif_button(ui, cache, page, url, e.image_size, actions);
                    }
                } else {
                    ui.horizontal_wrapped(|ui| {
                        let all = std::iter::once((url.as_str(), e.image_size)).chain(
                            gallery
                                .iter()
                                .filter_map(|g| g.image_url.as_deref().map(|u| (u, g.image_size))),
                        );
                        for (k, (u, size)) in all.enumerate() {
                            ui.push_id(("gallery", k), |ui| {
                                inline_image(
                                    ui,
                                    ctx,
                                    cache,
                                    images,
                                    cmds,
                                    u,
                                    "Image",
                                    size,
                                    egui::vec2(198.0, 198.0),
                                    actions,
                                );
                            });
                        }
                    });
                }
            } else if big_thumb {
                if let Some(thumb) = &e.thumbnail_url {
                    let before = ui.cursor().min;
                    inline_image(
                        ui,
                        ctx,
                        cache,
                        images,
                        cmds,
                        thumb,
                        e.title.as_deref().unwrap_or("Video"),
                        e.thumbnail_size,
                        egui::vec2(400.0, 225.0),
                        actions,
                    );
                    if is_video {
                        let shown = cache
                            .image_size(thumb)
                            .or_else(|| {
                                e.thumbnail_size
                                    .map(|(w, h)| egui::vec2(w as f32, h as f32))
                            })
                            .map(|s| {
                                let (w, h) = fit_dimensions(s.x, s.y, 400.0, 225.0);
                                egui::vec2(w, h)
                            })
                            .unwrap_or(egui::vec2(400.0, 225.0));
                        let rect = egui::Rect::from_min_size(before, shown);
                        let center = rect.center();
                        ui.painter().circle_filled(
                            center,
                            24.0,
                            egui::Color32::from_black_alpha(170),
                        );
                        crate::icons::paint_icon(
                            ui.painter(),
                            center,
                            crate::icons::ph::PLAY,
                            24.0,
                            theme::TEXT_PRIMARY,
                        );
                        let play = ui.interact(
                            egui::Rect::from_center_size(center, egui::vec2(48.0, 48.0)),
                            ui.id().with("play"),
                            egui::Sense::click(),
                        );
                        if play.on_hover_text("Play in browser").clicked() {
                            if let Some(url) = e.url.as_ref().or(e.video_url.as_ref()) {
                                actions.push(MediaAction::OpenUrl(url.clone()));
                            }
                        }
                    }
                }
            }

            let ts = e.timestamp.as_deref().map(markdown::format_timestamp);
            let footer = [e.footer_text.clone(), ts]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" • ");
            if !footer.is_empty() {
                ui.horizontal(|ui| {
                    if let Some(icon) = &e.footer_icon {
                        draw_avatar(
                            ui,
                            ctx,
                            cache,
                            images,
                            cmds,
                            Some(icon),
                            &footer,
                            20.0,
                            None,
                        );
                    }
                    ui.label(
                        egui::RichText::new(footer)
                            .size(12.0)
                            .color(theme::TEXT_MUTED),
                    );
                });
            }
        })
        .response;
    let color = e.color.unwrap_or(0x1e1f22);
    ui.painter().rect_filled(
        egui::Rect::from_min_max(
            response.rect.min,
            egui::pos2(response.rect.left() + 4.0, response.rect.bottom()),
        ),
        egui::CornerRadius {
            nw: 4,
            sw: 4,
            ne: 0,
            se: 0,
        },
        egui::Color32::from_rgb((color >> 16) as u8, (color >> 8) as u8, color as u8),
    );
}

/// Stickers: PNG/APNG/GIF render as images; Lottie stickers show their name.
#[allow(clippy::too_many_arguments)]
pub fn draw_stickers(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    cache: &mut TextureCache,
    images: &HashMap<String, ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    stickers: &[crate::model::Sticker],
) {
    ui.horizontal(|ui| {
        for s in stickers {
            match s
                .url()
                .and_then(|u| cache.get_or_request(ctx, &u, images, cmds))
            {
                Some(t) => {
                    ui.add(egui::Image::new((t, egui::vec2(160.0, 160.0))));
                }
                None => {
                    ui.label(
                        egui::RichText::new(format!("{}  {}", crate::icons::ph::STICKER, s.name))
                            .color(theme::TEXT_MUTED),
                    );
                }
            }
        }
    });
}

/// Read-only poll card with Discord's result bars.
pub fn draw_poll(ui: &mut egui::Ui, poll: &crate::model::Poll) {
    let total: u32 = poll.answers.iter().map(|a| a.count).sum();
    egui::Frame::new()
        .fill(theme::BG_EMBED)
        .stroke(egui::Stroke::new(1.0, theme::BG_SELECTED))
        .corner_radius(8)
        .inner_margin(16.0)
        .show(ui, |ui| {
            ui.set_width(420.0_f32.min(ui.available_width()));
            ui.label(
                egui::RichText::new(&poll.question)
                    .strong()
                    .size(16.0)
                    .color(theme::TEXT_PRIMARY),
            );
            ui.label(
                egui::RichText::new(if poll.multiselect {
                    "Select one or more answers"
                } else {
                    "Select one answer"
                })
                .small()
                .color(theme::TEXT_MUTED),
            );
            ui.add_space(4.0);
            for a in &poll.answers {
                let pct = if total == 0 {
                    0.0
                } else {
                    a.count as f32 / total as f32
                };
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 38.0),
                    egui::Sense::hover(),
                );
                let p = ui.painter();
                p.rect_filled(rect, 6.0, theme::BG_INPUT);
                p.rect_filled(
                    egui::Rect::from_min_size(
                        rect.min,
                        egui::vec2(rect.width() * pct, rect.height()),
                    ),
                    6.0,
                    if a.me {
                        theme::BLURPLE_SOFT
                    } else {
                        theme::BG_SELECTED
                    },
                );
                if a.me {
                    p.rect_stroke(
                        rect,
                        6.0,
                        egui::Stroke::new(1.5, theme::BLURPLE),
                        egui::StrokeKind::Inside,
                    );
                }
                let label = match &a.emoji {
                    Some(e) => format!("{e}  {}", a.text),
                    None => a.text.clone(),
                };
                p.text(
                    rect.left_center() + egui::vec2(12.0, 0.0),
                    egui::Align2::LEFT_CENTER,
                    label,
                    egui::FontId::proportional(14.0),
                    theme::TEXT_PRIMARY,
                );
                p.text(
                    rect.right_center() - egui::vec2(12.0, 0.0),
                    egui::Align2::RIGHT_CENTER,
                    format!("{} votes  {:.0}%", a.count, pct * 100.0),
                    egui::FontId::proportional(12.5),
                    theme::TEXT_MUTED,
                );
                ui.add_space(4.0);
            }
            let status = if poll.finalized {
                "Poll closed".to_string()
            } else {
                poll.expiry
                    .as_deref()
                    .map(|t| format!("Ends {}", markdown::format_timestamp(t)))
                    .unwrap_or_default()
            };
            ui.label(
                egui::RichText::new(format!("{total} votes  •  {status}"))
                    .small()
                    .color(theme::TEXT_MUTED),
            );
        });
}

/// Component buttons. Link buttons open their URL; interaction buttons are shown but inert.
pub fn draw_buttons(
    ui: &mut egui::Ui,
    buttons: &[crate::model::ButtonComp],
    actions: &mut Vec<MediaAction>,
) {
    ui.horizontal_wrapped(|ui| {
        for b in buttons {
            let fill = match b.style {
                1 => theme::BLURPLE,
                3 => theme::ONLINE,
                4 => theme::SNIPE_RED,
                _ => theme::BG_SELECTED,
            };
            let mut text = match &b.emoji {
                Some(e) if b.label.is_empty() => e.clone(),
                Some(e) => format!("{e} {}", b.label),
                None => b.label.clone(),
            };
            if b.url.is_some() {
                text.push_str(&format!("  {}", crate::icons::ph::ARROW_SQUARE_OUT));
            }
            let resp = ui.add_enabled(
                !b.disabled,
                egui::Button::new(egui::RichText::new(text).color(theme::TEXT_PRIMARY))
                    .fill(fill)
                    .corner_radius(4)
                    .min_size(egui::vec2(60.0, 32.0)),
            );
            match &b.url {
                Some(url) => {
                    if resp.on_hover_text(url).clicked() {
                        actions.push(MediaAction::OpenUrl(url.clone()));
                    }
                }
                None => {
                    resp.on_hover_text(
                        "Bot buttons need Discord's interaction API (not supported)",
                    );
                }
            }
        }
    });
}

/// "A, B, C and 2 others reacted with :name:" as Discord words it.
pub fn reactors_label(names: &[String], count: u32, emoji: &str) -> String {
    let emoji = if emoji.chars().any(|c| c.is_ascii_alphanumeric()) {
        format!(":{emoji}:")
    } else {
        emoji.to_owned()
    };
    let shown: Vec<&str> = names.iter().take(3).map(String::as_str).collect();
    let others = (count as usize).saturating_sub(shown.len());
    let who = match (shown.len(), others) {
        (0, _) => format!("{count} people"),
        (1, 0) => shown[0].to_owned(),
        (n, 0) => format!("{} and {}", shown[..n - 1].join(", "), shown[n - 1]),
        (_, 1) => format!("{} and 1 other", shown.join(", ")),
        (_, o) => format!("{} and {o} others", shown.join(", ")),
    };
    format!("{who} reacted with {emoji}")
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
    reactors: &HashMap<String, Option<Vec<String>>>,
    actions: &mut Vec<MediaAction>,
) {
    ui.push_id(message_id, |ui| {
        ui.horizontal_wrapped(|ui| {
            for reaction in reactions {
                let url = reaction
                    .custom_url()
                    .unwrap_or_else(|| crate::emoji::twemoji_url(&reaction.emoji_name));
                let texture = cache.get_or_request(ctx, &url, images, cmds);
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
                let mut resp = ui.add(button);
                if resp.hovered() {
                    // Discord-style "A, B and 3 others reacted with :x:" tooltip.
                    let key = format!("{message_id}:{}:{}", reaction.api_key(), reaction.count);
                    let label = match reactors.get(&key) {
                        Some(Some(names)) => {
                            reactors_label(names, reaction.count, &reaction.emoji_name)
                        }
                        Some(None) => "Loading…".to_owned(),
                        None => {
                            actions.push(MediaAction::FetchReactors {
                                message_id: message_id.into(),
                                emoji: reaction.api_key(),
                                key,
                            });
                            "Loading…".to_owned()
                        }
                    };
                    resp = resp.on_hover_text(label);
                }
                if resp.clicked() {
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
                        let url = crate::emoji::twemoji_url(emoji);
                        let button = match cache.get_or_request(ctx, &url, images, cmds) {
                            Some(t) => {
                                egui::Button::image(egui::Image::new((t, egui::vec2(22.0, 22.0))))
                            }
                            None => egui::Button::new(*emoji),
                        };
                        if ui.add(button.frame(false)).clicked() {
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
    // Prefer the API's dimensions so the slot keeps one size before and after loading.
    let size = dimensions
        .filter(|(w, h)| *w > 0 && *h > 0)
        .map(|(w, h)| egui::vec2(w as f32, h as f32))
        .or_else(|| cache.image_size(url))
        .unwrap_or(egui::vec2(300.0, 200.0));
    let (w, h) = fit_dimensions(
        size.x,
        size.y,
        bounds.x.min(ui.available_width()).max(1.0),
        bounds.y,
    );
    // While the mouse is held (drag-selecting text), images must not take the pointer.
    let sense = if ui.input(|i| i.pointer.primary_down()) {
        egui::Sense::hover()
    } else {
        egui::Sense::click()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(w, h), sense);
    // Only on-screen images take texture memory; off-screen ones thrashed the cache.
    let texture = if ui.is_rect_visible(rect) {
        cache.get_or_request(ctx, url, images, cmds)
    } else {
        None
    };
    if let Some(texture) = texture {
        egui::Image::new((texture, rect.size()))
            .corner_radius(6)
            .paint_at(ui, rect);
    } else {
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
    }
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
    fn media_tenor_still_maps_to_gif() {
        assert_eq!(
            tenor_gif_url("https://media.tenor.com/IuJqZX42rb0AAAAe/cat-headbutt.png").as_deref(),
            Some("https://media.tenor.com/IuJqZX42rb0AAAAM/cat-headbutt.gif")
        );
        assert_eq!(
            tenor_gif_url("https://media.tenor.com/IuJqZX42rb0AAAAM/cat.gif"),
            None
        );
        assert_eq!(tenor_gif_url("https://cdn.discordapp.com/a.png"), None);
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

    /// Textures drawn in the current frame are never evicted, so tests advance the frame.
    fn next_frame(ctx: &egui::Context) {
        let _ = ctx.run(egui::RawInput::default(), |_| {});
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
            if n == 1024 {
                next_frame(&ctx);
            }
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
        next_frame(&ctx);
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
            next_frame(&ctx);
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

/// Map a Tenor still (`media.tenor.com/<id+fmt>/<name>.png`) to its tiny-GIF rendition.
fn tenor_gif_url(url: &str) -> Option<String> {
    let start = url.find("media.tenor.com/")?;
    let rest = &url[start + "media.tenor.com/".len()..];
    let path = rest.split(['?', '#']).next()?;
    let (id, file) = path.split_once('/')?;
    if id.len() < 5 || file.to_ascii_lowercase().ends_with(".gif") {
        return None;
    }
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    Some(format!(
        "https://media.tenor.com/{}M/{stem}.gif",
        &id[..id.len() - 1]
    ))
}

/// True if a filename or URL path ends in `.gif` (query string ignored).
fn is_gif_url(url: &str) -> bool {
    url.split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .ends_with(".gif")
}

/// "★" button that favorites a GIF, falling back to the decoded texture size.
fn favorite_gif_button(
    ui: &mut egui::Ui,
    cache: &TextureCache,
    url: &str,
    src: &str,
    size: Option<(u32, u32)>,
    actions: &mut Vec<MediaAction>,
) {
    if ui.small_button("★").on_hover_text("Favorite GIF").clicked() {
        let (width, height) = size
            .or_else(|| cache.image_size(src).map(|s| (s.x as u32, s.y as u32)))
            .unwrap_or((0, 0));
        actions.push(MediaAction::FavoriteGif {
            url: url.to_owned(),
            src: src.to_owned(),
            width,
            height,
        });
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
