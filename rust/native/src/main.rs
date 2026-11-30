#![windows_subsystem = "windows"]
//! DCMod Native v2: fast, zero-telemetry native Rust Discord client (egui).
//!
//! Includes DiscordMod v1 customizations (deleted-message snipe, edit-snipe, ghost-ping
//! detection, hi-res Copy Avatar & Copy Server Avatar, hover-prefetch, channel retention,
//! collapsible sidebars, no window min-size lock) alongside core Discord chat features.
//!
//! Token: env DCMOD_TOKEN, else Windows Credential Manager (service "dcmod", user "token").
//! Set it with rust\set-token.ps1. Never committed, never logged.

mod frecency;
mod gateway;
mod logger;
mod markdown;
mod media;
mod model;
mod rest;
mod settings;
mod theme;
mod voice;
mod voice_audio;
mod voice_crypto;

use eframe::egui;
use media::{MediaAction, TextureCache};
use model::{
    message_link, Chan, ChanKind, Cmd, FavoriteGif, GwCmd, Msg, PendingUpload, PresenceStatus,
    ResolveCtx, State, VoiceCmd, VoiceConnectionStatus,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;

fn load_token() -> Option<String> {
    if let Ok(t) = std::env::var("DCMOD_TOKEN") {
        if !t.trim().is_empty() {
            return Some(t);
        }
    }
    keyring::Entry::new("dcmod", "token")
        .ok()?
        .get_password()
        .ok()
}

struct HoverPrefetch {
    channel_id: String,
    started: Instant,
    sent: bool,
}

struct ActiveReply {
    message_id: String,
    author: String,
}

struct ActiveEdit {
    message_id: String,
}

struct Lightbox {
    url: String,
    title: String,
}

struct Modals {
    settings: bool,
    pins: bool,
    ghost_pings: bool,
    quick_switcher: bool,
    quick_query: String,
    search_open: bool,
    search_query: String,
    gif_picker: bool,
    gif_tab_favorites: bool,
    gif_query: String,
    gif_fav_filter: String,
    emoji_picker: bool,
    emoji_query: String,
    status_menu: bool,
    show_logs: bool,
}

impl Default for Modals {
    fn default() -> Self {
        Self {
            settings: false,
            pins: false,
            ghost_pings: false,
            quick_switcher: false,
            quick_query: String::new(),
            search_open: false,
            search_query: String::new(),
            gif_picker: false,
            gif_tab_favorites: true,
            gif_query: String::new(),
            gif_fav_filter: String::new(),
            emoji_picker: false,
            emoji_query: String::new(),
            status_menu: false,
            show_logs: false,
        }
    }
}

struct App {
    st: Arc<Mutex<State>>,
    cmds: mpsc::UnboundedSender<Cmd>,
    gw_cmds: mpsc::UnboundedSender<GwCmd>,
    voice_cmds: mpsc::UnboundedSender<VoiceCmd>,
    tex: TextureCache,
    guild: Option<String>, // None = DMs
    channel: Option<String>,
    channel_filter: String,
    input: String,
    reply_to: Option<ActiveReply>,
    editing: Option<ActiveEdit>,
    uploads: Vec<PendingUpload>,
    lightbox: Option<Lightbox>,
    revealed_spoilers: HashSet<String>,
    expanded_edits: HashSet<String>,
    hover_prefetch: Option<HoverPrefetch>,
    last_typing_sent: Option<Instant>,
    modals: Modals,
    applied_scale: f32,
    scroll_to_bottom: bool,
    focus_input: bool,
    paste_was_down: bool,
    gif_prefetched: bool,
    gif_fetch_sent: bool,
    muted_guild_count: usize,
    initial_sync_done: bool,
}

impl App {
    fn join_voice_channel(
        &mut self,
        st: &mut State,
        guild_id: String,
        channel_id: String,
        channel_name: String,
    ) {
        if st.voice.connected_channel_id.as_deref() == Some(channel_id.as_str())
            && !matches!(
                st.voice.status,
                VoiceConnectionStatus::Disconnected | VoiceConnectionStatus::Error(_)
            )
        {
            self.select_channel(st, channel_id);
            return;
        }
        let same_guild = st.voice.connected_guild_id.as_deref() == Some(guild_id.as_str())
            && st.voice.connected_channel_id.is_some();
        if !same_guild {
            st.voice.pending_server_token = None;
            st.voice.pending_session_id = None;
        }
        st.voice.connected_guild_id = Some(guild_id.clone());
        st.voice.connected_channel_id = Some(channel_id.clone());
        st.voice.connected_channel_name = Some(channel_name);
        st.voice.status = VoiceConnectionStatus::Signaling;
        st.voice.dave_active = false;
        st.voice.dave_privacy_code = None;
        st.voice.ping_ms = None;
        st.voice.pending_disconnect = false;
        let _ = self.gw_cmds.send(GwCmd::UpdateVoiceState {
            guild_id: Some(guild_id),
            channel_id: Some(channel_id),
            self_mute: st.voice.self_mute,
            self_deaf: st.voice.self_deaf,
        });
    }

    fn disconnect_voice(&mut self, st: &mut State) {
        let leave_guild = st.voice.connected_guild_id.clone();
        if leave_guild.is_some() || st.voice.connected_channel_id.is_some() {
            let _ = self.gw_cmds.send(GwCmd::UpdateVoiceState {
                guild_id: leave_guild,
                channel_id: None,
                self_mute: st.voice.self_mute,
                self_deaf: st.voice.self_deaf,
            });
        }
        let _ = self.voice_cmds.send(VoiceCmd::Disconnect);
        st.voice.connected_guild_id = None;
        st.voice.connected_channel_id = None;
        st.voice.connected_channel_name = None;
        st.voice.pending_session_id = None;
        st.voice.pending_server_token = None;
        st.voice.pending_connect = None;
        st.voice.pending_disconnect = false;
        st.voice.status = VoiceConnectionStatus::Disconnected;
        st.voice.dave_active = false;
        st.voice.dave_privacy_code = None;
        st.voice.ping_ms = None;
        st.voice.input_level = 0.0;
        st.voice.speaking_users.clear();
    }

    fn toggle_voice_mute(&mut self, st: &mut State) {
        let next = !st.voice.self_mute;
        st.voice.self_mute = next;
        if !next && st.voice.self_deaf {
            st.voice.self_deaf = false;
            let _ = self.voice_cmds.send(VoiceCmd::SetDeaf(false));
        }
        let _ = self.voice_cmds.send(VoiceCmd::SetMute(next));
        if st.voice.connected_channel_id.is_some() {
            let _ = self.gw_cmds.send(GwCmd::UpdateVoiceState {
                guild_id: st.voice.connected_guild_id.clone(),
                channel_id: st.voice.connected_channel_id.clone(),
                self_mute: st.voice.self_mute,
                self_deaf: st.voice.self_deaf,
            });
        }
    }

    fn toggle_voice_deaf(&mut self, st: &mut State) {
        let next = !st.voice.self_deaf;
        st.voice.self_deaf = next;
        if next {
            st.voice.self_mute = true;
        }
        let _ = self.voice_cmds.send(VoiceCmd::SetDeaf(next));
        if st.voice.connected_channel_id.is_some() {
            let _ = self.gw_cmds.send(GwCmd::UpdateVoiceState {
                guild_id: st.voice.connected_guild_id.clone(),
                channel_id: st.voice.connected_channel_id.clone(),
                self_mute: st.voice.self_mute,
                self_deaf: st.voice.self_deaf,
            });
        }
    }

    fn push_voice_audio_config(&self, st: &State) {
        let _ = self.voice_cmds.send(VoiceCmd::SetAudioConfig {
            input_device: st.settings.voice_input_device.clone(),
            output_device: st.settings.voice_output_device.clone(),
            input_gain: st.settings.voice_input_gain,
            output_volume: st.settings.voice_output_volume,
            vad_threshold: st.settings.voice_vad_threshold,
        });
    }

    fn select_channel(&mut self, st: &mut State, ch_id: String) {
        let already_loaded = st.messages.contains_key(&ch_id);
        self.channel = Some(ch_id.clone());
        st.active_channel = Some(ch_id.clone());
        st.settings.last_channel = Some(ch_id.clone());
        st.settings.last_guild = self.guild.clone();
        let _ = settings::save_settings(&st.settings);

        // Clear local unread markers and ack latest message.
        let mut ack_msg_id: Option<String> = None;
        for dm in &mut st.dms {
            if dm.id == ch_id {
                dm.unread = false;
                dm.mention_count = 0;
                ack_msg_id = dm.last_message_id.clone();
            }
        }
        for g in &mut st.guilds {
            let mut guild_unread = false;
            let mut guild_mentions = 0u32;
            for sec in &mut g.sections {
                for c in &mut sec.channels {
                    if c.id == ch_id {
                        c.unread = false;
                        c.mention_count = 0;
                        ack_msg_id = c.last_message_id.clone();
                    }
                    guild_unread |= c.unread;
                    guild_mentions += c.mention_count;
                }
            }
            g.unread = guild_unread;
            g.mention_count = guild_mentions;
        }
        if ack_msg_id.is_none() {
            ack_msg_id = st
                .messages
                .get(&ch_id)
                .and_then(|v| v.last())
                .map(|m| m.id.clone());
        }
        if let Some(mid) = ack_msg_id {
            let _ = self.cmds.send(Cmd::Ack {
                channel_id: ch_id.clone(),
                message_id: mid,
            });
        }
        // Always refresh if not yet loaded; if retained in cache, still warm-refresh in background.
        if !already_loaded || st.messages.get(&ch_id).is_some_and(|m| m.is_empty()) {
            let _ = self.cmds.send(Cmd::Load(ch_id));
        }
        self.reply_to = None;
        self.editing = None;
        self.scroll_to_bottom = true;
        self.focus_input = true;
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, st: &mut State) {
        let mut settings_changed = false;
        ctx.input(|i| {
            let ctrl = i.modifiers.command;
            if ctrl && i.key_pressed(egui::Key::K) {
                self.modals.quick_switcher = !self.modals.quick_switcher;
                self.modals.quick_query.clear();
            }
            if ctrl && i.key_pressed(egui::Key::F) {
                self.modals.search_open = !self.modals.search_open;
                if !self.modals.search_open {
                    self.modals.search_query.clear();
                }
            }
            if ctrl && i.key_pressed(egui::Key::Num1) {
                st.settings.show_guilds = !st.settings.show_guilds;
                settings_changed = true;
            }
            if ctrl && i.key_pressed(egui::Key::Num2) {
                st.settings.show_channels = !st.settings.show_channels;
                settings_changed = true;
            }
            if ctrl && i.key_pressed(egui::Key::Num3) {
                st.settings.show_members = !st.settings.show_members;
                settings_changed = true;
            }
            if ctrl && i.key_pressed(egui::Key::Backslash) {
                let any_open = st.settings.show_guilds
                    || st.settings.show_channels
                    || st.settings.show_members;
                if any_open {
                    st.settings.show_guilds = false;
                    st.settings.show_channels = false;
                    st.settings.show_members = false;
                } else {
                    st.settings.show_guilds = true;
                    st.settings.show_channels = true;
                }
                settings_changed = true;
            }
            if i.key_pressed(egui::Key::Escape) {
                if self.lightbox.is_some() {
                    self.lightbox = None;
                } else if self.modals.status_menu {
                    self.modals.status_menu = false;
                } else if self.modals.gif_picker {
                    self.modals.gif_picker = false;
                } else if self.modals.emoji_picker {
                    self.modals.emoji_picker = false;
                } else if self.modals.quick_switcher {
                    self.modals.quick_switcher = false;
                } else if self.modals.settings {
                    self.modals.settings = false;
                } else if self.modals.pins {
                    self.modals.pins = false;
                } else if self.modals.ghost_pings {
                    self.modals.ghost_pings = false;
                } else if self.modals.search_open {
                    self.modals.search_open = false;
                    self.modals.search_query.clear();
                } else if self.editing.is_some() {
                    self.editing = None;
                    self.input.clear();
                } else if self.reply_to.is_some() {
                    self.reply_to = None;
                }
            }
        });
        if settings_changed {
            let _ = settings::save_settings(&st.settings);
        }
    }

    fn toggle_favorite_gif(
        &self,
        st: &mut State,
        url: String,
        src: String,
        width: u32,
        height: u32,
    ) {
        if let Some(idx) = st
            .favorite_gifs
            .iter()
            .position(|g| g.url == url || (!src.is_empty() && g.src == src))
        {
            st.favorite_gifs.remove(idx);
            st.set_toast("Removed GIF from favorites");
        } else {
            let next_order = st
                .favorite_gifs
                .iter()
                .map(|g| g.order)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            let format = if src.to_ascii_lowercase().contains(".mp4")
                || src.to_ascii_lowercase().contains(".webm")
            {
                2
            } else {
                1
            };
            let effective_src = if src.is_empty() { url.clone() } else { src };
            st.favorite_gifs.insert(
                0,
                FavoriteGif {
                    url,
                    src: effective_src,
                    format,
                    width: width.max(1),
                    height: height.max(1),
                    order: next_order,
                },
            );
            st.set_toast("Added GIF to favorites");
        }
        let _ = self.cmds.send(Cmd::SaveFrecency {
            favorites: st.favorite_gifs.clone(),
            raw_proto: st.frecency_proto_raw.clone(),
        });
    }

    fn reload_server_icons(&mut self, st: &mut State) {
        let mut urls = Vec::new();
        for g in &st.guilds {
            if let Some(url) = &g.icon {
                urls.push(url.clone());
            }
        }
        for url in &urls {
            st.images.remove(url);
            self.tex.retry_url(url);
            let _ = self.cmds.send(Cmd::RetryImage(url.clone()));
        }
        let _ = self.cmds.send(Cmd::BackfillGuildIcons);
        st.set_toast(format!("Reloading {} server icons…", urls.len()));
    }

    fn mark_channel_read(&self, st: &mut State, ch_id: &str) {
        let mut ack_msg_id: Option<String> = None;
        for dm in &mut st.dms {
            if dm.id == ch_id {
                dm.unread = false;
                dm.mention_count = 0;
                ack_msg_id = dm.last_message_id.clone();
            }
        }
        for g in &mut st.guilds {
            let mut guild_unread = false;
            let mut guild_mentions = 0u32;
            for sec in &mut g.sections {
                for c in &mut sec.channels {
                    if c.id == ch_id {
                        c.unread = false;
                        c.mention_count = 0;
                        ack_msg_id = c.last_message_id.clone();
                    }
                    guild_unread |= c.unread;
                    guild_mentions += c.mention_count;
                }
            }
            g.unread = guild_unread;
            g.mention_count = guild_mentions;
        }
        if ack_msg_id.is_none() {
            ack_msg_id = st
                .messages
                .get(ch_id)
                .and_then(|v| v.last())
                .map(|m| m.id.clone());
        }
        if let Some(mid) = ack_msg_id {
            let _ = self.cmds.send(Cmd::Ack {
                channel_id: ch_id.to_string(),
                message_id: mid,
            });
        }
    }

    fn mark_guild_read(&self, st: &mut State, guild_id: &str) {
        let mut acks: Vec<(String, String)> = Vec::new();
        if let Some(g) = st.guilds.iter_mut().find(|g| g.id == guild_id) {
            for sec in &mut g.sections {
                for c in &mut sec.channels {
                    if c.unread || c.mention_count > 0 {
                        if let Some(mid) = c.last_message_id.clone() {
                            acks.push((c.id.clone(), mid));
                        }
                    }
                    c.unread = false;
                    c.mention_count = 0;
                }
            }
            g.unread = false;
            g.mention_count = 0;
        }
        for (channel_id, message_id) in acks {
            let _ = self.cmds.send(Cmd::Ack {
                channel_id,
                message_id,
            });
        }
        st.set_toast("Marked server as read");
    }

    fn build_resolve_maps(
        st: &State,
        guild_id: Option<&str>,
    ) -> (
        HashMap<String, String>,
        HashMap<String, String>,
        HashMap<String, (String, Option<[u8; 3]>)>,
    ) {
        let mut users = HashMap::with_capacity(st.users.len() + 1);
        for (id, u) in &st.users {
            users.insert(id.clone(), u.display_name().to_string());
        }
        if let Some(me) = &st.me {
            users.insert(me.id.clone(), me.display_name().to_string());
        }
        let mut channels = HashMap::new();
        let mut roles = HashMap::new();
        if let Some(gid) = guild_id {
            if let Some(g) = st.guilds.iter().find(|g| g.id == gid) {
                for (uid, m) in &g.members {
                    if let Some(nick) = &m.nick {
                        if !nick.is_empty() {
                            users.insert(uid.clone(), nick.clone());
                        }
                    }
                }
                for sec in &g.sections {
                    for c in &sec.channels {
                        channels.insert(c.id.clone(), c.name.clone());
                    }
                }
                for (rid, r) in &g.roles {
                    roles.insert(rid.clone(), (r.name.clone(), r.rgb()));
                }
            }
        }
        (users, channels, roles)
    }

    fn apply_media_actions(
        &mut self,
        st: &mut State,
        ch_id: Option<&str>,
        actions: Vec<MediaAction>,
    ) {
        for act in actions {
            match act {
                MediaAction::OpenLightbox { url, title } => {
                    self.lightbox = Some(Lightbox { url, title });
                }
                MediaAction::OpenUrl(url) => rest::open_url(&url),
                MediaAction::CopyImage { url, label } => {
                    let _ = self.cmds.send(Cmd::CopyImageUrl { url, label });
                }
                MediaAction::CopyText { text, label } => match rest::copy_text(&text) {
                    Ok(()) => st.set_toast(format!("Copied {label}")),
                    Err(e) => st.set_toast(format!("Copy failed: {e}")),
                },
                MediaAction::ToggleReaction {
                    message_id,
                    emoji,
                    add,
                } => {
                    if let Some(ch) = ch_id {
                        let _ = self.cmds.send(Cmd::ToggleReaction {
                            channel_id: ch.to_string(),
                            message_id,
                            emoji,
                            add,
                        });
                    }
                }
                MediaAction::FavoriteGif {
                    url,
                    src,
                    width,
                    height,
                } => {
                    self.toggle_favorite_gif(st, url, src, width, height);
                }
            }
        }
    }

    fn pick_upload_files(&mut self) {
        if let Some(paths) = rfd::FileDialog::new().pick_files() {
            for path in paths {
                if let Some(up) = upload_from_path(&path) {
                    self.uploads.push(up);
                }
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let st_arc = self.st.clone();
        let mut st_guard = st_arc.lock().unwrap();
        let st = &mut *st_guard;

        // Auto-mute every server (re-runs when new guilds appear).
        if st.connected && st.guilds.len() > self.muted_guild_count {
            self.muted_guild_count = st.guilds.len();
            let ids = st.guilds.iter().map(|g| g.id.clone()).collect();
            let _ = self.cmds.send(Cmd::MuteGuilds(ids));
        }

        // Favorited GIFs: fetch the list at startup and warm the first previews.
        if !self.gif_prefetched {
            if st.frecency_loaded {
                for gif in st.favorite_gifs.iter().take(40) {
                    let _ = self.cmds.send(Cmd::Image(gif_preview_image_url(&gif.url, &gif.src)));
                }
                self.gif_prefetched = true;
            } else if !self.gif_fetch_sent {
                self.gif_fetch_sent = true;
                let _ = self.cmds.send(Cmd::FetchFrecency);
            }
        }

        // Re-apply theme if UI scale changed.
        if (st.settings.ui_scale - self.applied_scale).abs() > 0.01 {
            self.applied_scale = st.settings.ui_scale;
            theme::apply_discord_theme(ctx, self.applied_scale);
        }

        // One-shot post-READY sync: backfill server icons via REST and load favorited GIFs.
        if st.connected && !self.initial_sync_done {
            self.initial_sync_done = true;
            let _ = self.cmds.send(Cmd::BackfillGuildIcons);
            let _ = self.cmds.send(Cmd::FetchFrecency);
        }

        // Restore last channel once guilds/DMs arrive after initial READY.
        if self.channel.is_none() {
            if let Some(last_g) = st.settings.last_guild.clone() {
                if st.guilds.iter().any(|g| g.id == last_g) {
                    self.guild = Some(last_g);
                }
            }
            if let Some(last_ch) = st.settings.last_channel.clone() {
                if st.channel_name(&last_ch).is_some() {
                    self.select_channel(st, last_ch);
                }
            }
        }

        self.handle_shortcuts(ctx, st);

        // Expire old typing indicators.
        let now = Instant::now();
        for list in st.typing.values_mut() {
            list.retain(|t| t.expires_at > now);
        }

        // Handle delayed hover-prefetch (~150ms sustained hover).
        if st.settings.hover_prefetch {
            if let Some(hp) = &mut self.hover_prefetch {
                if !hp.sent && hp.started.elapsed().as_millis() >= 150 {
                    if !st.messages.contains_key(&hp.channel_id) {
                        let _ = self.cmds.send(Cmd::Load(hp.channel_id.clone()));
                    }
                    hp.sent = true;
                }
            }
        }

        // Keep speaking rings animated until they naturally expire.
        if !st.voice.speaking_users.is_empty() {
            st.voice
                .speaking_users
                .retain(|_, t| t.elapsed().as_millis() < 450);
            if !st.voice.speaking_users.is_empty() {
                ctx.request_repaint_after(std::time::Duration::from_millis(120));
            }
        }

        let mut pick_channel: Option<String> = None;
        let mut pick_guild: Option<Option<String>> = None;
        let mut close_dm_id: Option<String> = None;
        let mut save_settings_flag = false;
        let mut media_actions: Vec<MediaAction> = Vec::new();
        let mut hovered_any_channel = false;
        let mut join_voice: Option<(String, String, String)> = None;
        let mut do_disconnect_voice = false;
        let mut do_toggle_mute = false;
        let mut do_toggle_deaf = false;
        let mut voice_cfg_changed = false;
        let mut refresh_audio_devices = false;
        let mut voice_user_vol_changes: Vec<(String, f32)> = Vec::new();
        let mut voice_user_mute_changes: Vec<(String, bool)> = Vec::new();
        let mut mark_guild_read_id: Option<String> = None;
        let mut mark_channel_read_id: Option<String> = None;
        let mut reload_icons_now = false;
        let mut toggle_folder_key: Option<String> = None;
        let mut set_my_status: Option<PresenceStatus> = None;
        let mut toggle_fav_gif: Option<(String, String, u32, u32)> = None;
        let mut send_gif_url: Option<String> = None;
        let mut insert_emoji_text: Option<String> = None;

        // ===================== TOP BAR (SIDEBAR TOGGLES + CHANNEL HEADER + TOOLS) =====================
        egui::TopBottomPanel::top("top_bar")
            .exact_height(40.0)
            .frame(egui::Frame::new().fill(theme::BG_CHAT).inner_margin(egui::Margin::symmetric(10, 6)))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    // Sidebar hide/show buttons.
                    let g_btn = ui
                        .add(egui::Button::selectable(st.settings.show_guilds, "Servers"))
                        .on_hover_text("Toggle Servers rail (Ctrl+1)");
                    if g_btn.clicked() {
                        st.settings.show_guilds = !st.settings.show_guilds;
                        save_settings_flag = true;
                    }
                    let c_btn = ui
                        .add(egui::Button::selectable(st.settings.show_channels, "Channels"))
                        .on_hover_text("Toggle Channels sidebar (Ctrl+2)");
                    if c_btn.clicked() {
                        st.settings.show_channels = !st.settings.show_channels;
                        save_settings_flag = true;
                    }
                    let m_btn = ui
                        .add(egui::Button::selectable(st.settings.show_members, "Members"))
                        .on_hover_text("Toggle Members sidebar (Ctrl+3)");
                    if m_btn.clicked() {
                        st.settings.show_members = !st.settings.show_members;
                        save_settings_flag = true;
                    }
                    let zen = !st.settings.show_guilds
                        && !st.settings.show_channels
                        && !st.settings.show_members;
                    if ui
                        .add(egui::Button::selectable(zen, "Zen"))
                        .on_hover_text("Hide/restore all sidebars (Ctrl+\\)")
                        .clicked()
                    {
                        if zen {
                            st.settings.show_guilds = true;
                            st.settings.show_channels = true;
                        } else {
                            st.settings.show_guilds = false;
                            st.settings.show_channels = false;
                            st.settings.show_members = false;
                        }
                        save_settings_flag = true;
                    }

                    ui.separator();

                    // Active channel title + topic.
                    if let Some(ch_id) = &self.channel {
                        let (title, topic) = find_channel_header(st, ch_id);
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .color(theme::TEXT_PRIMARY)
                                .size(14.5),
                        );
                        if let Some(t) = topic {
                            if !t.is_empty() {
                                ui.separator();
                                let clipped = truncate_chars(&t, 72);
                                ui.label(egui::RichText::new(clipped).color(theme::TEXT_MUTED).small())
                                    .on_hover_text(t);
                            }
                        }
                    } else {
                        ui.label(
                            egui::RichText::new("DCMod Native v2")
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                    }

                    // Right-aligned toolbar buttons.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("⚙")
                            .on_hover_text("DCMod v2 Settings")
                            .clicked()
                        {
                            self.modals.settings = !self.modals.settings;
                        }
                        if ui
                            .button("Switch")
                            .on_hover_text("Quick Switcher (Ctrl+K)")
                            .clicked()
                        {
                            self.modals.quick_switcher = true;
                            self.modals.quick_query.clear();
                        }
                        if ui
                            .add(egui::Button::selectable(self.modals.search_open, "Search"))
                            .on_hover_text("Search loaded messages (Ctrl+F)")
                            .clicked()
                        {
                            self.modals.search_open = !self.modals.search_open;
                            if !self.modals.search_open {
                                self.modals.search_query.clear();
                            }
                        }
                        if self.channel.is_some()
                            && ui
                                .add(egui::Button::selectable(self.modals.pins, "Pins"))
                                .on_hover_text("Pinned messages")
                                .clicked()
                        {
                            self.modals.pins = !self.modals.pins;
                            if self.modals.pins {
                                if let Some(ch) = &self.channel {
                                    let _ = self.cmds.send(Cmd::LoadPins(ch.clone()));
                                }
                            }
                        }
                        let gp_count = st.ghost_pings.len();
                        let gp_label = if gp_count > 0 {
                            egui::RichText::new(format!("Ghost Pings ({gp_count})"))
                                .color(theme::GHOST_ORANGE)
                                .strong()
                        } else {
                            egui::RichText::new("Ghost Pings").color(theme::TEXT_MUTED)
                        };
                        if ui
                            .add(egui::Button::selectable(self.modals.ghost_pings, gp_label))
                            .on_hover_text("Deleted messages that @mentioned you")
                            .clicked()
                        {
                            self.modals.ghost_pings = !self.modals.ghost_pings;
                        }
                    });
                });
            });

        // ===================== LEFT SERVER RAIL =====================
        if st.settings.show_guilds {
            egui::SidePanel::left("guild_rail")
                .exact_width(68.0)
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG_RAIL)
                        .inner_margin(egui::Margin::symmetric(8, 8)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("guild_rail_scroll")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            ui.vertical_centered(|ui| {
                                ui.spacing_mut().item_spacing.y = 8.0;

                                // Direct Messages home button.
                                let dm_selected = self.guild.is_none();
                                let dm_mentions: u32 =
                                    st.dms.iter().map(|d| d.mention_count).sum();
                                let dm_fill = if dm_selected {
                                    theme::BLURPLE
                                } else {
                                    theme::BG_SIDEBAR
                                };
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::vec2(44.0, 44.0),
                                    egui::Sense::click(),
                                );
                                let rounding = if dm_selected || resp.hovered() {
                                    14.0
                                } else {
                                    22.0
                                };
                                ui.painter().rect_filled(rect, rounding, dm_fill);
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "DM",
                                    egui::FontId::proportional(14.0),
                                    theme::TEXT_PRIMARY,
                                );
                                if dm_selected {
                                    paint_rail_pill(ui.painter(), rect, 32.0);
                                }
                                if dm_mentions > 0 {
                                    paint_corner_badge(ui.painter(), rect, dm_mentions);
                                }
                                if resp.on_hover_text("Direct Messages").clicked() {
                                    pick_guild = Some(None);
                                }

                                ui.separator();

                                let active_guild = self.guild.as_deref();
                                let voice_guild = st.voice.connected_guild_id.as_deref();
                                let mut rendered_guilds: HashSet<&str> = HashSet::new();

                                // Render guild folders (collapsible) when present, then any remaining guilds.
                                for (f_idx, folder) in st.guild_folders.iter().enumerate() {
                                    let folder_guilds: Vec<&model::Guild> = folder
                                        .guild_ids
                                        .iter()
                                        .filter_map(|gid| st.guilds.iter().find(|g| &g.id == gid))
                                        .collect();
                                    if folder_guilds.is_empty() {
                                        continue;
                                    }
                                    let is_real_folder =
                                        folder_guilds.len() > 1 || folder.id.is_some();
                                    if !is_real_folder {
                                        let g = folder_guilds[0];
                                        rendered_guilds.insert(g.id.as_str());
                                        draw_guild_rail_icon(
                                            ui,
                                            ctx,
                                            &mut self.tex,
                                            &st.images,
                                            &self.cmds,
                                            g,
                                            active_guild == Some(g.id.as_str()),
                                            voice_guild == Some(g.id.as_str()),
                                            &mut pick_guild,
                                            &mut mark_guild_read_id,
                                            &mut reload_icons_now,
                                            &mut media_actions,
                                        );
                                        continue;
                                    }

                                    let f_key = folder
                                        .id
                                        .clone()
                                        .unwrap_or_else(|| format!("folder_{f_idx}"));
                                    let collapsed =
                                        st.settings.collapsed_folders.contains(&f_key);
                                    let tint = folder
                                        .color
                                        .filter(|&c| c != 0)
                                        .map(|c| {
                                            egui::Color32::from_rgba_unmultiplied(
                                                ((c >> 16) & 0xff) as u8,
                                                ((c >> 8) & 0xff) as u8,
                                                (c & 0xff) as u8,
                                                72,
                                            )
                                        })
                                        .unwrap_or(theme::BG_SIDEBAR);
                                    let folder_mentions: u32 =
                                        folder_guilds.iter().map(|g| g.mention_count).sum();
                                    let folder_unread = folder_guilds.iter().any(|g| g.unread);
                                    let folder_voice = folder_guilds
                                        .iter()
                                        .any(|g| voice_guild == Some(g.id.as_str()));
                                    let folder_tip = folder
                                        .name
                                        .as_deref()
                                        .filter(|s| !s.is_empty())
                                        .map(|s| format!("{s} ({})", folder_guilds.len()))
                                        .unwrap_or_else(|| {
                                            format!("Folder ({} servers)", folder_guilds.len())
                                        });

                                    for g in &folder_guilds {
                                        rendered_guilds.insert(g.id.as_str());
                                    }

                                    if collapsed {
                                        let (rect, resp) = ui.allocate_exact_size(
                                            egui::vec2(44.0, 44.0),
                                            egui::Sense::click(),
                                        );
                                        ui.painter().rect_filled(rect, 14.0, tint);
                                        ui.painter().text(
                                            rect.center(),
                                            egui::Align2::CENTER_CENTER,
                                            format!("📁{}", folder_guilds.len()),
                                            egui::FontId::proportional(12.5),
                                            theme::TEXT_PRIMARY,
                                        );
                                        if folder_unread {
                                            paint_rail_pill(ui.painter(), rect, 8.0);
                                        }
                                        if folder_mentions > 0 {
                                            paint_corner_badge(
                                                ui.painter(),
                                                rect,
                                                folder_mentions,
                                            );
                                        }
                                        if folder_voice {
                                            paint_voice_corner_badge(ui.painter(), rect);
                                        }
                                        if resp.on_hover_text(folder_tip).clicked() {
                                            toggle_folder_key = Some(f_key);
                                        }
                                    } else {
                                        egui::Frame::new()
                                            .fill(tint)
                                            .corner_radius(16.0)
                                            .inner_margin(egui::Margin::symmetric(3, 4))
                                            .show(ui, |ui| {
                                                ui.vertical_centered(|ui| {
                                                    ui.spacing_mut().item_spacing.y = 6.0;
                                                    let (frect, fresp) = ui.allocate_exact_size(
                                                        egui::vec2(38.0, 22.0),
                                                        egui::Sense::click(),
                                                    );
                                                    ui.painter().text(
                                                        frect.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        "▾ 📁",
                                                        egui::FontId::proportional(11.0),
                                                        theme::TEXT_MUTED,
                                                    );
                                                    if fresp.on_hover_text(folder_tip).clicked() {
                                                        toggle_folder_key = Some(f_key);
                                                    }
                                                    for g in &folder_guilds {
                                                        draw_guild_rail_icon(
                                                            ui,
                                                            ctx,
                                                            &mut self.tex,
                                                            &st.images,
                                                            &self.cmds,
                                                            g,
                                                            active_guild == Some(g.id.as_str()),
                                                            voice_guild == Some(g.id.as_str()),
                                                            &mut pick_guild,
                                                            &mut mark_guild_read_id,
                                                            &mut reload_icons_now,
                                                            &mut media_actions,
                                                        );
                                                    }
                                                });
                                            });
                                    }
                                }

                                // Render any guilds not included in guild_folders.
                                for g in &st.guilds {
                                    if rendered_guilds.contains(g.id.as_str()) {
                                        continue;
                                    }
                                    draw_guild_rail_icon(
                                        ui,
                                        ctx,
                                        &mut self.tex,
                                        &st.images,
                                        &self.cmds,
                                        g,
                                        active_guild == Some(g.id.as_str()),
                                        voice_guild == Some(g.id.as_str()),
                                        &mut pick_guild,
                                        &mut mark_guild_read_id,
                                        &mut reload_icons_now,
                                        &mut media_actions,
                                    );
                                }
                            });
                        });
                });
        }

        // ===================== CHANNEL / DM SIDEBAR =====================
        if st.settings.show_channels {
            let chan_title = match &self.guild {
                None => "Direct Messages".to_string(),
                Some(id) => st
                    .guilds
                    .iter()
                    .find(|g| &g.id == id)
                    .map(|g| g.name.clone())
                    .unwrap_or_default(),
            };
            egui::SidePanel::left("channel_sidebar")
                .default_width(232.0)
                .width_range(160.0..=360.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG_SIDEBAR)
                        .inner_margin(egui::Margin::ZERO),
                )
                .show(ctx, |ui| {
                    // Bottom user + status dock (with quick Mute & Deafen toggles).
                    egui::TopBottomPanel::bottom("user_dock")
                        .exact_height(52.0)
                        .frame(
                            egui::Frame::new()
                                .fill(theme::BG_RAIL)
                                .inner_margin(egui::Margin::symmetric(8, 6)),
                        )
                        .show_inside(ui, |ui| {
                            ui.horizontal_centered(|ui| {
                                let (my_name, my_avatar) = match &st.me {
                                    Some(u) => (u.display_name().to_string(), u.avatar_url(64)),
                                    None => ("Offline".to_string(), None),
                                };
                                let dot = if st.connected {
                                    Some(st.my_status)
                                } else {
                                    Some(PresenceStatus::Idle)
                                };
                                let av_resp = media::draw_avatar(
                                    ui,
                                    ctx,
                                    &mut self.tex,
                                    &st.images,
                                    &self.cmds,
                                    my_avatar.as_deref(),
                                    &my_name,
                                    32.0,
                                    dot,
                                );
                                if av_resp.on_hover_text("Change online status").clicked() {
                                    self.modals.status_menu = !self.modals.status_menu;
                                }
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&my_name)
                                                .strong()
                                                .color(theme::TEXT_PRIMARY)
                                                .size(12.5),
                                        )
                                        .truncate(),
                                    );
                                    let status_txt = if !st.connected {
                                        "Connecting…"
                                    } else {
                                        match st.my_status {
                                            PresenceStatus::Online => "Online ▾",
                                            PresenceStatus::Idle => "Idle ▾",
                                            PresenceStatus::Dnd => "Do Not Disturb ▾",
                                            PresenceStatus::Offline => "Invisible ▾",
                                        }
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(status_txt)
                                                    .color(if st.connected {
                                                        theme::TEXT_MUTED
                                                    } else {
                                                        theme::GHOST_ORANGE
                                                    })
                                                    .small(),
                                            )
                                            .frame(false),
                                        )
                                        .on_hover_text(format!("{} (click to change status)", st.status))
                                        .clicked()
                                    {
                                        self.modals.status_menu = !self.modals.status_menu;
                                    }
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 3.0;
                                        let deaf_txt = egui::RichText::new("🎧")
                                            .size(13.0)
                                            .color(if st.voice.self_deaf {
                                                theme::SNIPE_RED
                                            } else {
                                                theme::TEXT_PRIMARY
                                            });
                                        if ui
                                            .add(
                                                egui::Button::new(deaf_txt).fill(
                                                    if st.voice.self_deaf {
                                                        theme::SNIPE_RED_BG
                                                    } else {
                                                        egui::Color32::TRANSPARENT
                                                    },
                                                ),
                                            )
                                            .on_hover_text(if st.voice.self_deaf {
                                                "Undeafen"
                                            } else {
                                                "Deafen"
                                            })
                                            .clicked()
                                        {
                                            do_toggle_deaf = true;
                                        }
                                        let mute_icon = if st.voice.self_mute { "🔇" } else { "🎤" };
                                        let mute_txt = egui::RichText::new(mute_icon)
                                            .size(13.0)
                                            .color(if st.voice.self_mute {
                                                theme::SNIPE_RED
                                            } else {
                                                theme::TEXT_PRIMARY
                                            });
                                        if ui
                                            .add(
                                                egui::Button::new(mute_txt).fill(
                                                    if st.voice.self_mute {
                                                        theme::SNIPE_RED_BG
                                                    } else {
                                                        egui::Color32::TRANSPARENT
                                                    },
                                                ),
                                            )
                                            .on_hover_text(if st.voice.self_mute {
                                                "Unmute"
                                            } else {
                                                "Mute"
                                            })
                                            .clicked()
                                        {
                                            do_toggle_mute = true;
                                        }
                                    },
                                );
                            });
                        });

                    // Active Voice Connection panel docked directly above User Dock.
                    if st.voice.connected_channel_id.is_some()
                        || !matches!(st.voice.status, VoiceConnectionStatus::Disconnected)
                    {
                        egui::TopBottomPanel::bottom("voice_panel")
                            .frame(
                                egui::Frame::new()
                                    .fill(theme::BG_RAIL)
                                    .stroke(egui::Stroke::new(1.0, theme::BG_INPUT))
                                    .inner_margin(egui::Margin::symmetric(8, 6)),
                            )
                            .show_inside(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;
                                ui.horizontal(|ui| {
                                    let (status_txt, status_col, err_tip) = match &st.voice.status {
                                        VoiceConnectionStatus::Connected => {
                                            ("Voice Connected", theme::ONLINE, None)
                                        }
                                        VoiceConnectionStatus::Connecting => {
                                            ("Connecting…", theme::IDLE, None)
                                        }
                                        VoiceConnectionStatus::Signaling => {
                                            ("Signaling…", theme::IDLE, None)
                                        }
                                        VoiceConnectionStatus::Error(e) => {
                                            ("Voice Error", theme::SNIPE_RED, Some(e.clone()))
                                        }
                                        VoiceConnectionStatus::Disconnected => {
                                            ("Disconnected", theme::TEXT_MUTED, None)
                                        }
                                    };
                                    let lbl = ui.label(
                                        egui::RichText::new(status_txt)
                                            .strong()
                                            .small()
                                            .color(status_col),
                                    );
                                    if let Some(tip) = err_tip {
                                        lbl.on_hover_text(tip);
                                    }
                                    if let Some(ms) = st.voice.ping_ms {
                                        ui.label(
                                            egui::RichText::new(format!("{ms}ms"))
                                                .small()
                                                .color(theme::TEXT_MUTED),
                                        );
                                    }
                                    if st.voice.dave_active {
                                        let tip = st
                                            .voice
                                            .dave_privacy_code
                                            .as_deref()
                                            .map(|c| format!("DAVE E2EE active · Code: {c}"))
                                            .unwrap_or_else(|| "DAVE End-to-End Encrypted".into());
                                        ui.label(
                                            egui::RichText::new("🔒")
                                                .small()
                                                .color(theme::ONLINE),
                                        )
                                        .on_hover_text(tip);
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        egui::RichText::new("Leave")
                                                            .small()
                                                            .strong()
                                                            .color(theme::TEXT_PRIMARY),
                                                    )
                                                    .fill(theme::SNIPE_RED),
                                                )
                                                .on_hover_text("Disconnect from voice")
                                                .clicked()
                                            {
                                                do_disconnect_voice = true;
                                            }
                                        },
                                    );
                                });
                                if let Some(ch_id) = st.voice.connected_channel_id.clone() {
                                    let ch_name = st
                                        .voice
                                        .connected_channel_name
                                        .clone()
                                        .unwrap_or_else(|| ch_id.clone());
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(format!("🔊 {ch_name}"))
                                                    .small()
                                                    .color(theme::TEXT_MUTED),
                                            )
                                            .frame(false)
                                            .truncate(),
                                        )
                                        .on_hover_text("Open voice text chat")
                                        .clicked()
                                    {
                                        pick_channel = Some(ch_id);
                                    }
                                }
                                draw_mic_meter(
                                    ui,
                                    if st.voice.self_mute {
                                        0.0
                                    } else {
                                        st.voice.input_level
                                    },
                                    st.settings.voice_vad_threshold,
                                );
                            });
                    }

                    // Sidebar top title + quick filter.
                    egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(&chan_title)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY)
                                    .size(15.0),
                            );
                            ui.add_space(4.0);
                            ui.add(
                                egui::TextEdit::singleline(&mut self.channel_filter)
                                    .hint_text("Filter channels…")
                                    .desired_width(ui.available_width()),
                            );
                        });
                    ui.separator();

                    let filter_lc = self.channel_filter.trim().to_ascii_lowercase();
                    let me_id_str = st.me.as_ref().map(|u| u.id.as_str());

                    egui::ScrollArea::vertical()
                        .id_salt("channel_list_scroll")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .inner_margin(egui::Margin::symmetric(6, 4))
                                .show(ui, |ui| {
                                    match &self.guild {
                                        None => {
                                            for dm in &st.dms {
                                                if !filter_lc.is_empty()
                                                    && !dm
                                                        .name
                                                        .to_ascii_lowercase()
                                                        .contains(&filter_lc)
                                                {
                                                    continue;
                                                }
                                                let sel =
                                                    self.channel.as_deref() == Some(&dm.id);
                                                let status = dm
                                                    .recipient_id
                                                    .as_ref()
                                                    .and_then(|uid| st.presences.get(uid).copied());
                                                let row_resp = draw_dm_row(
                                                    ui,
                                                    ctx,
                                                    &mut self.tex,
                                                    &st.images,
                                                    &self.cmds,
                                                    dm,
                                                    sel,
                                                    status,
                                                    &mut close_dm_id,
                                                    &mut mark_channel_read_id,
                                                    &mut media_actions,
                                                );
                                                if row_resp.clicked() {
                                                    pick_channel = Some(dm.id.clone());
                                                }
                                                if row_resp.hovered() {
                                                    hovered_any_channel = true;
                                                    track_hover_prefetch(
                                                        &mut self.hover_prefetch,
                                                        &dm.id,
                                                    );
                                                }
                                            }
                                        }
                                        Some(gid) => {
                                            if let Some(g) =
                                                st.guilds.iter().find(|g| &g.id == gid)
                                            {
                                                let mut toggle_cat: Option<String> = None;
                                                for sec in &g.sections {
                                                    let cat_key = sec
                                                        .id
                                                        .as_deref()
                                                        .or(sec.name.as_deref())
                                                        .map(|k| format!("{gid}:{k}"));
                                                    let collapsed = cat_key.as_ref().is_some_and(
                                                        |k| {
                                                            st.settings
                                                                .collapsed_categories
                                                                .contains(k)
                                                        },
                                                    );
                                                    let matching: Vec<&Chan> = sec
                                                        .channels
                                                        .iter()
                                                        .filter(|c| {
                                                            filter_lc.is_empty()
                                                                || c.name
                                                                    .to_ascii_lowercase()
                                                                    .contains(&filter_lc)
                                                        })
                                                        .collect();
                                                    if matching.is_empty() && !filter_lc.is_empty()
                                                    {
                                                        continue;
                                                    }
                                                    if let Some(name) = &sec.name {
                                                        ui.add_space(6.0);
                                                        let arrow =
                                                            if collapsed && filter_lc.is_empty() {
                                                                "▸"
                                                            } else {
                                                                "▾"
                                                            };
                                                        let header = ui.add(
                                                            egui::Button::new(
                                                                egui::RichText::new(format!(
                                                                    "{arrow} {name}"
                                                                ))
                                                                .color(theme::TEXT_MUTED)
                                                                .small()
                                                                .strong(),
                                                            )
                                                            .frame(false),
                                                        );
                                                        if header.clicked() {
                                                            if let Some(k) = cat_key {
                                                                toggle_cat = Some(k);
                                                            }
                                                        }
                                                    }
                                                    if collapsed && filter_lc.is_empty() {
                                                        continue;
                                                    }
                                                    for c in matching {
                                                        let sel = self.channel.as_deref()
                                                            == Some(&c.id);
                                                        let voice_connected = st
                                                            .voice
                                                            .connected_channel_id
                                                            .as_deref()
                                                            == Some(c.id.as_str());
                                                        let mut open_voice_text = false;
                                                        let mut ctx_join_voice = false;
                                                        let resp = draw_guild_channel_row(
                                                            ui,
                                                            c,
                                                            sel,
                                                            voice_connected,
                                                            &mut open_voice_text,
                                                            &mut ctx_join_voice,
                                                            &mut mark_channel_read_id,
                                                            &mut media_actions,
                                                        );
                                                        if open_voice_text {
                                                            pick_channel = Some(c.id.clone());
                                                        } else if ctx_join_voice
                                                            || (resp.clicked()
                                                                && c.kind == ChanKind::Voice)
                                                        {
                                                            join_voice = Some((
                                                                gid.clone(),
                                                                c.id.clone(),
                                                                c.name.clone(),
                                                            ));
                                                        } else if resp.clicked()
                                                            && c.kind.is_text_readable()
                                                        {
                                                            pick_channel = Some(c.id.clone());
                                                        }
                                                        if resp.hovered()
                                                            && c.kind.is_text_readable()
                                                        {
                                                            hovered_any_channel = true;
                                                            track_hover_prefetch(
                                                                &mut self.hover_prefetch,
                                                                &c.id,
                                                            );
                                                        }
                                                        if c.kind == ChanKind::Voice {
                                                            if let Some(vmembers) =
                                                                st.voice.members.get(&c.id)
                                                            {
                                                                for vm in vmembers {
                                                                    let u =
                                                                        st.users.get(&vm.user_id);
                                                                    let gm =
                                                                        g.members.get(&vm.user_id);
                                                                    let name = gm
                                                                        .and_then(|m| {
                                                                            m.nick.as_deref()
                                                                        })
                                                                        .filter(|s| !s.is_empty())
                                                                        .or_else(|| {
                                                                            u.map(|u| {
                                                                                u.display_name()
                                                                            })
                                                                        })
                                                                        .unwrap_or(&vm.user_id);
                                                                    let srv_av = gm.and_then(|m| {
                                                                        model::server_avatar_url_sized(
                                                                            gid,
                                                                            &vm.user_id,
                                                                            m.guild_avatar_hash
                                                                                .as_deref(),
                                                                            64,
                                                                        )
                                                                    });
                                                                    let srv_hires = gm.and_then(|m| {
                                                                        model::server_avatar_url_sized(
                                                                            gid,
                                                                            &vm.user_id,
                                                                            m.guild_avatar_hash
                                                                                .as_deref(),
                                                                            1024,
                                                                        )
                                                                    });
                                                                    let glob_av = u.and_then(|u| {
                                                                        u.avatar_url(64)
                                                                    });
                                                                    let glob_hires = u.and_then(|u| {
                                                                        u.avatar_url(1024)
                                                                    });
                                                                    let av_url = srv_av
                                                                        .as_deref()
                                                                        .or(glob_av.as_deref());
                                                                    let speaking = st
                                                                        .voice
                                                                        .is_speaking(&vm.user_id);
                                                                    let is_self = me_id_str
                                                                        == Some(vm.user_id.as_str());
                                                                    let cur_vol = st
                                                                        .settings
                                                                        .voice_user_volumes
                                                                        .get(&vm.user_id)
                                                                        .copied()
                                                                        .unwrap_or(1.0);
                                                                    let cur_local_mute = st
                                                                        .settings
                                                                        .voice_user_muted
                                                                        .contains(&vm.user_id);

                                                                    let row_out = egui::Frame::new()
                                                                        .corner_radius(4.0)
                                                                        .inner_margin(
                                                                            egui::Margin::symmetric(
                                                                                4, 2,
                                                                            ),
                                                                        )
                                                                        .show(ui, |ui| {
                                                                            ui.set_width(
                                                                                ui.available_width(),
                                                                            );
                                                                            ui.horizontal(|ui| {
                                                                                ui.add_space(16.0);
                                                                                let av_resp =
                                                                                    media::draw_avatar(
                                                                                        ui,
                                                                                        ctx,
                                                                                        &mut self.tex,
                                                                                        &st.images,
                                                                                        &self.cmds,
                                                                                        av_url,
                                                                                        name,
                                                                                        20.0,
                                                                                        None,
                                                                                    );
                                                                                if speaking {
                                                                                    ui.painter()
                                                                                        .circle_stroke(
                                                                                            av_resp
                                                                                                .rect
                                                                                                .center(),
                                                                                            11.0,
                                                                                            egui::Stroke::new(
                                                                                                2.0,
                                                                                                theme::ONLINE,
                                                                                            ),
                                                                                        );
                                                                                }
                                                                                ui.add(
                                                                                    egui::Label::new(
                                                                                        egui::RichText::new(
                                                                                            name,
                                                                                        )
                                                                                        .small()
                                                                                        .color(if speaking {
                                                                                            theme::TEXT_PRIMARY
                                                                                        } else {
                                                                                            theme::TEXT_MUTED
                                                                                        }),
                                                                                    )
                                                                                    .truncate(),
                                                                                );
                                                                                if cur_local_mute {
                                                                                    ui.label(
                                                                                        egui::RichText::new("🔕")
                                                                                            .small()
                                                                                            .color(theme::GHOST_ORANGE),
                                                                                    )
                                                                                    .on_hover_text("Muted for you");
                                                                                } else if !is_self
                                                                                    && (cur_vol - 1.0).abs()
                                                                                        > 0.02
                                                                                {
                                                                                    ui.label(
                                                                                        egui::RichText::new(format!(
                                                                                            "{}%",
                                                                                            (cur_vol * 100.0).round() as i32
                                                                                        ))
                                                                                        .small()
                                                                                        .color(theme::TEXT_FAINT),
                                                                                    );
                                                                                }
                                                                                if vm.self_mute
                                                                                    || vm.mute
                                                                                {
                                                                                    ui.label(
                                                                                        egui::RichText::new("🔇")
                                                                                            .small()
                                                                                            .color(
                                                                                                theme::SNIPE_RED,
                                                                                            ),
                                                                                    );
                                                                                }
                                                                                if vm.self_deaf
                                                                                    || vm.deaf
                                                                                {
                                                                                    ui.label(
                                                                                        egui::RichText::new("🎧")
                                                                                            .small()
                                                                                            .color(
                                                                                                theme::SNIPE_RED,
                                                                                            ),
                                                                                    );
                                                                                }
                                                                            });
                                                                        });
                                                                    let row_interact = ui.interact(
                                                                        row_out.response.rect,
                                                                        ui.id().with((
                                                                            "voice_member",
                                                                            &c.id,
                                                                            &vm.user_id,
                                                                        )),
                                                                        egui::Sense::click(),
                                                                    );
                                                                    if row_interact.hovered() {
                                                                        ui.painter().rect_filled(
                                                                            row_out.response.rect,
                                                                            4.0,
                                                                            egui::Color32::from_white_alpha(12),
                                                                        );
                                                                    }
                                                                    row_interact.context_menu(
                                                                        |ui| {
                                                                            draw_voice_user_context_menu(
                                                                                ui,
                                                                                &vm.user_id,
                                                                                name,
                                                                                is_self,
                                                                                cur_vol,
                                                                                cur_local_mute,
                                                                                srv_hires.as_deref(),
                                                                                glob_hires.as_deref(),
                                                                                &mut voice_user_vol_changes,
                                                                                &mut voice_user_mute_changes,
                                                                                &mut media_actions,
                                                                            );
                                                                        },
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                if let Some(k) = toggle_cat {
                                                    if !st.settings.collapsed_categories.remove(&k)
                                                    {
                                                        st.settings
                                                            .collapsed_categories
                                                            .insert(k);
                                                    }
                                                    save_settings_flag = true;
                                                }
                                            }
                                        }
                                    }
                                });
                        });
                });
        }

        if !hovered_any_channel {
            self.hover_prefetch = None;
        }

        // ===================== RIGHT MEMBERS SIDEBAR =====================
        if st.settings.show_members {
            egui::SidePanel::right("members_sidebar")
                .default_width(220.0)
                .width_range(160.0..=320.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG_SIDEBAR)
                        .inner_margin(egui::Margin::symmetric(8, 8)),
                )
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new("MEMBERS")
                            .color(theme::TEXT_MUTED)
                            .small()
                            .strong(),
                    );
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("members_scroll")
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            if let Some(gid) = &self.guild {
                                if let Some(g) = st.guilds.iter().find(|g| &g.id == gid) {
                                    let mut online_list = Vec::new();
                                    let mut offline_list = Vec::new();
                                    for (uid, m) in &g.members {
                                        let status = st
                                            .presences
                                            .get(uid)
                                            .copied()
                                            .unwrap_or(PresenceStatus::Offline);
                                        if status == PresenceStatus::Offline {
                                            offline_list.push((uid, m, status));
                                        } else {
                                            online_list.push((uid, m, status));
                                        }
                                    }
                                    let mut draw_group =
                                        |ui: &mut egui::Ui,
                                         title: &str,
                                         items: Vec<(&String, &model::MemberInfo, PresenceStatus)>| {
                                            if items.is_empty() {
                                                return;
                                            }
                                            ui.add_space(4.0);
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{title} — {}",
                                                    items.len()
                                                ))
                                                .color(theme::TEXT_MUTED)
                                                .small()
                                                .strong(),
                                            );
                                            for (uid, m, status) in items {
                                                let u = st.users.get(uid);
                                                let name = m
                                                    .nick
                                                    .as_deref()
                                                    .filter(|s| !s.is_empty())
                                                    .or_else(|| u.map(|u| u.display_name()))
                                                    .unwrap_or(uid);
                                                let global_av = u.and_then(|u| u.avatar_url(64));
                                                let global_hires =
                                                    u.and_then(|u| u.avatar_url(1024));
                                                let srv_av = model::server_avatar_url_sized(
                                                    gid,
                                                    uid,
                                                    m.guild_avatar_hash.as_deref(),
                                                    64,
                                                );
                                                let srv_hires = model::server_avatar_url_sized(
                                                    gid,
                                                    uid,
                                                    m.guild_avatar_hash.as_deref(),
                                                    1024,
                                                );
                                                let shown_av = srv_av.as_deref().or(global_av.as_deref());
                                                let color = g
                                                    .role_color_for(&m.role_ids)
                                                    .map(|[r, gr, b]| {
                                                        egui::Color32::from_rgb(r, gr, b)
                                                    })
                                                    .unwrap_or(theme::TEXT_NORMAL);
                                                let is_self = st.me.as_ref().map(|u| u.id.as_str())
                                                    == Some(uid.as_str());
                                                let cur_vol = st
                                                    .settings
                                                    .voice_user_volumes
                                                    .get(uid)
                                                    .copied()
                                                    .unwrap_or(1.0);
                                                let cur_local_mute =
                                                    st.settings.voice_user_muted.contains(uid);
                                                let row = ui.horizontal(|ui| {
                                                    media::draw_avatar(
                                                        ui,
                                                        ctx,
                                                        &mut self.tex,
                                                        &st.images,
                                                        &self.cmds,
                                                        shown_av,
                                                        name,
                                                        28.0,
                                                        Some(status),
                                                    );
                                                    ui.label(egui::RichText::new(name).color(color))
                                                });
                                                let row_i = ui.interact(
                                                    row.response.rect,
                                                    ui.id().with(("member_row", uid)),
                                                    egui::Sense::click(),
                                                );
                                                row_i.context_menu(|ui| {
                                                    draw_voice_user_context_menu(
                                                        ui,
                                                        uid,
                                                        name,
                                                        is_self,
                                                        cur_vol,
                                                        cur_local_mute,
                                                        srv_hires.as_deref(),
                                                        global_hires.as_deref(),
                                                        &mut voice_user_vol_changes,
                                                        &mut voice_user_mute_changes,
                                                        &mut media_actions,
                                                    );
                                                });
                                            }
                                        };
                                    draw_group(ui, "ONLINE", online_list);
                                    draw_group(ui, "OFFLINE", offline_list);
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new("Select a server to view members.")
                                        .color(theme::TEXT_MUTED)
                                        .small(),
                                );
                            }
                        });
                });
        }

        // ===================== CENTRAL CHAT AREA =====================
        let mut send_cmd: Option<Cmd> = None;
        let mut remove_local_msg: Option<(String, String)> = None;
        let mut start_reply: Option<ActiveReply> = None;
        let mut start_edit: Option<(String, String)> = None;
        let mut delete_msg: Option<(String, String)> = None;

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG_CHAT).inner_margin(egui::Margin::ZERO))
            .show(ctx, |ui| {
                let Some(ch_id) = self.channel.clone() else {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(ui.available_height() * 0.35);
                            ui.label(
                                egui::RichText::new("Discord — DCMod Native v2")
                                    .size(20.0)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(
                                    "Pick a channel or press Ctrl+K to jump anywhere.",
                                )
                                .color(theme::TEXT_MUTED),
                            );
                        });
                    });
                    return;
                };

                // Optional in-channel search bar.
                if self.modals.search_open {
                    egui::TopBottomPanel::top("channel_search")
                        .frame(
                            egui::Frame::new()
                                .fill(theme::BG_SIDEBAR)
                                .inner_margin(egui::Margin::symmetric(12, 6)),
                        )
                        .show_inside(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("Search:")
                                        .color(theme::TEXT_MUTED)
                                        .small(),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.modals.search_query)
                                        .hint_text("Filter loaded messages…")
                                        .desired_width(280.0),
                                );
                                if ui.button("×").clicked() {
                                    self.modals.search_open = false;
                                    self.modals.search_query.clear();
                                }
                            });
                        });
                }

                // Bottom composer panel (typing + reply/edit banner + pending uploads + input box).
                egui::TopBottomPanel::bottom("composer_panel")
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG_CHAT)
                            .inner_margin(egui::Margin::symmetric(12, 8)),
                    )
                    .show_inside(ui, |ui| {
                        // Typing indicator.
                        if let Some(typers) = st.typing.get(&ch_id) {
                            let names: Vec<&str> = typers
                                .iter()
                                .filter(|t| {
                                    st.me.as_ref().map(|m| m.id.as_str()) != Some(&t.user_id)
                                })
                                .map(|t| t.username.as_str())
                                .collect();
                            if !names.is_empty() {
                                let label = match names.len() {
                                    1 => format!("{} is typing…", names[0]),
                                    2 => format!("{} and {} are typing…", names[0], names[1]),
                                    _ => format!("{}, {} and others are typing…", names[0], names[1]),
                                };
                                ui.label(
                                    egui::RichText::new(label)
                                        .color(theme::TEXT_MUTED)
                                        .small(),
                                );
                            }
                        }

                        // Reply or Edit context banner.
                        if let Some(rep) = &self.reply_to {
                            let mut cancel = false;
                            egui::Frame::new()
                                .fill(theme::BG_SIDEBAR)
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "↩ Replying to {}",
                                                rep.author
                                            ))
                                            .color(theme::TEXT_MUTED)
                                            .small(),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    cancel = true;
                                                }
                                            },
                                        );
                                    });
                                });
                            if cancel {
                                self.reply_to = None;
                            }
                            ui.add_space(4.0);
                        } else if self.editing.is_some() {
                            let mut cancel = false;
                            egui::Frame::new()
                                .fill(theme::BLURPLE_SOFT)
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(
                                                "Editing message (Enter to save, Esc to cancel)",
                                            )
                                            .color(theme::TEXT_PRIMARY)
                                            .small(),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    cancel = true;
                                                }
                                            },
                                        );
                                    });
                                });
                            if cancel {
                                self.editing = None;
                                self.input.clear();
                            }
                            ui.add_space(4.0);
                        }

                        // Pending uploads strip.
                        if !self.uploads.is_empty() {
                            let mut remove_idx: Option<usize> = None;
                            ui.horizontal_wrapped(|ui| {
                                for (idx, up) in self.uploads.iter().enumerate() {
                                    egui::Frame::new()
                                        .fill(theme::BG_SIDEBAR)
                                        .corner_radius(6.0)
                                        .inner_margin(egui::Margin::symmetric(8, 4))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "📎 {} ({})",
                                                        up.filename,
                                                        media::format_bytes(up.bytes.len() as u64)
                                                    ))
                                                    .small()
                                                    .color(theme::TEXT_PRIMARY),
                                                );
                                                if ui.small_button("×").clicked() {
                                                    remove_idx = Some(idx);
                                                }
                                            });
                                        });
                                }
                            });
                            if let Some(i) = remove_idx {
                                self.uploads.remove(i);
                            }
                            ui.add_space(4.0);
                        }

                        // Main input row.
                        egui::Frame::new()
                            .fill(theme::BG_INPUT)
                            .corner_radius(8.0)
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if ui
                                        .button("+")
                                        .on_hover_text("Attach image or file")
                                        .clicked()
                                    {
                                        self.pick_upload_files();
                                    }

                                    // Intercept Enter (without Shift) before TextEdit consumes newline,
                                    // and Ctrl+V image paste from clipboard.
                                    let (enter_send, paste_pressed, up_pressed) = ui.input(|i| {
                                        let enter =
                                            i.key_pressed(egui::Key::Enter) && !i.modifiers.shift;
                                        let paste = i.events.iter().any(|e| matches!(e, egui::Event::Paste(_)))
                                            || i.modifiers.command && i.key_pressed(egui::Key::V);
                                        let up = i.key_pressed(egui::Key::ArrowUp);
                                        (enter, paste, up)
                                    });
                                    // egui-winit swallows Ctrl+V and emits nothing for image-only
                                    // clipboards, so also watch the OS key state.
                                    let paste_down = os_ctrl_v_down();
                                    let paste_pressed =
                                        paste_pressed || (paste_down && !self.paste_was_down);
                                    self.paste_was_down = paste_down;

                                    let hint = if self.editing.is_some() {
                                        "Edit message…".to_string()
                                    } else {
                                        format!(
                                            "Message {}… (Shift+Enter newline, Ctrl+V image)",
                                            st.channel_name(&ch_id).unwrap_or_default()
                                        )
                                    };
                                    let desired_w = (ui.available_width() - 134.0).max(80.0);
                                    let edit_resp = ui.add(
                                        egui::TextEdit::multiline(&mut self.input)
                                            .desired_rows(1)
                                            .desired_width(desired_w)
                                            .frame(false)
                                            .hint_text(hint),
                                    );
                                    if self.focus_input {
                                        edit_resp.request_focus();
                                        self.focus_input = false;
                                    }

                                    if edit_resp.has_focus() && paste_pressed {
                                        let files = rest::read_clipboard_files();
                                        if !files.is_empty() {
                                            let n = files.len();
                                            for path in files {
                                                if let Some(up) = upload_from_path(&path) {
                                                    self.uploads.push(up);
                                                }
                                            }
                                            st.set_toast(format!("Attached {n} file(s)"));
                                        } else if let Some(img_up) = rest::read_clipboard_image() {
                                            self.uploads.push(img_up);
                                            st.set_toast("Attached clipboard image");
                                        }
                                    }

                                    // Up arrow in empty input edits your last own message.
                                    if edit_resp.has_focus()
                                        && up_pressed
                                        && self.input.trim().is_empty()
                                        && self.editing.is_none()
                                    {
                                        if let Some(me_id) = st.me.as_ref().map(|m| m.id.as_str()) {
                                            if let Some(last_own) = st
                                                .messages
                                                .get(&ch_id)
                                                .and_then(|list| {
                                                    list.iter()
                                                        .rev()
                                                        .find(|m| m.author_id == me_id && !m.deleted)
                                                })
                                            {
                                                self.editing = Some(ActiveEdit {
                                                    message_id: last_own.id.clone(),
                                                });
                                                self.input = last_own.content.clone();
                                            }
                                        }
                                    }

                                    // Throttled typing indicator.
                                    if edit_resp.changed() && !self.input.is_empty() {
                                        let should_send = self
                                            .last_typing_sent
                                            .is_none_or(|t| t.elapsed().as_secs() >= 7);
                                        if should_send {
                                            self.last_typing_sent = Some(Instant::now());
                                            let _ = self
                                                .cmds
                                                .send(Cmd::TriggerTyping(ch_id.clone()));
                                        }
                                    }

                                    if ui
                                        .add(egui::Button::selectable(
                                            self.modals.gif_picker,
                                            egui::RichText::new("GIF").strong().small(),
                                        ))
                                        .on_hover_text("Favorited GIFs & GIF Search")
                                        .clicked()
                                    {
                                        self.modals.gif_picker = !self.modals.gif_picker;
                                        if self.modals.gif_picker {
                                            self.modals.emoji_picker = false;
                                            if !st.frecency_loaded {
                                                let _ = self.cmds.send(Cmd::FetchFrecency);
                                            }
                                            if !self.modals.gif_tab_favorites
                                                && st.gif_results.is_empty()
                                                && !st.gif_loading
                                            {
                                                let _ = self.cmds.send(Cmd::TrendingGifs);
                                            }
                                        }
                                    }

                                    if ui
                                        .add(egui::Button::selectable(
                                            self.modals.emoji_picker,
                                            "😊",
                                        ))
                                        .on_hover_text("Emoji Picker")
                                        .clicked()
                                    {
                                        self.modals.emoji_picker = !self.modals.emoji_picker;
                                        if self.modals.emoji_picker {
                                            self.modals.gif_picker = false;
                                        }
                                    }

                                    let send_btn = ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(if self.editing.is_some() {
                                                    "Save"
                                                } else {
                                                    "Send"
                                                })
                                                .color(theme::TEXT_PRIMARY)
                                                .strong(),
                                            )
                                            .fill(theme::BLURPLE),
                                        )
                                        .clicked();

                                    let trigger_send =
                                        send_btn || (edit_resp.has_focus() && enter_send);
                                    if trigger_send {
                                        // Strip trailing newline inserted by Enter in multiline TextEdit.
                                        let cleaned = self.input.trim().to_string();
                                        if let Some(ed) = self.editing.take() {
                                            if !cleaned.is_empty() {
                                                send_cmd = Some(Cmd::Edit {
                                                    channel_id: ch_id.clone(),
                                                    message_id: ed.message_id,
                                                    content: cleaned,
                                                });
                                            }
                                            self.input.clear();
                                            edit_resp.request_focus();
                                        } else if !cleaned.is_empty() || !self.uploads.is_empty() {
                                            let uploads = std::mem::take(&mut self.uploads);
                                            let reply = self
                                                .reply_to
                                                .take()
                                                .map(|r| r.message_id);
                                            send_cmd = Some(Cmd::Send {
                                                channel_id: ch_id.clone(),
                                                content: cleaned,
                                                reply_to: reply,
                                                uploads,
                                            });
                                            self.input.clear();
                                            self.scroll_to_bottom = true;
                                            edit_resp.request_focus();
                                        }
                                    }
                                });
                            });
                    });

                // Message timeline ScrollArea.
                let (user_map, chan_map, role_map) =
                    Self::build_resolve_maps(st, self.guild.as_deref());
                let resolve_ctx = ResolveCtx {
                    users: &user_map,
                    channels: &chan_map,
                    roles: &role_map,
                    me_id: st.me.as_ref().map(|u| u.id.as_str()),
                };
                let search_lc = self.modals.search_query.trim().to_ascii_lowercase();
                let compact = st.settings.compact_mode;
                let me_id = st.me.as_ref().map(|m| m.id.clone());

                let scroll = egui::ScrollArea::vertical()
                    .id_salt(("messages_scroll", &ch_id))
                    .stick_to_bottom(true)
                    .auto_shrink(false);
                // Jump to the end by scrolling to the last laid-out row, not via an f32::MAX
                // offset (that reset the view to the top when the input box resized on Enter).
                let jump_to_end = std::mem::take(&mut self.scroll_to_bottom);

                scroll.show(ui, |ui| {
                    egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            let msgs = st.messages.get(&ch_id);
                            let is_loading = st.loading_older.contains(&ch_id);
                            let exhausted = st.no_more_history.contains(&ch_id);

                            if let Some(list) = msgs {
                                if let Some(oldest) = list.first() {
                                    ui.horizontal(|ui| {
                                        if exhausted {
                                            ui.label(
                                                egui::RichText::new("Beginning of channel history")
                                                    .color(theme::TEXT_FAINT)
                                                    .small(),
                                            );
                                        } else if is_loading {
                                            ui.spinner();
                                            ui.label(
                                                egui::RichText::new("Loading older messages…")
                                                    .color(theme::TEXT_MUTED)
                                                    .small(),
                                            );
                                        } else if ui.button("Load older messages").clicked() {
                                            let _ = self.cmds.send(Cmd::LoadBefore(
                                                ch_id.clone(),
                                                oldest.id.clone(),
                                            ));
                                        }
                                    });
                                    ui.add_space(6.0);
                                }

                                let mut prev_msg: Option<&Msg> = None;
                                for m in list {
                                    if !search_lc.is_empty()
                                        && !m.content.to_ascii_lowercase().contains(&search_lc)
                                        && !m.author.to_ascii_lowercase().contains(&search_lc)
                                    {
                                        continue;
                                    }

                                    // Date divider when local day changes.
                                    if let Some(prev) = prev_msg {
                                        if !m.timestamp.is_empty()
                                            && !prev.timestamp.is_empty()
                                            && !markdown::same_day(&prev.timestamp, &m.timestamp)
                                        {
                                            theme::draw_date_divider(
                                                ui,
                                                &markdown::format_date_divider(&m.timestamp),
                                            );
                                        }
                                    }

                                    // Group consecutive messages by same author within 7 min (when no reply).
                                    let grouped = !compact
                                        && m.reply_to.is_none()
                                        && prev_msg.is_some_and(|p| {
                                            p.author_id == m.author_id
                                                && markdown::within_group_window(
                                                    &p.timestamp,
                                                    &m.timestamp,
                                                )
                                        });
                                    prev_msg = Some(m);

                                    let row_bg = if m.ghost_ping {
                                        theme::GHOST_ORANGE_BG
                                    } else if m.deleted {
                                        theme::SNIPE_RED_BG
                                    } else if m.mentions_me {
                                        theme::MENTION_BG
                                    } else {
                                        egui::Color32::TRANSPARENT
                                    };
                                    let override_color = if m.ghost_ping {
                                        Some(theme::GHOST_ORANGE)
                                    } else if m.deleted {
                                        Some(theme::SNIPE_RED)
                                    } else {
                                        None
                                    };
                                    let is_own =
                                        me_id.as_deref() == Some(m.author_id.as_str());

                                    let row_frame = egui::Frame::new()
                                        .fill(row_bg)
                                        .corner_radius(4.0)
                                        .inner_margin(egui::Margin::symmetric(
                                            6,
                                            if grouped { 1 } else { 4 },
                                        ));

                                    let row_resp = row_frame.show(ui, |ui| {
                                        ui.set_width(ui.available_width());

                                        // Reply preview strip.
                                        if let Some(rep) = &m.reply_to {
                                            ui.horizontal(|ui| {
                                                ui.add_space(18.0);
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "┌─ ↩ {}  {}",
                                                        rep.author_name,
                                                        truncate_chars(&rep.snippet, 80)
                                                    ))
                                                    .color(theme::TEXT_MUTED)
                                                    .small(),
                                                );
                                            });
                                        }

                                        ui.horizontal_top(|ui| {
                                            if compact {
                                                ui.label(
                                                    egui::RichText::new(
                                                        markdown::format_short_time(&m.timestamp),
                                                    )
                                                    .color(theme::TEXT_FAINT)
                                                    .small(),
                                                );
                                            } else if grouped {
                                                // Reserve avatar gutter width.
                                                let (gutter, gresp) = ui.allocate_exact_size(
                                                    egui::vec2(38.0, 18.0),
                                                    egui::Sense::hover(),
                                                );
                                                if gresp.hovered() {
                                                    ui.painter().text(
                                                        gutter.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        markdown::format_short_time(&m.timestamp),
                                                        egui::FontId::proportional(10.0),
                                                        theme::TEXT_FAINT,
                                                    );
                                                }
                                            } else {
                                                let av_resp = media::draw_avatar(
                                                    ui,
                                                    ctx,
                                                    &mut self.tex,
                                                    &st.images,
                                                    &self.cmds,
                                                    m.display_avatar(),
                                                    &m.author,
                                                    38.0,
                                                    None,
                                                );
                                                if av_resp.clicked() {
                                                    if let Some(url) = m
                                                        .server_avatar_hires
                                                        .as_deref()
                                                        .or(m.avatar_hires.as_deref())
                                                    {
                                                        self.lightbox = Some(Lightbox {
                                                            url: url.to_string(),
                                                            title: format!("{}'s Avatar", m.author),
                                                        });
                                                    }
                                                }
                                                av_resp.context_menu(|ui| {
                                                    draw_avatar_copy_items(
                                                        ui,
                                                        m,
                                                        &mut media_actions,
                                                    );
                                                });
                                            }

                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                if !grouped {
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        let name_color = m
                                                            .author_color
                                                            .map(|[r, g, b]| {
                                                                egui::Color32::from_rgb(r, g, b)
                                                            })
                                                            .unwrap_or(theme::TEXT_PRIMARY);
                                                        ui.label(
                                                            egui::RichText::new(&m.author)
                                                                .strong()
                                                                .color(name_color),
                                                        );
                                                        if !compact && !m.timestamp.is_empty() {
                                                            ui.label(
                                                                egui::RichText::new(
                                                                    markdown::format_timestamp(
                                                                        &m.timestamp,
                                                                    ),
                                                                )
                                                                .color(theme::TEXT_FAINT)
                                                                .small(),
                                                            );
                                                        }
                                                        if m.edited {
                                                            let hist_n = m.edit_history.len();
                                                            let label = if hist_n > 0 {
                                                                format!("(edited · {hist_n})")
                                                            } else {
                                                                "(edited)".to_string()
                                                            };
                                                            let ed_resp = ui.add(
                                                                egui::Button::new(
                                                                    egui::RichText::new(label)
                                                                        .color(theme::TEXT_MUTED)
                                                                        .small(),
                                                                )
                                                                .frame(false),
                                                            );
                                                            if ed_resp.clicked() && hist_n > 0 {
                                                                if !self
                                                                    .expanded_edits
                                                                    .remove(&m.id)
                                                                {
                                                                    self.expanded_edits
                                                                        .insert(m.id.clone());
                                                                }
                                                            }
                                                        }
                                                        if m.ghost_ping {
                                                            ui.label(
                                                                egui::RichText::new("[ghost ping]")
                                                                    .color(theme::GHOST_ORANGE)
                                                                    .small()
                                                                    .strong(),
                                                            );
                                                        } else if m.deleted {
                                                            ui.label(
                                                                egui::RichText::new("(deleted)")
                                                                    .color(theme::SNIPE_RED)
                                                                    .small()
                                                                    .strong(),
                                                            );
                                                        }
                                                    });
                                                }

                                                // Markdown message body.
                                                if !m.content.is_empty() {
                                                    let blocks = markdown::parse_markdown(
                                                        &m.content,
                                                        &resolve_ctx,
                                                    );
                                                    if let Some(url) = markdown::render_markdown(
                                                        ui,
                                                        &blocks,
                                                        override_color,
                                                        &m.id,
                                                        &mut self.revealed_spoilers,
                                                    ) {
                                                        rest::open_url(&url);
                                                    }
                                                }

                                                // Expandable edit-snipe history.
                                                if self.expanded_edits.contains(&m.id)
                                                    && !m.edit_history.is_empty()
                                                {
                                                    egui::Frame::new()
                                                        .fill(theme::BG_SIDEBAR)
                                                        .corner_radius(4.0)
                                                        .inner_margin(egui::Margin::symmetric(8, 4))
                                                        .show(ui, |ui| {
                                                            ui.label(
                                                                egui::RichText::new(
                                                                    "Previous revisions (edit-snipe):",
                                                                )
                                                                .color(theme::TEXT_MUTED)
                                                                .small()
                                                                .strong(),
                                                            );
                                                            for rev in &m.edit_history {
                                                                ui.label(
                                                                    egui::RichText::new(format!(
                                                                        "[{}] {}",
                                                                        markdown::format_short_time(
                                                                            &rev.timestamp
                                                                        ),
                                                                        rev.content
                                                                    ))
                                                                    .color(theme::TEXT_MUTED)
                                                                    .small(),
                                                                );
                                                            }
                                                        });
                                                }

                                                // Attachments (inline images + file cards).
                                                if !m.attachments.is_empty() {
                                                    media::draw_attachments(
                                                        ui,
                                                        ctx,
                                                        &mut self.tex,
                                                        &st.images,
                                                        &self.cmds,
                                                        &m.attachments,
                                                        &mut media_actions,
                                                    );
                                                }

                                                // Rich embeds.
                                                if !m.embeds.is_empty() {
                                                    media::draw_embeds(
                                                        ui,
                                                        ctx,
                                                        &mut self.tex,
                                                        &st.images,
                                                        &self.cmds,
                                                        &m.embeds,
                                                        &resolve_ctx,
                                                        &mut media_actions,
                                                    );
                                                }

                                                // Reactions.
                                                if !m.reactions.is_empty() {
                                                    media::draw_reactions(
                                                        ui,
                                                        ctx,
                                                        &mut self.tex,
                                                        &st.images,
                                                        &self.cmds,
                                                        &m.id,
                                                        &m.reactions,
                                                        &mut media_actions,
                                                    );
                                                }
                                            });
                                        });
                                    });

                                    // Floating hover quick-action bar (reactions, reply, edit/delete).
                                    let hover_check_rect = row_resp
                                        .response
                                        .rect
                                        .expand2(egui::vec2(0.0, 6.0));
                                    if ui.rect_contains_pointer(hover_check_rect) {
                                        let bar_w = if is_own && !m.deleted { 154.0 } else { 96.0 };
                                        let bar_pos = egui::pos2(
                                            (row_resp.response.rect.right() - bar_w).max(8.0),
                                            (row_resp.response.rect.top() - 6.0).max(42.0),
                                        );
                                        egui::Area::new(ui.id().with(("msg_hover_bar", &m.id)))
                                            .fixed_pos(bar_pos)
                                            .order(egui::Order::Foreground)
                                            .show(ctx, |ui| {
                                                egui::Frame::new()
                                                    .fill(theme::BG_RAIL)
                                                    .stroke(egui::Stroke::new(1.0, theme::BG_INPUT))
                                                    .corner_radius(6.0)
                                                    .inner_margin(egui::Margin::symmetric(4, 2))
                                                    .show(ui, |ui| {
                                                        ui.horizontal(|ui| {
                                                            ui.spacing_mut().item_spacing.x = 2.0;
                                                            for em in ["👍", "😂"] {
                                                                if ui
                                                                    .small_button(em)
                                                                    .on_hover_text(format!("React {em}"))
                                                                    .clicked()
                                                                {
                                                                    media_actions.push(
                                                                        MediaAction::ToggleReaction {
                                                                            message_id: m.id.clone(),
                                                                            emoji: em.to_string(),
                                                                            add: true,
                                                                        },
                                                                    );
                                                                }
                                                            }
                                                            if ui
                                                                .small_button("↩")
                                                                .on_hover_text("Reply")
                                                                .clicked()
                                                            {
                                                                start_reply = Some(ActiveReply {
                                                                    message_id: m.id.clone(),
                                                                    author: m.author.clone(),
                                                                });
                                                            }
                                                            if is_own && !m.deleted {
                                                                if ui
                                                                    .small_button("✏")
                                                                    .on_hover_text("Edit")
                                                                    .clicked()
                                                                {
                                                                    start_edit = Some((
                                                                        m.id.clone(),
                                                                        m.content.clone(),
                                                                    ));
                                                                }
                                                                if ui
                                                                    .small_button(
                                                                        egui::RichText::new("🗑")
                                                                            .color(theme::SNIPE_RED),
                                                                    )
                                                                    .on_hover_text("Delete")
                                                                    .clicked()
                                                                {
                                                                    delete_msg = Some((
                                                                        ch_id.clone(),
                                                                        m.id.clone(),
                                                                    ));
                                                                }
                                                            }
                                                        });
                                                    });
                                            });
                                    }

                                    // Shift+right-click on a deleted/sniped message removes it locally (DiscordMod v1 parity!).
                                    let shift_down = ui.input(|i| i.modifiers.shift);
                                    if m.deleted
                                        && shift_down
                                        && row_resp.response.secondary_clicked()
                                    {
                                        remove_local_msg = Some((ch_id.clone(), m.id.clone()));
                                    } else {
                                        row_resp.response.context_menu(|ui| {
                                            if ui.button("Reply").clicked() {
                                                start_reply = Some(ActiveReply {
                                                    message_id: m.id.clone(),
                                                    author: m.author.clone(),
                                                });
                                                ui.close();
                                            }
                                            if is_own && !m.deleted {
                                                if ui.button("Edit Message").clicked() {
                                                    start_edit =
                                                        Some((m.id.clone(), m.content.clone()));
                                                    ui.close();
                                                }
                                                if ui
                                                    .button(
                                                        egui::RichText::new("Delete Message")
                                                            .color(theme::SNIPE_RED),
                                                    )
                                                    .clicked()
                                                {
                                                    delete_msg =
                                                        Some((ch_id.clone(), m.id.clone()));
                                                    ui.close();
                                                }
                                            }
                                            ui.separator();
                                            ui.horizontal(|ui| {
                                                for &em in media::QUICK_REACTIONS {
                                                    if ui.small_button(em).clicked() {
                                                        media_actions.push(
                                                            MediaAction::ToggleReaction {
                                                                message_id: m.id.clone(),
                                                                emoji: em.to_string(),
                                                                add: true,
                                                            },
                                                        );
                                                        ui.close();
                                                    }
                                                }
                                            });
                                            ui.separator();
                                            draw_avatar_copy_items(ui, m, &mut media_actions);
                                            if ui.button("Copy Message Link").clicked() {
                                                let link = message_link(
                                                    m.guild_id.as_deref().or(self.guild.as_deref()),
                                                    &ch_id,
                                                    &m.id,
                                                );
                                                media_actions.push(MediaAction::CopyText {
                                                    text: link,
                                                    label: "message link".into(),
                                                });
                                                ui.close();
                                            }
                                            if ui.button("Copy Raw Text").clicked() {
                                                media_actions.push(MediaAction::CopyText {
                                                    text: m.content.clone(),
                                                    label: "message text".into(),
                                                });
                                                ui.close();
                                            }
                                            if !m.edit_history.is_empty()
                                                && ui
                                                    .button(format!(
                                                        "Toggle Edit History ({})",
                                                        m.edit_history.len()
                                                    ))
                                                    .clicked()
                                            {
                                                if !self.expanded_edits.remove(&m.id) {
                                                    self.expanded_edits.insert(m.id.clone());
                                                }
                                                ui.close();
                                            }
                                            if m.deleted {
                                                ui.separator();
                                                if ui
                                                    .button(
                                                        egui::RichText::new("Remove Locally")
                                                            .color(theme::SNIPE_RED),
                                                    )
                                                    .clicked()
                                                {
                                                    remove_local_msg =
                                                        Some((ch_id.clone(), m.id.clone()));
                                                    ui.close();
                                                }
                                            }
                                        });
                                    }

                                    if !grouped {
                                        ui.add_space(2.0);
                                    }
                                }
                            } else {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        egui::RichText::new("Loading messages…")
                                            .color(theme::TEXT_MUTED),
                                    );
                                });
                            }
                        });
                    if jump_to_end {
                        ui.scroll_to_cursor(Some(egui::Align::Max));
                    }
                });
            });

        // ===================== MODALS & OVERLAYS =====================
        if self.modals.settings {
            let mut open = self.modals.settings;
            egui::Window::new("DCMod Native v2 — Settings")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(440.0)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().max_height(540.0).show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("Voice & Audio (DAVE E2EE)")
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        let in_label = st
                            .settings
                            .voice_input_device
                            .as_deref()
                            .unwrap_or("System Default")
                            .to_string();
                        egui::ComboBox::from_label("Input Device")
                            .selected_text(truncate_chars(&in_label, 34))
                            .width(240.0)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        st.settings.voice_input_device.is_none(),
                                        "System Default",
                                    )
                                    .clicked()
                                {
                                    st.settings.voice_input_device = None;
                                    save_settings_flag = true;
                                    voice_cfg_changed = true;
                                }
                                let devs = st.voice.input_devices.clone();
                                for dev in devs {
                                    let sel = st.settings.voice_input_device.as_deref()
                                        == Some(dev.as_str());
                                    if ui.selectable_label(sel, &dev).clicked() {
                                        st.settings.voice_input_device = Some(dev);
                                        save_settings_flag = true;
                                        voice_cfg_changed = true;
                                    }
                                }
                            });
                        let out_label = st
                            .settings
                            .voice_output_device
                            .as_deref()
                            .unwrap_or("System Default")
                            .to_string();
                        egui::ComboBox::from_label("Output Device")
                            .selected_text(truncate_chars(&out_label, 34))
                            .width(240.0)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        st.settings.voice_output_device.is_none(),
                                        "System Default",
                                    )
                                    .clicked()
                                {
                                    st.settings.voice_output_device = None;
                                    save_settings_flag = true;
                                    voice_cfg_changed = true;
                                }
                                let devs = st.voice.output_devices.clone();
                                for dev in devs {
                                    let sel = st.settings.voice_output_device.as_deref()
                                        == Some(dev.as_str());
                                    if ui.selectable_label(sel, &dev).clicked() {
                                        st.settings.voice_output_device = Some(dev);
                                        save_settings_flag = true;
                                        voice_cfg_changed = true;
                                    }
                                }
                            });
                        if ui.button("Refresh Audio Devices").clicked() {
                            refresh_audio_devices = true;
                        }
                        ui.horizontal(|ui| {
                            ui.label("Mic Gain:");
                            if ui
                                .add(
                                    egui::Slider::new(&mut st.settings.voice_input_gain, 0.0..=2.0)
                                        .step_by(0.05),
                                )
                                .changed()
                            {
                                save_settings_flag = true;
                                voice_cfg_changed = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Output Volume:");
                            if ui
                                .add(
                                    egui::Slider::new(
                                        &mut st.settings.voice_output_volume,
                                        0.0..=2.0,
                                    )
                                    .step_by(0.05),
                                )
                                .changed()
                            {
                                save_settings_flag = true;
                                voice_cfg_changed = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Voice Threshold:");
                            if ui
                                .add(
                                    egui::Slider::new(
                                        &mut st.settings.voice_vad_threshold,
                                        0.002..=0.15,
                                    )
                                    .step_by(0.002),
                                )
                                .changed()
                            {
                                save_settings_flag = true;
                                voice_cfg_changed = true;
                            }
                        });
                        draw_mic_meter(
                            ui,
                            if st.voice.self_mute {
                                0.0
                            } else {
                                st.voice.input_level
                            },
                            st.settings.voice_vad_threshold,
                        );
                        ui.separator();

                        ui.label(
                            egui::RichText::new("Snipe & Customizations")
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        if ui
                            .checkbox(
                                &mut st.settings.snipe_enabled,
                                "Deleted-message viewer (keep deleted messages in red)",
                            )
                            .changed()
                        {
                            save_settings_flag = true;
                        }
                        if ui
                            .checkbox(
                                &mut st.settings.ghost_ping_enabled,
                                "Ghost-ping highlight (paint deleted @mentions orange)",
                            )
                            .changed()
                        {
                            save_settings_flag = true;
                        }
                        if ui
                            .checkbox(
                                &mut st.settings.hover_prefetch,
                                "Hover-prefetch channels (~150ms hover warms cache)",
                            )
                            .changed()
                        {
                            save_settings_flag = true;
                        }
                        if ui.button("Clear all sniped (red) messages now").clicked() {
                            for list in st.messages.values_mut() {
                                list.retain(|m| !m.deleted);
                            }
                            st.set_toast("Cleared all sniped messages");
                        }
                        ui.separator();
                        ui.label(
                            egui::RichText::new("Layout & Sidebars")
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        if ui
                            .checkbox(&mut st.settings.show_guilds, "Show Servers rail (Ctrl+1)")
                            .changed()
                        {
                            save_settings_flag = true;
                        }
                        if ui
                            .checkbox(
                                &mut st.settings.show_channels,
                                "Show Channels sidebar (Ctrl+2)",
                            )
                            .changed()
                        {
                            save_settings_flag = true;
                        }
                        if ui
                            .checkbox(
                                &mut st.settings.show_members,
                                "Show Members sidebar (Ctrl+3)",
                            )
                            .changed()
                        {
                            save_settings_flag = true;
                        }
                        if ui
                            .checkbox(&mut st.settings.compact_mode, "Compact message layout")
                            .changed()
                        {
                            save_settings_flag = true;
                        }
                        ui.horizontal(|ui| {
                            ui.label("UI Scale:");
                            if ui
                                .add(
                                    egui::Slider::new(&mut st.settings.ui_scale, 0.9..=1.6)
                                        .step_by(0.05),
                                )
                                .changed()
                            {
                                save_settings_flag = true;
                            }
                        });
                        ui.separator();
                        ui.label(
                            egui::RichText::new("Diagnostics & Logs")
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        let log_file = logger::log_path();
                        ui.label(
                            egui::RichText::new(format!("Log file: {}", log_file.display()))
                                .color(theme::TEXT_MUTED)
                                .small(),
                        );
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Open Log File").clicked() {
                                rest::open_local_path(&log_file);
                            }
                            if ui.button("Reload Server Icons").clicked() {
                                reload_icons_now = true;
                            }
                            if ui.button("Reload Favorited GIFs").clicked() {
                                let _ = self.cmds.send(Cmd::FetchFrecency);
                                st.set_toast("Reloading favorited GIFs…");
                            }
                            if ui
                                .add(egui::Button::selectable(
                                    self.modals.show_logs,
                                    "View Recent Logs",
                                ))
                                .clicked()
                            {
                                self.modals.show_logs = !self.modals.show_logs;
                            }
                        });
                        if self.modals.show_logs {
                            let lines = logger::recent_lines();
                            egui::Frame::new()
                                .fill(theme::BG_RAIL)
                                .corner_radius(4.0)
                                .inner_margin(6.0)
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("settings_recent_logs")
                                        .max_height(150.0)
                                        .stick_to_bottom(true)
                                        .show(ui, |ui| {
                                            if lines.is_empty() {
                                                ui.label(
                                                    egui::RichText::new("No log entries yet.")
                                                        .color(theme::TEXT_MUTED)
                                                        .small(),
                                                );
                                            } else {
                                                for line in &lines {
                                                    ui.label(
                                                        egui::RichText::new(line)
                                                            .monospace()
                                                            .size(10.5)
                                                            .color(theme::TEXT_MUTED),
                                                    );
                                                }
                                            }
                                        });
                                });
                        }
                        ui.separator();
                        ui.label(
                            egui::RichText::new(
                                "Shortcuts: Ctrl+K switcher · Ctrl+F search · Ctrl+1/2/3/\\ sidebars · Shift+RightClick drop sniped",
                            )
                            .color(theme::TEXT_MUTED)
                            .small(),
                        );
                    });
                });
            self.modals.settings = open;
        }

        if self.modals.pins {
            let mut open = self.modals.pins;
            egui::Window::new("Pinned Messages")
                .open(&mut open)
                .default_size([460.0, 420.0])
                .show(ctx, |ui| {
                    if let Some(ch) = &self.channel {
                        match st.pins.get(ch) {
                            None => {
                                ui.spinner();
                            }
                            Some(pins) if pins.is_empty() => {
                                ui.label(
                                    egui::RichText::new("No pinned messages in this channel.")
                                        .color(theme::TEXT_MUTED),
                                );
                            }
                            Some(pins) => {
                                egui::ScrollArea::vertical().show(ui, |ui| {
                                    for p in pins {
                                        egui::Frame::new()
                                            .fill(theme::BG_SIDEBAR)
                                            .corner_radius(6.0)
                                            .inner_margin(8.0)
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(&p.author)
                                                            .strong()
                                                            .color(theme::TEXT_PRIMARY),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(
                                                            markdown::format_timestamp(
                                                                &p.timestamp,
                                                            ),
                                                        )
                                                        .color(theme::TEXT_FAINT)
                                                        .small(),
                                                    );
                                                });
                                                ui.label(&p.content);
                                            });
                                        ui.add_space(6.0);
                                    }
                                });
                            }
                        }
                    }
                });
            self.modals.pins = open;
        }

        if self.modals.ghost_pings {
            let mut open = self.modals.ghost_pings;
            let mut close_now = false;
            egui::Window::new("Ghost Pings (Session)")
                .open(&mut open)
                .default_size([460.0, 360.0])
                .show(ctx, |ui| {
                    if st.ghost_pings.is_empty() {
                        ui.label(
                            egui::RichText::new("No ghost pings caught this session.")
                                .color(theme::TEXT_MUTED),
                        );
                    } else {
                        if ui.button("Clear log").clicked() {
                            st.ghost_pings.clear();
                        }
                        ui.separator();
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for gp in st.ghost_pings.iter().rev() {
                                egui::Frame::new()
                                    .fill(theme::GHOST_ORANGE_BG)
                                    .corner_radius(6.0)
                                    .inner_margin(8.0)
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(&gp.author)
                                                    .strong()
                                                    .color(theme::GHOST_ORANGE),
                                            );
                                            ui.label(
                                                egui::RichText::new(markdown::format_timestamp(
                                                    &gp.timestamp,
                                                ))
                                                .color(theme::TEXT_MUTED)
                                                .small(),
                                            );
                                            if ui.small_button("Jump").clicked() {
                                                pick_guild = Some(gp.guild_id.clone());
                                                pick_channel = Some(gp.channel_id.clone());
                                                close_now = true;
                                            }
                                        });
                                        ui.label(
                                            egui::RichText::new(&gp.content)
                                                .color(theme::TEXT_PRIMARY),
                                        );
                                    });
                                ui.add_space(5.0);
                            }
                        });
                    }
                });
            self.modals.ghost_pings = open && !close_now;
        }

        if self.modals.quick_switcher {
            let mut open = self.modals.quick_switcher;
            let mut close_now = false;
            egui::Window::new("Quick Switcher (Ctrl+K)")
                .open(&mut open)
                .collapsible(false)
                .default_size([420.0, 340.0])
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 80.0))
                .show(ctx, |ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.modals.quick_query)
                            .hint_text("Jump to DM, channel, or server…")
                            .desired_width(ui.available_width()),
                    );
                    r.request_focus();
                    ui.separator();
                    let q = self.modals.quick_query.trim().to_ascii_lowercase();
                    egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                        for dm in &st.dms {
                            if q.is_empty() || dm.name.to_ascii_lowercase().contains(&q) {
                                if ui
                                    .add(egui::Button::selectable(
                                        false,
                                        format!("@ {}  (DM)", dm.name),
                                    ))
                                    .clicked()
                                {
                                    pick_guild = Some(None);
                                    pick_channel = Some(dm.id.clone());
                                    close_now = true;
                                }
                            }
                        }
                        for g in &st.guilds {
                            for sec in &g.sections {
                                for c in &sec.channels {
                                    if !c.kind.is_text_readable() {
                                        continue;
                                    }
                                    let hay = format!("{} {}", g.name, c.name).to_ascii_lowercase();
                                    if q.is_empty() || hay.contains(&q) {
                                        if ui
                                            .add(egui::Button::selectable(
                                                false,
                                                format!("{} {}  —  {}", c.kind.prefix(), c.name, g.name),
                                            ))
                                            .clicked()
                                        {
                                            pick_guild = Some(Some(g.id.clone()));
                                            pick_channel = Some(c.id.clone());
                                            close_now = true;
                                        }
                                    }
                                }
                            }
                        }
                    });
                });
            self.modals.quick_switcher = open && !close_now;
        }

        // ===================== GIF PICKER MODAL (FAVORITES + SEARCH/TRENDING) =====================
        if self.modals.gif_picker {
            let mut open = self.modals.gif_picker;
            let mut close_now = false;
            egui::Window::new("GIF Picker")
                .open(&mut open)
                .collapsible(false)
                .default_size([520.0, 480.0])
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-18.0, -64.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        let fav_label = format!("★ Favorites ({})", st.favorite_gifs.len());
                        if ui
                            .add(egui::Button::selectable(
                                self.modals.gif_tab_favorites,
                                fav_label,
                            ))
                            .clicked()
                        {
                            self.modals.gif_tab_favorites = true;
                            if !st.frecency_loaded {
                                let _ = self.cmds.send(Cmd::FetchFrecency);
                            }
                        }
                        if ui
                            .add(egui::Button::selectable(
                                !self.modals.gif_tab_favorites,
                                "Search / Trending",
                            ))
                            .clicked()
                        {
                            self.modals.gif_tab_favorites = false;
                            if st.gif_results.is_empty() && !st.gif_loading {
                                let _ = self.cmds.send(Cmd::TrendingGifs);
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("↻ Reload").clicked() {
                                if self.modals.gif_tab_favorites {
                                    let _ = self.cmds.send(Cmd::FetchFrecency);
                                } else if self.modals.gif_query.trim().is_empty() {
                                    let _ = self.cmds.send(Cmd::TrendingGifs);
                                } else {
                                    let _ = self
                                        .cmds
                                        .send(Cmd::SearchGifs(self.modals.gif_query.clone()));
                                }
                            }
                        });
                    });
                    ui.separator();

                    if self.modals.gif_tab_favorites {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.modals.gif_fav_filter)
                                .hint_text("Filter favorited GIFs by URL/name…")
                                .desired_width(ui.available_width()),
                        );
                        ui.add_space(6.0);
                        if !st.frecency_loaded {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new("Loading favorited GIFs from Discord…")
                                        .color(theme::TEXT_MUTED),
                                );
                            });
                        } else if st.favorite_gifs.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "No favorited GIFs yet. Click ★ on any GIF in chat or Search!",
                                )
                                .color(theme::TEXT_MUTED),
                            );
                        } else {
                            let filter = self.modals.gif_fav_filter.trim().to_ascii_lowercase();
                            let items: Vec<FavoriteGif> = st
                                .favorite_gifs
                                .iter()
                                .filter(|g| {
                                    filter.is_empty()
                                        || g.url.to_ascii_lowercase().contains(&filter)
                                        || g.src.to_ascii_lowercase().contains(&filter)
                                })
                                .cloned()
                                .collect();
                            let row_count = items.len().div_ceil(2);
                            let tile_w = 232.0;
                            let tile_h = 136.0;
                            let row_h = tile_h + 36.0;
                            egui::ScrollArea::vertical()
                                .id_salt("gif_fav_scroll")
                                .max_height(370.0)
                                .show_rows(ui, row_h, row_count, |ui, row_range| {
                                    for row_idx in row_range {
                                        let start = row_idx * 2;
                                        let end = (start + 2).min(items.len());
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            for gif in &items[start..end] {
                                                let preview_url =
                                                    gif_preview_image_url(&gif.url, &gif.src);
                                                egui::Frame::new()
                                                    .fill(theme::BG_SIDEBAR)
                                                    .corner_radius(6.0)
                                                    .inner_margin(4.0)
                                                    .show(ui, |ui| {
                                                        ui.set_width(tile_w);
                                                        let (rect, resp) = ui.allocate_exact_size(
                                                            egui::vec2(tile_w, tile_h),
                                                            egui::Sense::click(),
                                                        );
                                                        if let Some(tex_id) =
                                                            self.tex.get_or_request(
                                                                ctx,
                                                                &preview_url,
                                                                &st.images,
                                                                &self.cmds,
                                                            )
                                                        {
                                                            let sz = self
                                                                .tex
                                                                .image_size(&preview_url)
                                                                .unwrap_or(egui::vec2(
                                                                    tile_w, tile_h,
                                                                ));
                                                            let scale = (rect.width() / sz.x.max(1.0))
                                                                .min(rect.height() / sz.y.max(1.0));
                                                            let draw_sz = sz * scale;
                                                            let draw_rect =
                                                                egui::Rect::from_center_size(
                                                                    rect.center(),
                                                                    draw_sz,
                                                                );
                                                            ui.painter().image(
                                                                tex_id,
                                                                draw_rect,
                                                                egui::Rect::from_min_max(
                                                                    egui::pos2(0.0, 0.0),
                                                                    egui::pos2(1.0, 1.0),
                                                                ),
                                                                egui::Color32::WHITE,
                                                            );
                                                        } else {
                                                            ui.painter().rect_filled(
                                                                rect,
                                                                4.0,
                                                                theme::BG_INPUT,
                                                            );
                                                            let short = gif_short_label(&gif.url);
                                                            ui.painter().text(
                                                                rect.center(),
                                                                egui::Align2::CENTER_CENTER,
                                                                format!("GIF\n{short}"),
                                                                egui::FontId::proportional(11.5),
                                                                theme::TEXT_MUTED,
                                                            );
                                                        }
                                                        if resp
                                                            .on_hover_text(format!(
                                                                "Click to send {}",
                                                                gif.url
                                                            ))
                                                            .clicked()
                                                        {
                                                            send_gif_url = Some(gif.url.clone());
                                                            close_now = true;
                                                        }
                                                        ui.horizontal(|ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(
                                                                        gif_short_label(&gif.url),
                                                                    )
                                                                    .small()
                                                                    .color(theme::TEXT_MUTED),
                                                                )
                                                                .truncate(),
                                                            );
                                                            ui.with_layout(
                                                                egui::Layout::right_to_left(
                                                                    egui::Align::Center,
                                                                ),
                                                                |ui| {
                                                                    if ui
                                                                        .small_button(
                                                                            egui::RichText::new("★")
                                                                                .color(theme::IDLE),
                                                                        )
                                                                        .on_hover_text(
                                                                            "Remove from favorites",
                                                                        )
                                                                        .clicked()
                                                                    {
                                                                        toggle_fav_gif = Some((
                                                                            gif.url.clone(),
                                                                            gif.src.clone(),
                                                                            gif.width,
                                                                            gif.height,
                                                                        ));
                                                                    }
                                                                },
                                                            );
                                                        });
                                                    });
                                            }
                                        });
                                        ui.add_space(4.0);
                                    }
                                });
                        }
                    } else {
                        ui.horizontal(|ui| {
                            let r = ui.add(
                                egui::TextEdit::singleline(&mut self.modals.gif_query)
                                    .hint_text("Search Tenor GIFs…")
                                    .desired_width((ui.available_width() - 135.0).max(120.0)),
                            );
                            let enter =
                                r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if (ui.button("Search").clicked() || enter)
                                && !self.modals.gif_query.trim().is_empty()
                            {
                                let _ = self
                                    .cmds
                                    .send(Cmd::SearchGifs(self.modals.gif_query.clone()));
                            }
                            if ui.button("Trending").clicked() {
                                let _ = self.cmds.send(Cmd::TrendingGifs);
                            }
                        });
                        ui.add_space(6.0);
                        if st.gif_loading {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new("Searching GIFs…")
                                        .color(theme::TEXT_MUTED),
                                );
                            });
                        } else if st.gif_results.is_empty() {
                            ui.label(
                                egui::RichText::new("Search for GIFs or click Trending.")
                                    .color(theme::TEXT_MUTED),
                            );
                        } else {
                            let results = st.gif_results.clone();
                            egui::ScrollArea::vertical()
                                .id_salt("gif_search_scroll")
                                .max_height(370.0)
                                .show(ui, |ui| {
                                    egui::Grid::new("gif_search_grid")
                                        .num_columns(2)
                                        .spacing([8.0, 8.0])
                                        .show(ui, |ui| {
                                            for (idx, item) in results.iter().enumerate() {
                                                let is_fav = st.favorite_gifs.iter().any(|f| {
                                                    f.url == item.url
                                                        || f.src == item.preview_url
                                                });
                                                let preview_url = gif_preview_image_url(
                                                    &item.url,
                                                    &item.preview_url,
                                                );
                                                let tile_w = 232.0;
                                                let tile_h = 136.0;
                                                egui::Frame::new()
                                                    .fill(theme::BG_SIDEBAR)
                                                    .corner_radius(6.0)
                                                    .inner_margin(4.0)
                                                    .show(ui, |ui| {
                                                        ui.set_width(tile_w);
                                                        let (rect, resp) = ui.allocate_exact_size(
                                                            egui::vec2(tile_w, tile_h),
                                                            egui::Sense::click(),
                                                        );
                                                        if let Some(tex_id) =
                                                            self.tex.get_or_request(
                                                                ctx,
                                                                &preview_url,
                                                                &st.images,
                                                                &self.cmds,
                                                            )
                                                        {
                                                            let sz = self
                                                                .tex
                                                                .image_size(&preview_url)
                                                                .unwrap_or(egui::vec2(
                                                                    tile_w, tile_h,
                                                                ));
                                                            let scale = (rect.width() / sz.x.max(1.0))
                                                                .min(rect.height() / sz.y.max(1.0));
                                                            let draw_sz = sz * scale;
                                                            let draw_rect =
                                                                egui::Rect::from_center_size(
                                                                    rect.center(),
                                                                    draw_sz,
                                                                );
                                                            ui.painter().image(
                                                                tex_id,
                                                                draw_rect,
                                                                egui::Rect::from_min_max(
                                                                    egui::pos2(0.0, 0.0),
                                                                    egui::pos2(1.0, 1.0),
                                                                ),
                                                                egui::Color32::WHITE,
                                                            );
                                                        } else {
                                                            ui.painter().rect_filled(
                                                                rect,
                                                                4.0,
                                                                theme::BG_INPUT,
                                                            );
                                                            ui.painter().text(
                                                                rect.center(),
                                                                egui::Align2::CENTER_CENTER,
                                                                "Loading GIF…",
                                                                egui::FontId::proportional(11.5),
                                                                theme::TEXT_MUTED,
                                                            );
                                                        }
                                                        if resp
                                                            .on_hover_text(format!(
                                                                "Click to send {}",
                                                                item.url
                                                            ))
                                                            .clicked()
                                                        {
                                                            send_gif_url = Some(item.url.clone());
                                                            close_now = true;
                                                        }
                                                        ui.horizontal(|ui| {
                                                            let lbl = if item.title.is_empty() {
                                                                gif_short_label(&item.url)
                                                            } else {
                                                                item.title.clone()
                                                            };
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(lbl)
                                                                        .small()
                                                                        .color(theme::TEXT_MUTED),
                                                                )
                                                                .truncate(),
                                                            );
                                                            ui.with_layout(
                                                                egui::Layout::right_to_left(
                                                                    egui::Align::Center,
                                                                ),
                                                                |ui| {
                                                                    let star = if is_fav {
                                                                        egui::RichText::new("★")
                                                                            .color(theme::IDLE)
                                                                    } else {
                                                                        egui::RichText::new("☆")
                                                                            .color(theme::TEXT_MUTED)
                                                                    };
                                                                    if ui
                                                                        .small_button(star)
                                                                        .on_hover_text(if is_fav {
                                                                            "Remove from favorites"
                                                                        } else {
                                                                            "Add to favorites"
                                                                        })
                                                                        .clicked()
                                                                    {
                                                                        toggle_fav_gif = Some((
                                                                            item.url.clone(),
                                                                            item.preview_url.clone(),
                                                                            item.width,
                                                                            item.height,
                                                                        ));
                                                                    }
                                                                },
                                                            );
                                                        });
                                                    });
                                                if idx % 2 == 1 {
                                                    ui.end_row();
                                                }
                                            }
                                        });
                                });
                        }
                    }
                });
            self.modals.gif_picker = open && !close_now;
        }

        // ===================== EMOJI PICKER MODAL (STANDARD + SERVER CUSTOM) =====================
        if self.modals.emoji_picker {
            let mut open = self.modals.emoji_picker;
            let mut close_now = false;
            egui::Window::new("Emoji Picker")
                .open(&mut open)
                .collapsible(false)
                .default_size([380.0, 420.0])
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-18.0, -64.0))
                .show(ctx, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.modals.emoji_query)
                            .hint_text("Search emojis…")
                            .desired_width(ui.available_width()),
                    );
                    ui.separator();
                    let q = self.modals.emoji_query.trim().to_ascii_lowercase();
                    egui::ScrollArea::vertical()
                        .id_salt("emoji_picker_scroll")
                        .max_height(350.0)
                        .show(ui, |ui| {
                            if q.is_empty() {
                                ui.label(
                                    egui::RichText::new("STANDARD EMOJIS")
                                        .small()
                                        .strong()
                                        .color(theme::TEXT_MUTED),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                    for &em in STANDARD_EMOJIS {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new(em).size(18.0),
                                                )
                                                .frame(false),
                                            )
                                            .clicked()
                                        {
                                            insert_emoji_text = Some(em.to_string());
                                            close_now = true;
                                        }
                                    }
                                });
                                ui.separator();
                            }

                            // Current server custom emojis first, then other servers if searching.
                            for g in &st.guilds {
                                if g.emojis.is_empty() {
                                    continue;
                                }
                                let is_cur = self.guild.as_deref() == Some(g.id.as_str());
                                if q.is_empty() && !is_cur {
                                    continue;
                                }
                                let matched: Vec<&model::GuildEmoji> = g
                                    .emojis
                                    .iter()
                                    .filter(|e| {
                                        q.is_empty()
                                            || e.name.to_ascii_lowercase().contains(&q)
                                    })
                                    .collect();
                                if matched.is_empty() {
                                    continue;
                                }
                                ui.label(
                                    egui::RichText::new(g.name.to_uppercase())
                                        .small()
                                        .strong()
                                        .color(theme::TEXT_MUTED),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                                    for em in matched {
                                        let url = em.url(48);
                                        let (rect, resp) = ui.allocate_exact_size(
                                            egui::vec2(30.0, 30.0),
                                            egui::Sense::click(),
                                        );
                                        if resp.hovered() {
                                            ui.painter().rect_filled(
                                                rect,
                                                4.0,
                                                theme::BG_SELECTED,
                                            );
                                        }
                                        if let Some(tex_id) = self.tex.get_or_request(
                                            ctx,
                                            &url,
                                            &st.images,
                                            &self.cmds,
                                        ) {
                                            ui.painter().image(
                                                tex_id,
                                                rect.shrink(2.0),
                                                egui::Rect::from_min_max(
                                                    egui::pos2(0.0, 0.0),
                                                    egui::pos2(1.0, 1.0),
                                                ),
                                                egui::Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().text(
                                                rect.center(),
                                                egui::Align2::CENTER_CENTER,
                                                truncate_chars(&em.name, 3),
                                                egui::FontId::proportional(9.5),
                                                theme::TEXT_MUTED,
                                            );
                                        }
                                        if resp
                                            .on_hover_text(format!(":{}:", em.name))
                                            .clicked()
                                        {
                                            insert_emoji_text = Some(em.markdown_tag());
                                            close_now = true;
                                        }
                                    }
                                });
                                ui.add_space(6.0);
                            }
                        });
                });
            self.modals.emoji_picker = open && !close_now;
        }

        // ===================== STATUS SWITCHER POPUP =====================
        if self.modals.status_menu {
            egui::Area::new(egui::Id::new("dcmod_status_menu"))
                .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(76.0, -58.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(theme::BG_RAIL)
                        .stroke(egui::Stroke::new(1.0, theme::BG_INPUT))
                        .corner_radius(8.0)
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.set_min_width(175.0);
                            ui.label(
                                egui::RichText::new("SET STATUS")
                                    .small()
                                    .strong()
                                    .color(theme::TEXT_MUTED),
                            );
                            ui.separator();
                            let options = [
                                (PresenceStatus::Online, "● Online", theme::ONLINE),
                                (PresenceStatus::Idle, "● Idle", theme::IDLE),
                                (PresenceStatus::Dnd, "● Do Not Disturb", theme::SNIPE_RED),
                                (PresenceStatus::Offline, "○ Invisible", theme::TEXT_MUTED),
                            ];
                            for (status, label, col) in options {
                                let selected = st.my_status == status;
                                if ui
                                    .add(egui::Button::selectable(
                                        selected,
                                        egui::RichText::new(label).color(col),
                                    ))
                                    .clicked()
                                {
                                    set_my_status = Some(status);
                                    self.modals.status_menu = false;
                                }
                            }
                        });
                });
        }

        // Image Lightbox overlay.
        if let Some(lb) = &self.lightbox {
            let close = media::draw_lightbox(
                ctx,
                &mut self.tex,
                &st.images,
                &self.cmds,
                &lb.url,
                &lb.title,
                &mut media_actions,
            );
            if close {
                self.lightbox = None;
            }
        }

        // Toast pill bottom-right.
        if let Some(toast) = st.active_toast() {
            let toast_text = toast.to_string();
            egui::Area::new(egui::Id::new("dcmod_toast"))
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -64.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(theme::BG_RAIL)
                        .stroke(egui::Stroke::new(1.0, theme::BLURPLE))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(toast_text)
                                    .color(theme::TEXT_PRIMARY)
                                    .strong(),
                            );
                        });
                });
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }

        // ===================== APPLY DEFERRED MUTATIONS =====================
        if let Some(g) = pick_guild {
            self.guild = g;
            self.channel_filter.clear();
        }
        if let Some(ch) = pick_channel {
            self.select_channel(st, ch);
        }
        if let Some(dm_id) = close_dm_id {
            if self.channel.as_deref() == Some(dm_id.as_str()) {
                self.channel = None;
                st.active_channel = None;
            }
            let _ = self.cmds.send(Cmd::CloseDm(dm_id));
        }
        if let Some(gid) = mark_guild_read_id {
            self.mark_guild_read(st, &gid);
        }
        if let Some(cid) = mark_channel_read_id {
            self.mark_channel_read(st, &cid);
            st.set_toast("Marked channel as read");
        }
        if reload_icons_now {
            self.reload_server_icons(st);
        }
        if let Some(fk) = toggle_folder_key {
            if !st.settings.collapsed_folders.remove(&fk) {
                st.settings.collapsed_folders.insert(fk);
            }
            save_settings_flag = true;
        }
        if let Some(status) = set_my_status {
            st.my_status = status;
            let status_str = match status {
                PresenceStatus::Online => "online",
                PresenceStatus::Idle => "idle",
                PresenceStatus::Dnd => "dnd",
                PresenceStatus::Offline => "invisible",
            };
            let _ = self.gw_cmds.send(GwCmd::UpdatePresence {
                status: status_str.to_string(),
            });
            st.set_toast(format!("Status set to {status_str}"));
        }
        if let Some((url, src, w, h)) = toggle_fav_gif {
            self.toggle_favorite_gif(st, url, src, w, h);
        }
        if let Some(gif_url) = send_gif_url {
            if let Some(ch) = self.channel.clone() {
                let reply = self.reply_to.take().map(|r| r.message_id);
                let _ = self.cmds.send(Cmd::Send {
                    channel_id: ch,
                    content: gif_url,
                    reply_to: reply,
                    uploads: Vec::new(),
                });
                self.scroll_to_bottom = true;
            }
        }
        if let Some(em_txt) = insert_emoji_text {
            if !self.input.is_empty() && !self.input.ends_with(' ') {
                self.input.push(' ');
            }
            self.input.push_str(&em_txt);
            self.input.push(' ');
            self.focus_input = true;
        }
        for (uid, vol) in voice_user_vol_changes {
            let clamped = vol.clamp(0.0, 2.0);
            if (clamped - 1.0).abs() < 0.01 {
                st.settings.voice_user_volumes.remove(&uid);
            } else {
                st.settings.voice_user_volumes.insert(uid.clone(), clamped);
            }
            let _ = self.voice_cmds.send(VoiceCmd::SetUserVolume {
                user_id: uid,
                volume: clamped,
            });
            save_settings_flag = true;
        }
        for (uid, muted) in voice_user_mute_changes {
            if muted {
                st.settings.voice_user_muted.insert(uid.clone());
            } else {
                st.settings.voice_user_muted.remove(&uid);
            }
            let _ = self.voice_cmds.send(VoiceCmd::SetUserLocalMute {
                user_id: uid,
                muted,
            });
            save_settings_flag = true;
        }
        if let Some((ch, mid)) = remove_local_msg {
            if let Some(list) = st.messages.get_mut(&ch) {
                list.retain(|m| m.id != mid);
            }
            st.set_toast("Removed sniped message locally");
        }
        if let Some(rep) = start_reply {
            self.editing = None;
            self.reply_to = Some(rep);
            self.focus_input = true;
        }
        if let Some((mid, content)) = start_edit {
            self.reply_to = None;
            self.editing = Some(ActiveEdit { message_id: mid });
            self.input = content;
            self.focus_input = true;
        }
        if let Some((ch, mid)) = delete_msg {
            let _ = self.cmds.send(Cmd::Delete {
                channel_id: ch,
                message_id: mid,
            });
        }
        if let Some(cmd) = send_cmd {
            let _ = self.cmds.send(cmd);
        }
        if !media_actions.is_empty() {
            let active_ch = self.channel.clone();
            self.apply_media_actions(st, active_ch.as_deref(), media_actions);
        }
        if save_settings_flag {
            let _ = settings::save_settings(&st.settings);
        }
        if voice_cfg_changed {
            self.push_voice_audio_config(st);
        }
        if refresh_audio_devices {
            let _ = self.voice_cmds.send(VoiceCmd::RefreshDevices);
            st.set_toast("Refreshed audio devices");
        }
        if do_toggle_mute {
            self.toggle_voice_mute(st);
        }
        if do_toggle_deaf {
            self.toggle_voice_deaf(st);
        }
        if do_disconnect_voice {
            self.disconnect_voice(st);
        }
        if let Some((gid, cid, cname)) = join_voice {
            self.join_voice_channel(st, gid, cid, cname);
        }
    }
}

fn find_channel_header(st: &State, ch_id: &str) -> (String, Option<String>) {
    if let Some(dm) = st.dms.iter().find(|c| c.id == ch_id) {
        return (format!("@ {}", dm.name), dm.topic.clone());
    }
    for g in &st.guilds {
        for sec in &g.sections {
            if let Some(c) = sec.channels.iter().find(|c| c.id == ch_id) {
                return (format!("{} {}", c.kind.prefix(), c.name), c.topic.clone());
            }
        }
    }
    (ch_id.to_string(), None)
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

fn paint_rail_pill(painter: &egui::Painter, rect: egui::Rect, height: f32) {
    let pill = egui::Rect::from_center_size(
        egui::pos2(rect.left() - 5.0, rect.center().y),
        egui::vec2(4.0, height),
    );
    painter.rect_filled(pill, 2.0, theme::TEXT_PRIMARY);
}

fn paint_corner_badge(painter: &egui::Painter, rect: egui::Rect, count: u32) {
    let center = egui::pos2(rect.right() - 4.0, rect.bottom() - 4.0);
    painter.circle_filled(center, 9.0, theme::BG_RAIL);
    painter.circle_filled(center, 7.5, theme::SNIPE_RED);
    let label = if count > 9 { "9+".to_string() } else { count.to_string() };
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(9.5),
        theme::TEXT_PRIMARY,
    );
}

const STANDARD_EMOJIS: &[&str] = &[
    "😀", "😂", "🤣", "😊", "😍", "🥰", "😎", "🤔",
    "😭", "😤", "😡", "🤯", "😱", "😴", "🥳", "🫡",
    "👍", "👎", "👏", "🙌", "🙏", "🤝", "✌️", "🫶",
    "🔥", "💀", "✨", "💯", "❤️", "💔", "⭐", "⚡",
    "👀", "🎉", "🎊", "🚀", "💻", "🎮", "🎵", "🔊",
    "✅", "❌", "⚠️", "❓", "💡", "📌", "📎", "🛡️",
];

/// Map video-only Tenor preview URLs (`...AAAPo/...mp4`) to a static/animated GIF URL that
/// the Rust `image` decoder can render cleanly in the GIF picker.
fn upload_from_path(path: &std::path::Path) -> Option<PendingUpload> {
                let bytes = std::fs::read(path).ok()?;
                let filename = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
                    .to_string();
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let mime = match ext.as_str() {
                    "png" => "image/png",
                    "jpg" | "jpeg" => "image/jpeg",
                    "gif" => "image/gif",
                    "webp" => "image/webp",
                    "mp4" => "video/mp4",
                    "webm" => "video/webm",
                    "txt" | "log" | "md" => "text/plain",
                    "json" => "application/json",
                    _ => "application/octet-stream",
                }
                .to_string();
                let preview = if mime.starts_with("image/") {
                    image::load_from_memory(&bytes).ok().map(|img| {
                        let thumb = img.thumbnail(96, 96).to_rgba8();
                        egui::ColorImage::from_rgba_unmultiplied(
                            [thumb.width() as usize, thumb.height() as usize],
                            &thumb,
                        )
                    })
                } else {
                    None
                };
                Some(PendingUpload {
                    filename,
                    bytes,
                    mime,
                    preview,
                })
}

#[cfg(windows)]
fn os_ctrl_v_down() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn GetAsyncKeyState(vkey: i32) -> i16;
        fn GetForegroundWindow() -> isize;
        fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    }
    // SAFETY: plain Win32 queries with a valid out-pointer.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
        pid == std::process::id() && GetAsyncKeyState(0x11) < 0 && GetAsyncKeyState(0x56) < 0
    }
}

#[cfg(not(windows))]
fn os_ctrl_v_down() -> bool {
    false
}

fn gif_preview_image_url(url: &str, src: &str) -> String {
    let candidate = if !src.is_empty() { src } else { url };
    let lower = candidate.to_ascii_lowercase();
    if lower.contains("media.tenor.com/") && (lower.ends_with(".mp4") || lower.ends_with(".webm")) {
        let mut mapped = candidate.to_string();
        for suffix in ["AAAPo/", "AAAP1/", "AAAP3/", "AAAPs/", "AAAPu/"] {
            if mapped.contains(suffix) {
                mapped = mapped.replace(suffix, "AAAAM/");
                break;
            }
        }
        if let Some(stem) = mapped.strip_suffix(".mp4").or_else(|| mapped.strip_suffix(".webm")) {
            return format!("{stem}.gif");
        }
    }
    candidate.to_string()
}

fn gif_short_label(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let seg = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let clean = seg.split('?').next().unwrap_or(seg);
    truncate_chars(clean, 24)
}

fn paint_voice_corner_badge(painter: &egui::Painter, rect: egui::Rect) {
    let center = egui::pos2(rect.right() - 4.0, rect.top() + 5.0);
    painter.circle_filled(center, 9.0, theme::BG_RAIL);
    painter.circle_filled(center, 7.5, theme::ONLINE);
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        "🔊",
        egui::FontId::proportional(8.5),
        theme::BG_RAIL,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_guild_rail_icon(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    tex: &mut TextureCache,
    images: &HashMap<String, model::ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    g: &model::Guild,
    selected: bool,
    in_voice: bool,
    pick_guild: &mut Option<Option<String>>,
    mark_guild_read_id: &mut Option<String>,
    reload_icons_now: &mut bool,
    media_actions: &mut Vec<MediaAction>,
) {
    let initials = g.initials();
    let resp = media::draw_server_icon(
        ui,
        ctx,
        tex,
        images,
        cmds,
        g.icon.as_deref(),
        &initials,
        44.0,
    );
    let rect = resp.rect;
    if selected {
        paint_rail_pill(ui.painter(), rect, 32.0);
    } else if g.unread {
        paint_rail_pill(ui.painter(), rect, 8.0);
    }
    if g.mention_count > 0 {
        paint_corner_badge(ui.painter(), rect, g.mention_count);
    }
    if in_voice {
        paint_voice_corner_badge(ui.painter(), rect);
    }
    let resp = resp.on_hover_text(&g.name);
    if resp.clicked() {
        *pick_guild = Some(Some(g.id.clone()));
    }
    resp.context_menu(|ui| {
        ui.label(egui::RichText::new(&g.name).strong());
        ui.separator();
        if ui.button("Mark Server as Read").clicked() {
            *mark_guild_read_id = Some(g.id.clone());
            ui.close();
        }
        if ui.button("Reload Server Icons").clicked() {
            *reload_icons_now = true;
            ui.close();
        }
        ui.separator();
        if let Some(icon_url) = &g.icon {
            if ui.button("Copy Server Icon").clicked() {
                let hires = icon_url.replace("size=64", "size=1024");
                media_actions.push(MediaAction::CopyImage {
                    url: hires,
                    label: format!("{} icon", g.name),
                });
                ui.close();
            }
        }
        if ui.button("Copy Server ID").clicked() {
            media_actions.push(MediaAction::CopyText {
                text: g.id.clone(),
                label: "Server ID".into(),
            });
            ui.close();
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_voice_user_context_menu(
    ui: &mut egui::Ui,
    user_id: &str,
    name: &str,
    is_self: bool,
    cur_vol: f32,
    cur_local_mute: bool,
    srv_hires: Option<&str>,
    glob_hires: Option<&str>,
    vol_changes: &mut Vec<(String, f32)>,
    mute_changes: &mut Vec<(String, bool)>,
    actions: &mut Vec<MediaAction>,
) {
    ui.label(egui::RichText::new(name).strong());
    ui.separator();
    if !is_self {
        let mut vol = cur_vol;
        let pct = (vol * 100.0).round() as i32;
        ui.label(
            egui::RichText::new(format!("User Volume: {pct}%"))
                .small()
                .color(theme::TEXT_MUTED),
        );
        if ui
            .add(
                egui::Slider::new(&mut vol, 0.0..=2.0)
                    .step_by(0.05)
                    .show_value(false),
            )
            .changed()
        {
            vol_changes.push((user_id.to_string(), vol));
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for (lbl, v) in [("0%", 0.0), ("50%", 0.5), ("100%", 1.0), ("150%", 1.5), ("200%", 2.0)]
            {
                if ui.small_button(lbl).clicked() {
                    vol_changes.push((user_id.to_string(), v));
                }
            }
        });
        let mut muted = cur_local_mute;
        if ui.checkbox(&mut muted, "Mute for me").changed() {
            mute_changes.push((user_id.to_string(), muted));
        }
        ui.separator();
    }
    if let Some(h) = srv_hires {
        if ui.button("Copy Server Avatar").clicked() {
            actions.push(MediaAction::CopyImage {
                url: h.to_string(),
                label: format!("{name}'s server avatar"),
            });
            ui.close();
        }
    }
    if let Some(h) = glob_hires {
        if ui.button("Copy Avatar").clicked() {
            actions.push(MediaAction::CopyImage {
                url: h.to_string(),
                label: format!("{name}'s avatar"),
            });
            ui.close();
        }
    }
    if ui.button("Copy User ID").clicked() {
        actions.push(MediaAction::CopyText {
            text: user_id.to_string(),
            label: "User ID".into(),
        });
        ui.close();
    }
}

fn track_hover_prefetch(slot: &mut Option<HoverPrefetch>, ch_id: &str) {
    if slot.as_ref().is_none_or(|h| h.channel_id != ch_id) {
        *slot = Some(HoverPrefetch {
            channel_id: ch_id.to_string(),
            started: Instant::now(),
            sent: false,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_dm_row(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    tex: &mut TextureCache,
    images: &HashMap<String, model::ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    dm: &Chan,
    selected: bool,
    status: Option<PresenceStatus>,
    close_dm_id: &mut Option<String>,
    mark_read_id: &mut Option<String>,
    actions: &mut Vec<MediaAction>,
) -> egui::Response {
    let fill = if selected {
        theme::BG_SELECTED
    } else {
        egui::Color32::TRANSPARENT
    };
    let frame = egui::Frame::new()
        .fill(fill)
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(6, 4));
    let mut clicked = false;
    let out = frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            media::draw_avatar(
                ui,
                ctx,
                tex,
                images,
                cmds,
                dm.icon.as_deref(),
                &dm.name,
                26.0,
                status,
            );
            let text_color = if selected || dm.unread {
                theme::TEXT_PRIMARY
            } else {
                theme::TEXT_MUTED
            };
            let mut rt = egui::RichText::new(&dm.name).color(text_color);
            if dm.unread || selected {
                rt = rt.strong();
            }
            let lbl = ui.add(
                egui::Button::new(rt)
                    .frame(false)
                    .truncate()
                    .min_size(egui::vec2((ui.available_width() - 34.0).max(40.0), 22.0)),
            );
            if lbl.clicked() {
                clicked = true;
            }
            if dm.mention_count > 0 {
                theme::draw_mention_badge(ui, dm.mention_count);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("×").color(theme::TEXT_MUTED))
                            .frame(false),
                    )
                    .on_hover_text("Close DM")
                    .clicked()
                {
                    *close_dm_id = Some(dm.id.clone());
                }
            });
        });
    });
    out.response.context_menu(|ui| {
        if ui.button("Mark as Read").clicked() {
            *mark_read_id = Some(dm.id.clone());
            ui.close();
        }
        ui.separator();
        if let Some(url) = &dm.icon_hires {
            if ui.button("Copy Avatar").clicked() {
                actions.push(MediaAction::CopyImage {
                    url: url.clone(),
                    label: format!("{}'s avatar", dm.name),
                });
                ui.close();
            }
        }
        if let Some(uid) = &dm.recipient_id {
            if ui.button("Copy User ID").clicked() {
                actions.push(MediaAction::CopyText {
                    text: uid.clone(),
                    label: "User ID".into(),
                });
                ui.close();
            }
        }
        ui.separator();
        if ui
            .button(egui::RichText::new("Close DM").color(theme::SNIPE_RED))
            .clicked()
        {
            *close_dm_id = Some(dm.id.clone());
            ui.close();
        }
    });
    if clicked {
        out.response.union(ui.interact(
            out.response.rect,
            ui.id().with(&dm.id),
            egui::Sense::click(),
        ))
    } else {
        out.response
    }
}

fn draw_mic_meter(ui: &mut egui::Ui, level: f32, threshold: f32) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 6.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, theme::BG_INPUT);
    let norm_lvl = (level * 4.0).clamp(0.0, 1.0);
    if norm_lvl > 0.005 {
        let fill_rect = egui::Rect::from_min_max(
            rect.min,
            egui::pos2(rect.min.x + rect.width() * norm_lvl, rect.max.y),
        );
        let fill_col = if level >= threshold {
            theme::ONLINE
        } else {
            theme::TEXT_MUTED
        };
        painter.rect_filled(fill_rect, 3.0, fill_col);
    }
    let norm_thr = (threshold * 4.0).clamp(0.02, 0.98);
    let tx = rect.min.x + rect.width() * norm_thr;
    painter.line_segment(
        [egui::pos2(tx, rect.min.y - 1.0), egui::pos2(tx, rect.max.y + 1.0)],
        egui::Stroke::new(1.5, theme::IDLE),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_guild_channel_row(
    ui: &mut egui::Ui,
    c: &Chan,
    selected: bool,
    voice_connected: bool,
    open_voice_text: &mut bool,
    ctx_join_voice: &mut bool,
    mark_read_id: &mut Option<String>,
    actions: &mut Vec<MediaAction>,
) -> egui::Response {
    let is_voice = c.kind == ChanKind::Voice;
    let text_color = if voice_connected {
        theme::ONLINE
    } else if selected || c.unread {
        theme::TEXT_PRIMARY
    } else {
        theme::TEXT_MUTED
    };
    let mut label = egui::RichText::new(format!("{} {}", c.kind.prefix(), c.name)).color(text_color);
    if c.unread || selected || voice_connected {
        label = label.strong();
    }
    let right_reserve = if is_voice {
        26.0
    } else if c.mention_count > 0 {
        28.0
    } else {
        0.0
    };
    let resp = ui
        .horizontal(|ui| {
            let btn = ui.add_sized(
                [(ui.available_width() - right_reserve).max(60.0), 24.0],
                egui::Button::selectable(selected || voice_connected, label),
            );
            if is_voice {
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("💬").small().color(theme::TEXT_MUTED),
                        )
                        .frame(false),
                    )
                    .on_hover_text("Open voice text chat")
                    .clicked()
                {
                    *open_voice_text = true;
                }
            } else if c.mention_count > 0 {
                theme::draw_mention_badge(ui, c.mention_count);
            }
            btn
        })
        .inner;
    resp.context_menu(|ui| {
        if is_voice {
            if ui.button("Join Voice").clicked() {
                *ctx_join_voice = true;
                ui.close();
            }
            if ui.button("Open Voice Text Chat").clicked() {
                *open_voice_text = true;
                ui.close();
            }
            ui.separator();
        }
        if ui.button("Mark as Read").clicked() {
            *mark_read_id = Some(c.id.clone());
            ui.close();
        }
        if ui.button("Copy Channel ID").clicked() {
            actions.push(MediaAction::CopyText {
                text: c.id.clone(),
                label: "Channel ID".into(),
            });
            ui.close();
        }
    });
    resp
}

fn draw_avatar_copy_items(ui: &mut egui::Ui, m: &Msg, actions: &mut Vec<MediaAction>) {
    if let Some(srv_hires) = &m.server_avatar_hires {
        if ui.button("Copy Server Avatar").clicked() {
            actions.push(MediaAction::CopyImage {
                url: srv_hires.clone(),
                label: format!("{}'s server avatar", m.author),
            });
            ui.close();
        }
    }
    if let Some(hires) = &m.avatar_hires {
        if ui.button("Copy Avatar").clicked() {
            actions.push(MediaAction::CopyImage {
                url: hires.clone(),
                label: format!("{}'s avatar", m.author),
            });
            ui.close();
        }
    }
    if ui.button("Copy User ID").clicked() {
        actions.push(MediaAction::CopyText {
            text: m.author_id.clone(),
            label: "User ID".into(),
        });
        ui.close();
    }
}

fn main() -> eframe::Result {
    logger::init();
    logger::info("app", "dcmod-native v2 starting");

    let loaded_settings = settings::load_settings();
    let initial_scale = loaded_settings.ui_scale;
    let st = Arc::new(Mutex::new(State {
        status: "Connecting…".into(),
        my_status: PresenceStatus::Online,
        settings: loaded_settings,
        ..Default::default()
    }));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (gw_tx, gw_rx) = mpsc::unbounded_channel();
    let (voice_tx, voice_rx) = mpsc::unbounded_channel();
    let voice_tx_app = voice_tx.clone();
    let tok = load_token();
    let st2 = st.clone();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Discord (DCMod Native v2)")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([260.0, 200.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Discord (DCMod Native v2)",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            theme::apply_discord_theme(&ctx, initial_scale);

            match tok {
                None => {
                    logger::warn("app", "no Discord token found in DCMOD_TOKEN or Credential Manager");
                    st2.lock().unwrap().status =
                        "No token. Set DCMOD_TOKEN or run rust\\set-token.ps1".into();
                }
                Some(t) => {
                    std::thread::spawn(move || {
                        let rt = tokio::runtime::Runtime::new().expect("tokio");
                        rt.block_on(async move {
                            tokio::spawn(rest::run_rest(
                                t.clone(),
                                st2.clone(),
                                ctx.clone(),
                                cmd_rx,
                            ));
                            tokio::spawn(voice::run_voice_manager(
                                st2.clone(),
                                ctx.clone(),
                                voice_rx,
                            ));
                            gateway::run_gateway(t, st2, ctx, gw_rx, voice_tx).await;
                        });
                    });
                }
            }

            Ok(Box::new(App {
                st,
                cmds: cmd_tx,
                gw_cmds: gw_tx,
                voice_cmds: voice_tx_app,
                tex: TextureCache::new(),
                guild: None,
                channel: None,
                channel_filter: String::new(),
                input: String::new(),
                reply_to: None,
                editing: None,
                uploads: Vec::new(),
                lightbox: None,
                revealed_spoilers: HashSet::new(),
                expanded_edits: HashSet::new(),
                hover_prefetch: None,
                last_typing_sent: None,
                modals: Modals::default(),
                applied_scale: initial_scale,
                scroll_to_bottom: false,
                focus_input: false,
                paste_was_down: false,
                gif_prefetched: false,
                gif_fetch_sent: false,
                muted_guild_count: 0,
                initial_sync_done: false,
            }))
        }),
    )
}
