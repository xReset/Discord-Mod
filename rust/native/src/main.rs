#![windows_subsystem = "windows"]
//! DCMod Native v2: fast, zero-telemetry native Rust Discord client (egui).
//!
//! Includes DiscordMod v1 customizations (deleted-message snipe, edit-snipe, ghost-ping
//! detection, hi-res Copy Avatar & Copy Server Avatar, hover-prefetch, channel retention,
//! collapsible sidebars, no window min-size lock) alongside core Discord chat features.
//!
//! Token: env DCMOD_TOKEN, else Windows Credential Manager (service "dcmod", user "token").
//! Set it with rust\set-token.ps1. Never committed, never logged.

mod emoji;
mod frecency;
mod gateway;
mod icons;
mod logger;
mod markdown;
mod media;
mod model;
mod rail;
mod rest;
mod screenshare;
mod screenshare_capture;
mod screenshare_rtp;
mod settings;
mod shortcut;
mod theme;
mod voice;
mod voice_audio;
mod voice_crypto;

use eframe::egui;
use media::{MediaAction, TextureCache};
use model::{
    message_link, CaptureSource, Chan, ChanKind, Cmd, FavoriteGif, GwCmd, Msg, PendingUpload,
    PresenceStatus, ResolveCtx, ScreenFps, ScreenPreset, ScreenQuality, ScreenShareCmd,
    ScreenShareConfig, ScreenShareStatus, State, VideoEncoderPref, VoiceCmd,
    VoiceConnectionStatus,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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
    quick_sel: usize,
    quick_autofilled: bool,
    search_open: bool,
    search_query: String,
    gif_picker: bool,
    gif_tab_favorites: bool,
    gif_query: String,
    /// Focus the GIF picker's search/filter box on the next frame.
    gif_focus: bool,
    /// Live search: last query sent, and the latest edit waiting out the debounce.
    gif_sent_query: String,
    gif_pending: Option<(String, Instant)>,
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
            quick_sel: 0,
            quick_autofilled: false,
            search_open: false,
            search_query: String::new(),
            gif_picker: false,
            gif_tab_favorites: true,
            gif_query: String::new(),
            gif_focus: false,
            gif_sent_query: String::new(),
            gif_pending: None,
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
    screen_cmds: mpsc::UnboundedSender<ScreenShareCmd>,
    show_screen_picker: bool,
    selected_source_idx: usize,
    watch_tex: Option<egui::TextureHandle>,
    watch_tex_seq: u64,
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
    /// Composer GIF button, so a click on it is not an outside click for the picker.
    gif_btn_rect: Option<egui::Rect>,
    /// Per-channel slowmode cooldown end, set when we send a message.
    slowmode_until: HashMap<String, Instant>,
    /// Highlighted row in the @mention autocomplete.
    mention_sel: usize,
    /// Mentions picked from autocomplete: ("@Name", user id), resolved to <@id> on send.
    picked_mentions: Vec<(String, String)>,
    /// Folder rename text per folder key while its context menu is open.
    folder_name_buf: HashMap<String, String>,
    /// "guild:user" pairs already requested via op 8.
    requested_members: HashSet<String>,
    /// Open user profile card: (guild, user id, anchor).
    profile: Option<ProfileTarget>,
    /// Last member-search query sent to the gateway (avoids resending every frame).
    last_member_query: Option<String>,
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
        self.stop_screenshare(st);
        self.stop_watching_stream(st);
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

    fn start_or_update_screenshare(&mut self, st: &mut State, config: ScreenShareConfig) {
        if !st.screenshare.ffmpeg_available {
            st.set_toast("FFmpeg not found in PATH — required for screen sharing");
            return;
        }
        let Some(channel_id) = st.voice.connected_channel_id.clone() else {
            st.set_toast("Join a voice channel before sharing your screen");
            return;
        };
        let guild_id = st.voice.connected_guild_id.clone();

        // Persist user's chosen quality/FPS/preset/encoder preferences.
        st.settings.screen_quality = config.quality;
        st.settings.screen_fps = config.fps;
        st.settings.screen_preset = config.preset;
        st.settings.screen_encoder = config.encoder_pref;
        st.settings.screen_share_audio = config.share_audio;
        let _ = settings::save_settings(&st.settings);

        if st.screenshare.is_live() {
            st.screenshare.active_config = Some(config.clone());
            let _ = self.screen_cmds.send(ScreenShareCmd::UpdateConfig(config));
            st.set_toast("Updated stream quality");
            return;
        }

        st.screenshare.active_config = Some(config);
        st.screenshare.status = ScreenShareStatus::Signaling;
        st.screenshare.paused = false;
        st.screenshare.pending_stream_key = None;
        st.screenshare.pending_rtc_server_id = None;
        st.screenshare.pending_stream_server = None;
        st.screenshare.pending_connect = None;
        st.screenshare.pending_stop = false;

        let _ = self.gw_cmds.send(GwCmd::StreamCreate {
            guild_id,
            channel_id,
        });
    }

    fn stop_screenshare(&mut self, st: &mut State) {
        if let Some(key) = st
            .screenshare
            .active_stream_key
            .take()
            .or_else(|| st.screenshare.pending_stream_key.take())
        {
            let _ = self.gw_cmds.send(GwCmd::StreamDelete { stream_key: key });
        }
        let _ = self.screen_cmds.send(ScreenShareCmd::StopBroadcast);
        st.screenshare.status = ScreenShareStatus::Idle;
        st.screenshare.paused = false;
        st.screenshare.viewer_ids.clear();
        st.screenshare.pending_rtc_server_id = None;
        st.screenshare.pending_stream_server = None;
        st.screenshare.pending_connect = None;
        st.screenshare.pending_stop = false;
    }

    fn toggle_screenshare_pause(&mut self, st: &mut State) {
        let next = !st.screenshare.paused;
        st.screenshare.paused = next;
        if let Some(key) = st.screenshare.active_stream_key.clone() {
            let _ = self.gw_cmds.send(GwCmd::StreamSetPaused {
                stream_key: key,
                paused: next,
            });
        }
        let _ = self.screen_cmds.send(ScreenShareCmd::SetPaused(next));
    }

    fn watch_user_stream(
        &mut self,
        st: &mut State,
        guild_id: Option<String>,
        channel_id: String,
        streamer_id: String,
    ) {
        let stream_key = match guild_id {
            Some(gid) => format!("guild:{gid}:{channel_id}:{streamer_id}"),
            None => format!("call:{channel_id}:{streamer_id}"),
        };
        st.screenshare.watching_stream_key = Some(stream_key.clone());
        st.screenshare.watching_streamer_id = Some(streamer_id);
        st.screenshare.watching_status = ScreenShareStatus::Signaling;
        st.screenshare.watching_frame = None;
        st.screenshare.pending_watch_rtc_server_id = None;
        st.screenshare.pending_watch_server = None;
        st.screenshare.pending_watch_connect = None;
        let _ = self.gw_cmds.send(GwCmd::StreamWatch { stream_key });
    }

    fn stop_watching_stream(&mut self, st: &mut State) {
        if let Some(key) = st.screenshare.watching_stream_key.take() {
            let _ = self.gw_cmds.send(GwCmd::StreamDelete { stream_key: key });
        }
        let _ = self.screen_cmds.send(ScreenShareCmd::StopWatch);
        st.screenshare.watching_streamer_id = None;
        st.screenshare.watching_status = ScreenShareStatus::Idle;
        st.screenshare.watching_frame = None;
        self.watch_tex = None;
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
        if let Some(gid) = st
            .guilds
            .iter()
            .find(|g| {
                g.sections
                    .iter()
                    .any(|s| s.channels.iter().any(|c| c.id == ch_id))
            })
            .map(|g| g.id.clone())
        {
            let _ = self.gw_cmds.send(GwCmd::SubscribeGuild {
                guild_id: gid,
                channel_id: ch_id.clone(),
            });
        }
        if find_channel_header(st, &ch_id).2.is_forum() {
            self.channel = Some(ch_id.clone());
            st.active_channel = Some(ch_id.clone());
            let _ = self.cmds.send(Cmd::LoadForum(ch_id));
            return;
        }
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

    /// Discord behaviour: typing anywhere with nothing focused goes into the message box.
    fn type_anywhere(&mut self, ctx: &egui::Context) {
        if self.channel.is_none() || ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        let typed: String = ctx.input(|i| {
            if i.modifiers.ctrl || i.modifiers.alt || i.modifiers.command {
                return String::new();
            }
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect()
        });
        if typed.is_empty() {
            return;
        }
        // An open GIF picker takes the keystrokes, like Discord's picker search box.
        if self.modals.gif_picker {
            if self.modals.gif_tab_favorites {
                self.modals.gif_fav_filter.push_str(&typed);
            } else {
                self.modals.gif_query.push_str(&typed);
            }
            self.modals.gif_focus = true;
        } else {
            self.input.push_str(&typed);
            self.focus_input = true;
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context, st: &mut State) {
        let mut settings_changed = false;
        ctx.input(|i| {
            let ctrl = i.modifiers.command;
            if ctrl && (i.key_pressed(egui::Key::K) || i.key_pressed(egui::Key::R)) {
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
                MediaAction::FetchReactors { message_id, emoji, key } => {
                    if let Some(ch) = self.channel.as_deref() {
                        st.reactors.insert(key.clone(), None);
                        let _ = self.cmds.send(Cmd::FetchReactors {
                            channel_id: ch.to_string(),
                            message_id,
                            emoji,
                            key,
                        });
                    }
                }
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

    /// Replace the trailing `@query` with the picked name and remember its id.
    fn accept_completion(&mut self, c: &Completion) {
        self.input.truncate(c.from);
        self.input.push_str(&c.insert);
        self.input.push(' ');
        if let Some(m) = &c.mention {
            self.picked_mentions.push(m.clone());
        }
        self.mention_sel = 0;
        self.focus_input = true;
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
        let mut st_guard = st_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
                    let _ = self
                        .cmds
                        .send(Cmd::Image(gif_preview_image_url(&gif.url, &gif.src)));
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

        self.type_anywhere(ctx);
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
        let mut open_profile: Option<ProfileTarget> = None;
        let mut close_dm_id: Option<String> = None;
        let mut save_settings_flag = false;
        let mut media_actions: Vec<MediaAction> = Vec::new();
        let mut hovered_any_channel = false;
        let mut join_voice: Option<(String, String, String)> = None;
        let mut do_disconnect_voice = false;
        let mut open_screen_picker = false;
        let mut do_stop_screenshare = false;
        let mut do_toggle_screen_pause = false;
        let mut watch_stream_req: Option<(Option<String>, String, String)> = None;
        let mut do_stop_watch = false;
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
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_CHAT)
                    .inner_margin(egui::Margin::symmetric(10, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    use icons::{icon_button, ph, Tone};

                    // Channel icon + name + topic, like Discord's channel header.
                    if let Some(ch_id) = &self.channel {
                        let (title, topic, kind) = find_channel_header(st, ch_id);
                        ui.label(
                            egui::RichText::new(icons::channel_icon(kind))
                                .size(22.0)
                                .color(theme::TEXT_FAINT),
                        );
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .color(theme::TEXT_PRIMARY)
                                .size(15.5),
                        );
                        if let Some(t) = topic.filter(|t| !t.is_empty()) {
                            ui.add_space(6.0);
                            let (r, _) =
                                ui.allocate_exact_size(egui::vec2(1.0, 22.0), egui::Sense::hover());
                            ui.painter().rect_filled(r, 0.0, theme::BG_SELECTED);
                            ui.add_space(6.0);
                            let width = (ui.available_width() - 420.0).max(40.0);
                            ui.allocate_ui(egui::vec2(width, 24.0), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(t.replace('\n', " "))
                                            .color(theme::TEXT_MUTED)
                                            .size(13.0),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&t);
                            });
                        }
                    } else {
                        ui.label(
                            egui::RichText::new(ph::USERS)
                                .size(22.0)
                                .color(theme::TEXT_FAINT),
                        );
                        ui.label(
                            egui::RichText::new("Direct Messages")
                                .strong()
                                .color(theme::TEXT_PRIMARY)
                                .size(15.5),
                        );
                    }

                    // Right-aligned Discord toolbar.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        // Search pill.
                        let (r, resp) =
                            ui.allocate_exact_size(egui::vec2(150.0, 24.0), egui::Sense::click());
                        ui.painter().rect_filled(r, 4.0, theme::BG_RAIL);
                        ui.painter().text(
                            r.left_center() + egui::vec2(8.0, 0.0),
                            egui::Align2::LEFT_CENTER,
                            if self.modals.search_query.is_empty() {
                                "Search".to_string()
                            } else {
                                truncate_chars(&self.modals.search_query, 16)
                            },
                            egui::FontId::proportional(13.0),
                            theme::TEXT_MUTED,
                        );
                        icons::paint_icon(
                            ui.painter(),
                            r.right_center() - egui::vec2(12.0, 0.0),
                            ph::MAGNIFYING_GLASS,
                            14.0,
                            theme::TEXT_MUTED,
                        );
                        if resp
                            .on_hover_text("Search loaded messages (Ctrl+F)")
                            .on_hover_cursor(egui::CursorIcon::Text)
                            .clicked()
                        {
                            self.modals.search_open = true;
                        }
                        ui.add_space(4.0);

                        if self.guild.is_some()
                            && icon_button(
                                ui,
                                ph::USERS,
                                if st.settings.show_members {
                                    Tone::Active
                                } else {
                                    Tone::Normal
                                },
                                if st.settings.show_members {
                                    "Hide Member List (Ctrl+3)"
                                } else {
                                    "Show Member List (Ctrl+3)"
                                },
                            )
                            .clicked()
                        {
                            st.settings.show_members = !st.settings.show_members;
                            save_settings_flag = true;
                        }
                        if self.channel.is_some()
                            && icon_button(
                                ui,
                                ph::PUSH_PIN,
                                if self.modals.pins {
                                    Tone::Active
                                } else {
                                    Tone::Normal
                                },
                                "Pinned Messages",
                            )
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
                        let gp = icon_button(
                            ui,
                            ph::GHOST,
                            if self.modals.ghost_pings {
                                Tone::Active
                            } else {
                                Tone::Normal
                            },
                            "Ghost Pings: deleted messages that @mentioned you",
                        );
                        if gp_count > 0 {
                            paint_corner_badge(ui.painter(), gp.rect.shrink(4.0), gp_count as u32);
                        }
                        if gp.clicked() {
                            self.modals.ghost_pings = !self.modals.ghost_pings;
                        }
                        if icon_button(
                            ui,
                            ph::CHAT_CENTERED_DOTS,
                            Tone::Normal,
                            "Quick Switcher (Ctrl+R or Ctrl+K)",
                        )
                        .clicked()
                        {
                            self.modals.quick_switcher = true;
                            self.modals.quick_query.clear();
                        }
                        let zen = !st.settings.show_guilds && !st.settings.show_channels;
                        if icon_button(
                            ui,
                            ph::SIDEBAR_SIMPLE,
                            if zen { Tone::Active } else { Tone::Normal },
                            "Hide/restore sidebars (Ctrl+\\). Ctrl+1 servers, Ctrl+2 channels",
                        )
                        .clicked()
                        {
                            st.settings.show_guilds = zen;
                            st.settings.show_channels = zen;
                            if !zen {
                                st.settings.show_members = false;
                            }
                            save_settings_flag = true;
                        }
                    });
                });
            });

        // ===================== LEFT SERVER RAIL =====================
        let mut rail_entries = st.guild_folders.clone();
        rail::normalize(
            &mut rail_entries,
            &st.guilds.iter().map(|g| g.id.clone()).collect::<Vec<_>>(),
        );
        let mut rail_drop: Option<rail::DropTarget> = None;
        let mut folder_edit: Option<(String, FolderEdit)> = None;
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
                                let dm_mentions: u32 = st.dms.iter().map(|d| d.mention_count).sum();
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
                                icons::paint_icon(
                                    ui.painter(),
                                    rect.center(),
                                    icons::ph::DISCORD_LOGO,
                                    28.0,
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
                                let dragging: Option<rail::RailDrag> =
                                    egui::DragAndDrop::payload::<rail::RailDrag>(ctx)
                                        .map(|p| (*p).clone());

                                for folder in &rail_entries {
                                    let folder_guilds: Vec<&model::Guild> = folder
                                        .guild_ids
                                        .iter()
                                        .filter_map(|gid| st.guilds.iter().find(|g| &g.id == gid))
                                        .collect();
                                    if folder_guilds.is_empty() {
                                        continue;
                                    }
                                    if !rail::is_real_folder(folder) {
                                        let g = folder_guilds[0];
                                        let resp = draw_guild_rail_icon(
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
                                        rail_dnd(
                                            ui,
                                            &resp,
                                            rail::RailDrag::Guild(g.id.clone()),
                                            &g.id,
                                            false,
                                            dragging.as_ref(),
                                            &mut rail_drop,
                                        );
                                        continue;
                                    }

                                    let first_gid = folder_guilds[0].id.clone();
                                    let f_key = folder
                                        .id
                                        .clone()
                                        .unwrap_or_else(|| format!("folder_{first_gid}"));
                                    let collapsed = st.settings.collapsed_folders.contains(&f_key);
                                    let base = folder
                                        .color
                                        .filter(|&c| c != 0)
                                        .map(|c| {
                                            egui::Color32::from_rgb(
                                                ((c >> 16) & 0xff) as u8,
                                                ((c >> 8) & 0xff) as u8,
                                                (c & 0xff) as u8,
                                            )
                                        })
                                        .unwrap_or(theme::BLURPLE);
                                    let tint = base.gamma_multiply(0.35);
                                    let folder_mentions: u32 =
                                        folder_guilds.iter().map(|g| g.mention_count).sum();
                                    let folder_unread = folder_guilds.iter().any(|g| g.unread);
                                    let folder_voice = folder_guilds
                                        .iter()
                                        .any(|g| voice_guild == Some(g.id.as_str()));
                                    let has_active = folder_guilds
                                        .iter()
                                        .any(|g| active_guild == Some(g.id.as_str()));
                                    let folder_tip = folder
                                        .name
                                        .as_deref()
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| {
                                            folder_guilds
                                                .iter()
                                                .map(|g| g.name.as_str())
                                                .take(3)
                                                .collect::<Vec<_>>()
                                                .join(", ")
                                        });

                                    let folder_menu =
                                        |ui: &mut egui::Ui,
                                         edit: &mut Option<(String, FolderEdit)>,
                                         buf: &mut String| {
                                            ui.label(
                                                egui::RichText::new("Folder Name").small().strong(),
                                            );
                                            let r = ui.text_edit_singleline(buf);
                                            if ui.button("Save Name").clicked()
                                                || (r.lost_focus()
                                                    && ui
                                                        .input(|i| i.key_pressed(egui::Key::Enter)))
                                            {
                                                *edit = Some((
                                                    first_gid.clone(),
                                                    FolderEdit::Rename(buf.clone()),
                                                ));
                                                ui.close();
                                            }
                                            ui.label(
                                                egui::RichText::new("Folder Color")
                                                    .small()
                                                    .strong(),
                                            );
                                            ui.horizontal(|ui| {
                                                for c in [
                                                    0x5865F2u32,
                                                    0x3BA55C,
                                                    0xFAA61A,
                                                    0xED4245,
                                                    0xEB459E,
                                                    0x9B59B6,
                                                    0x1ABC9C,
                                                    0x99AAB5,
                                                ] {
                                                    let col = egui::Color32::from_rgb(
                                                        (c >> 16) as u8,
                                                        (c >> 8) as u8,
                                                        c as u8,
                                                    );
                                                    let (r, resp) = ui.allocate_exact_size(
                                                        egui::vec2(18.0, 18.0),
                                                        egui::Sense::click(),
                                                    );
                                                    ui.painter().circle_filled(
                                                        r.center(),
                                                        8.0,
                                                        col,
                                                    );
                                                    if resp.clicked() {
                                                        *edit = Some((
                                                            first_gid.clone(),
                                                            FolderEdit::Color(c),
                                                        ));
                                                        ui.close();
                                                    }
                                                }
                                            });
                                            ui.separator();
                                            if ui.button("Remove Folder (keep servers)").clicked() {
                                                *edit =
                                                    Some((first_gid.clone(), FolderEdit::Ungroup));
                                                ui.close();
                                            }
                                        };
                                    let name_buf = self
                                        .folder_name_buf
                                        .entry(f_key.clone())
                                        .or_insert_with(|| folder.name.clone().unwrap_or_default());

                                    if collapsed {
                                        let (rect, resp) = ui.allocate_exact_size(
                                            egui::vec2(44.0, 44.0),
                                            egui::Sense::click(),
                                        );
                                        ui.painter().rect_filled(
                                            rect,
                                            if resp.hovered() { 14.0 } else { 16.0 },
                                            tint,
                                        );
                                        // 2x2 preview of the first four servers, as Discord draws it.
                                        for (k, g) in folder_guilds.iter().take(4).enumerate() {
                                            let cell = egui::Rect::from_min_size(
                                                rect.min
                                                    + egui::vec2(
                                                        5.0 + (k % 2) as f32 * 18.0,
                                                        5.0 + (k / 2) as f32 * 18.0,
                                                    ),
                                                egui::vec2(16.0, 16.0),
                                            );
                                            let tex = g.icon.as_deref().and_then(|u| {
                                                self.tex.get_or_request_pinned(
                                                    ctx, u, &st.images, &self.cmds, true,
                                                )
                                            });
                                            match tex {
                                                Some(t) => {
                                                    egui::Image::new((t, cell.size()))
                                                        .corner_radius(8.0)
                                                        .paint_at(ui, cell);
                                                }
                                                None => {
                                                    ui.painter().circle_filled(
                                                        cell.center(),
                                                        8.0,
                                                        theme::BG_SIDEBAR,
                                                    );
                                                    ui.painter().text(
                                                        cell.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        truncate_chars(&g.initials(), 2),
                                                        egui::FontId::proportional(7.0),
                                                        theme::TEXT_PRIMARY,
                                                    );
                                                }
                                            }
                                        }
                                        if has_active {
                                            paint_rail_pill(ui.painter(), rect, 32.0);
                                        } else if folder_unread {
                                            paint_rail_pill(ui.painter(), rect, 8.0);
                                        }
                                        if folder_mentions > 0 {
                                            paint_corner_badge(ui.painter(), rect, folder_mentions);
                                        }
                                        if folder_voice {
                                            paint_voice_corner_badge(ui.painter(), rect);
                                        }
                                        let resp = resp.on_hover_text(&folder_tip);
                                        if resp.clicked() {
                                            toggle_folder_key = Some(f_key.clone());
                                        }
                                        resp.context_menu(|ui| {
                                            folder_menu(ui, &mut folder_edit, name_buf)
                                        });
                                        rail_dnd(
                                            ui,
                                            &resp,
                                            rail::RailDrag::Folder(first_gid.clone()),
                                            &first_gid,
                                            true,
                                            dragging.as_ref(),
                                            &mut rail_drop,
                                        );
                                    } else {
                                        egui::Frame::new()
                                            .fill(tint.gamma_multiply(0.6))
                                            .corner_radius(16.0)
                                            .inner_margin(egui::Margin::symmetric(0, 4))
                                            .show(ui, |ui| {
                                                ui.vertical_centered(|ui| {
                                                    ui.spacing_mut().item_spacing.y = 8.0;
                                                    let (frect, fresp) = ui.allocate_exact_size(
                                                        egui::vec2(44.0, 36.0),
                                                        egui::Sense::click(),
                                                    );
                                                    icons::paint_icon(
                                                        ui.painter(),
                                                        frect.center(),
                                                        icons::ph::FOLDER_SIMPLE,
                                                        24.0,
                                                        base,
                                                    );
                                                    let fresp = fresp.on_hover_text(&folder_tip);
                                                    if fresp.clicked() {
                                                        toggle_folder_key = Some(f_key.clone());
                                                    }
                                                    fresp.context_menu(|ui| {
                                                        folder_menu(ui, &mut folder_edit, name_buf)
                                                    });
                                                    rail_dnd(
                                                        ui,
                                                        &fresp,
                                                        rail::RailDrag::Folder(first_gid.clone()),
                                                        &first_gid,
                                                        true,
                                                        dragging.as_ref(),
                                                        &mut rail_drop,
                                                    );
                                                    for g in &folder_guilds {
                                                        let resp = draw_guild_rail_icon(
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
                                                        rail_dnd(
                                                            ui,
                                                            &resp,
                                                            rail::RailDrag::Guild(g.id.clone()),
                                                            &g.id,
                                                            false,
                                                            dragging.as_ref(),
                                                            &mut rail_drop,
                                                        );
                                                    }
                                                });
                                            });
                                    }
                                }

                                // Ghost of the dragged server/folder under the cursor.
                                if let (Some(drag), Some(pos)) =
                                    (&dragging, ctx.pointer_hover_pos())
                                {
                                    let gid = match drag {
                                        rail::RailDrag::Guild(g) | rail::RailDrag::Folder(g) => g,
                                    };
                                    if let Some(g) = st.guilds.iter().find(|g| &g.id == gid) {
                                        egui::Area::new(egui::Id::new("rail_drag_ghost"))
                                            .fixed_pos(pos - egui::vec2(22.0, 22.0))
                                            .order(egui::Order::Tooltip)
                                            .interactable(false)
                                            .show(ctx, |ui| {
                                                ui.set_opacity(0.75);
                                                media::draw_server_icon(
                                                    ui,
                                                    ctx,
                                                    &mut self.tex,
                                                    &st.images,
                                                    &self.cmds,
                                                    g.icon.as_deref(),
                                                    &g.initials(),
                                                    44.0,
                                                );
                                            });
                                    }
                                }
                            });
                        });
                });
        }

        // Apply a rail drop (reorder / make folder) or folder edit, then sync to the account.
        let mut rail_changed = false;
        if let Some(target) = rail_drop {
            if ctx.input(|i| i.pointer.any_released()) {
                if let Some(drag) = egui::DragAndDrop::take_payload::<rail::RailDrag>(ctx) {
                    rail_changed =
                        rail::apply(&mut rail_entries, &drag, &target, rail::random_folder_id);
                }
            }
        }
        if let Some((gid, edit)) = folder_edit {
            match edit {
                FolderEdit::Ungroup => rail::ungroup(&mut rail_entries, &gid),
                FolderEdit::Rename(name) => {
                    if let Some(f) = rail_entries.iter_mut().find(|f| f.guild_ids.contains(&gid)) {
                        f.name = Some(name).filter(|n| !n.trim().is_empty());
                        f.id.get_or_insert_with(rail::random_folder_id);
                    }
                }
                FolderEdit::Color(c) => {
                    if let Some(f) = rail_entries.iter_mut().find(|f| f.guild_ids.contains(&gid)) {
                        f.color = Some(c);
                        f.id.get_or_insert_with(rail::random_folder_id);
                    }
                }
            }
            rail_changed = true;
        }
        if rail_changed {
            let order: Vec<String> = rail_entries
                .iter()
                .flat_map(|f| f.guild_ids.clone())
                .collect();
            st.guilds.sort_by_key(|g| {
                order
                    .iter()
                    .position(|id| *id == g.id)
                    .unwrap_or(usize::MAX)
            });
            st.guild_folders = rail_entries.clone();
            self.folder_name_buf.clear();
            let _ = self.cmds.send(Cmd::SaveGuildFolders(rail_entries));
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
                                            PresenceStatus::Online => "Online",
                                            PresenceStatus::Idle => "Idle",
                                            PresenceStatus::Dnd => "Do Not Disturb",
                                            PresenceStatus::Offline => "Invisible",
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
                                        use icons::{icon_button, ph, Tone};
                                        if icon_button(ui, ph::GEAR_SIX, Tone::Normal, "User Settings")
                                            .clicked()
                                        {
                                            self.modals.settings = !self.modals.settings;
                                        }
                                        if icon_button(
                                            ui,
                                            ph::HEADPHONES,
                                            if st.voice.self_deaf { Tone::Slashed } else { Tone::Normal },
                                            if st.voice.self_deaf { "Undeafen" } else { "Deafen" },
                                        )
                                        .clicked()
                                        {
                                            do_toggle_deaf = true;
                                        }
                                        if icon_button(
                                            ui,
                                            ph::MICROPHONE,
                                            if st.voice.self_mute || st.voice.self_deaf {
                                                Tone::Slashed
                                            } else {
                                                Tone::Normal
                                            },
                                            if st.voice.self_mute { "Unmute" } else { "Mute" },
                                        )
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
                                            egui::RichText::new(icons::ph::LOCK_SIMPLE)
                                                .size(13.0)
                                                .color(theme::ONLINE),
                                        )
                                        .on_hover_text(tip);
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if icons::icon_button(
                                                ui,
                                                icons::ph::PHONE_DISCONNECT,
                                                icons::Tone::Normal,
                                                "Disconnect",
                                            )
                                            .clicked()
                                            {
                                                do_disconnect_voice = true;
                                            }
                                            let is_streaming = !matches!(
                                                st.screenshare.status,
                                                ScreenShareStatus::Idle
                                            );
                                            if icons::icon_button(
                                                ui,
                                                icons::ph::MONITOR_PLAY,
                                                if is_streaming {
                                                    icons::Tone::Active
                                                } else {
                                                    icons::Tone::Normal
                                                },
                                                if is_streaming {
                                                    "Stream Settings / Change Quality"
                                                } else {
                                                    "Share Your Screen"
                                                },
                                            )
                                            .clicked()
                                            {
                                                open_screen_picker = true;
                                            }
                                        },
                                    );
                                });
                                // Active Go Live / Screen Share status strip inside voice panel.
                                if !matches!(st.screenshare.status, ScreenShareStatus::Idle) {
                                    ui.add_space(2.0);
                                    egui::Frame::new()
                                        .fill(theme::BG_SIDEBAR)
                                        .corner_radius(4.0)
                                        .inner_margin(egui::Margin::symmetric(6, 4))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                let (badge_txt, badge_col) =
                                                    match &st.screenshare.status {
                                                        ScreenShareStatus::Live => {
                                                            ("LIVE", theme::SNIPE_RED)
                                                        }
                                                        ScreenShareStatus::Paused => {
                                                            ("PAUSED", theme::IDLE)
                                                        }
                                                        ScreenShareStatus::Signaling
                                                        | ScreenShareStatus::Connecting => {
                                                            ("STARTING…", theme::IDLE)
                                                        }
                                                        ScreenShareStatus::Error(_) => {
                                                            ("ERR", theme::SNIPE_RED)
                                                        }
                                                        ScreenShareStatus::Idle => {
                                                            ("", theme::TEXT_MUTED)
                                                        }
                                                    };
                                                egui::Frame::new()
                                                    .fill(badge_col)
                                                    .corner_radius(3.0)
                                                    .inner_margin(egui::Margin::symmetric(4, 1))
                                                    .show(ui, |ui| {
                                                        ui.label(
                                                            egui::RichText::new(badge_txt)
                                                                .size(9.5)
                                                                .strong()
                                                                .color(egui::Color32::WHITE),
                                                        );
                                                    });
                                                let stats = &st.screenshare.stats;
                                                if stats.height > 0 {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{}p {:.0}fps",
                                                            stats.height,
                                                            if stats.actual_fps > 0.5 {
                                                                stats.actual_fps
                                                            } else {
                                                                stats.target_fps as f32
                                                            }
                                                        ))
                                                        .small()
                                                        .color(theme::TEXT_NORMAL),
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if icons::icon_button_sized(
                                                            ui,
                                                            icons::ph::STOP_CIRCLE,
                                                            icons::Tone::Slashed,
                                                            "Stop Streaming",
                                                            22.0,
                                                            14.0,
                                                        )
                                                        .clicked()
                                                        {
                                                            do_stop_screenshare = true;
                                                        }
                                                        if icons::icon_button_sized(
                                                            ui,
                                                            if st.screenshare.paused {
                                                                icons::ph::PLAY
                                                            } else {
                                                                icons::ph::PAUSE
                                                            },
                                                            icons::Tone::Normal,
                                                            if st.screenshare.paused {
                                                                "Resume Stream"
                                                            } else {
                                                                "Pause Stream"
                                                            },
                                                            22.0,
                                                            14.0,
                                                        )
                                                        .clicked()
                                                        {
                                                            do_toggle_screen_pause = true;
                                                        }
                                                    },
                                                );
                                            });
                                            let stats = &st.screenshare.stats;
                                            if !stats.encoder_name.is_empty() {
                                                let viewers = st.screenshare.viewer_ids.len();
                                                let mbps = (stats.bitrate_kbps as f32) / 1000.0;
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "{} · {:.1} Mbps · {} viewer{}",
                                                        stats.encoder_name,
                                                        mbps,
                                                        viewers,
                                                        if viewers == 1 { "" } else { "s" }
                                                    ))
                                                    .size(10.0)
                                                    .color(theme::TEXT_MUTED),
                                                );
                                            }
                                        });
                                }
                                if let Some(ch_id) = st.voice.connected_channel_id.clone() {
                                    let ch_name = st
                                        .voice
                                        .connected_channel_name
                                        .clone()
                                        .unwrap_or_else(|| ch_id.clone());
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(format!("{}  {ch_name}", icons::ph::SPEAKER_HIGH))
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
                                                let (row_resp, row_clicked) = draw_dm_row(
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
                                                if row_clicked {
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
                                                        .filter(|c| !c.archived)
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
                                                                icons::ph::CARET_RIGHT
                                                            } else {
                                                                icons::ph::CARET_DOWN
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
                                                                && c.kind.is_voice())
                                                        {
                                                            join_voice = Some((
                                                                gid.clone(),
                                                                c.id.clone(),
                                                                c.name.clone(),
                                                            ));
                                                        } else if resp.clicked() {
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
                                                        if c.kind.is_voice() {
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
                                                                                if vm.self_stream {
                                                                                    if ui
                                                                                        .add(
                                                                                            egui::Button::new(
                                                                                                egui::RichText::new("LIVE")
                                                                                                    .size(9.0)
                                                                                                    .strong()
                                                                                                    .color(egui::Color32::WHITE),
                                                                                            )
                                                                                            .fill(theme::SNIPE_RED)
                                                                                            .corner_radius(3.0),
                                                                                        )
                                                                                        .on_hover_text("Click to watch stream")
                                                                                        .clicked()
                                                                                    {
                                                                                        watch_stream_req = Some((
                                                                                            vm.guild_id.clone(),
                                                                                            c.id.clone(),
                                                                                            vm.user_id.clone(),
                                                                                        ));
                                                                                    }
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
                                    if !g.member_list.is_empty() {
                                        for item in &g.member_list {
                                            match item {
                                                model::ListItem::Group { id, count } => {
                                                    ui.add_space(14.0);
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{} — {count}",
                                                            g.group_name(id).to_uppercase()
                                                        ))
                                                        .color(theme::TEXT_MUTED)
                                                        .size(11.5)
                                                        .strong(),
                                                    );
                                                    ui.add_space(2.0);
                                                }
                                                model::ListItem::Member(uid) => {
                                                    let m = g.members.get(uid);
                                                    let u = st.users.get(uid);
                                                    let name = m
                                                        .and_then(|m| m.nick.as_deref())
                                                        .filter(|s| !s.is_empty())
                                                        .or_else(|| u.map(|u| u.display_name()))
                                                        .unwrap_or(uid);
                                                    let status = st
                                                        .presences
                                                        .get(uid)
                                                        .copied()
                                                        .unwrap_or(PresenceStatus::Offline);
                                                    let avatar = m
                                                        .and_then(|m| {
                                                            model::server_avatar_url_sized(
                                                                gid,
                                                                uid,
                                                                m.guild_avatar_hash.as_deref(),
                                                                64,
                                                            )
                                                        })
                                                        .or_else(|| {
                                                            u.and_then(|u| u.avatar_url(64))
                                                        });
                                                    let color = m
                                                        .and_then(|m| g.role_color_for(&m.role_ids))
                                                        .map(|[r, gr, b]| {
                                                            egui::Color32::from_rgb(r, gr, b)
                                                        })
                                                        .unwrap_or(theme::TEXT_NORMAL);
                                                    let resp = draw_member_row(
                                                        ui,
                                                        ctx,
                                                        &mut self.tex,
                                                        &st.images,
                                                        &self.cmds,
                                                        avatar.as_deref(),
                                                        name,
                                                        color,
                                                        status,
                                                        st.activities.get(uid).map(String::as_str),
                                                        u.is_some_and(|u| u.bot),
                                                        g.owner_id.as_deref() == Some(uid.as_str()),
                                                        m.is_some_and(|m| {
                                                            m.premium_since.is_some()
                                                        }),
                                                        u.and_then(|u| u.decoration.as_deref()),
                                                    );
                                                    if resp.clicked() {
                                                        open_profile = Some((
                                                            Some(gid.clone()),
                                                            uid.clone(),
                                                            resp.rect.left_top(),
                                                        ));
                                                    }
                                                    let is_self =
                                                        st.me.as_ref().map(|u| u.id.as_str())
                                                            == Some(uid.as_str());
                                                    let cur_vol = st
                                                        .settings
                                                        .voice_user_volumes
                                                        .get(uid)
                                                        .copied()
                                                        .unwrap_or(1.0);
                                                    let cur_local_mute =
                                                        st.settings.voice_user_muted.contains(uid);
                                                    let global_hires =
                                                        u.and_then(|u| u.avatar_url(1024));
                                                    let srv_hires = m.and_then(|m| {
                                                        model::server_avatar_url_sized(
                                                            gid,
                                                            uid,
                                                            m.guild_avatar_hash.as_deref(),
                                                            1024,
                                                        )
                                                    });
                                                    resp.context_menu(|ui| {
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
                                            }
                                        }
                                    } else {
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
                                             items: Vec<(
                                                &String,
                                                &model::MemberInfo,
                                                PresenceStatus,
                                            )>| {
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
                                                    let global_av =
                                                        u.and_then(|u| u.avatar_url(64));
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
                                                    let shown_av =
                                                        srv_av.as_deref().or(global_av.as_deref());
                                                    let color = g
                                                        .role_color_for(&m.role_ids)
                                                        .map(|[r, gr, b]| {
                                                            egui::Color32::from_rgb(r, gr, b)
                                                        })
                                                        .unwrap_or(theme::TEXT_NORMAL);
                                                    let is_self =
                                                        st.me.as_ref().map(|u| u.id.as_str())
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
                                                        ui.label(
                                                            egui::RichText::new(name).color(color),
                                                        )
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
        let mut forum_open_post: Option<String> = None;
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
                                    "Pick a channel or press Ctrl+R to jump anywhere.",
                                )
                                .color(theme::TEXT_MUTED),
                            );
                        });
                    });
                    return;
                };

                if find_channel_header(st, &ch_id).2.is_forum() {
                    if let Some(post) = draw_forum_view(ui, st, &ch_id, &mut self.cmds) {
                        forum_open_post = Some(post);
                    }
                    return;
                }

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
                                    if icons::icon_button(
                                        ui,
                                        icons::ph::PLUS_CIRCLE,
                                        icons::Tone::Normal,
                                        "Upload a File",
                                    )
                                    .clicked()
                                    {
                                        self.pick_upload_files();
                                        // Enter sends right after attaching, like Discord.
                                        self.focus_input = true;
                                    }

                                    // @mention autocomplete for the token at the end of the input.
                                    // Tab/Enter completion: @members, :emoji:, #channels.
                                    let mention_matches = completions(
                                        st,
                                        self.guild.as_deref(),
                                        &ch_id,
                                        &self.input,
                                    );
                                    // Ask the gateway for members we have not seen yet (once per query).
                                    if let (Some(gid), Some(at)) =
                                        (self.guild.clone(), self.input.rfind('@'))
                                    {
                                        let q = self.input[at + 1..].to_lowercase();
                                        if !q.is_empty()
                                            && q.len() <= 32
                                            && !q.contains(char::is_whitespace)
                                            && self.last_member_query.as_deref() != Some(q.as_str())
                                        {
                                            self.last_member_query = Some(q.clone());
                                            let _ = self.gw_cmds.send(GwCmd::SearchMembers {
                                                guild_id: gid,
                                                query: q,
                                            });
                                        }
                                    }
                                    if mention_matches.is_empty() {
                                        self.mention_sel = 0;
                                        // No completion: Tab does nothing (as in Discord) instead of typing a tab.
                                        ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab));
                                    } else {
                                        self.mention_sel =
                                            self.mention_sel.min(mention_matches.len() - 1);
                                        let (accept, up, down) = ui.input_mut(|i| {
                                            let none = egui::Modifiers::NONE;
                                            (
                                                i.consume_key(none, egui::Key::Tab)
                                                    || i.consume_key(none, egui::Key::Enter),
                                                i.consume_key(none, egui::Key::ArrowUp),
                                                i.consume_key(none, egui::Key::ArrowDown),
                                            )
                                        });
                                        let n = mention_matches.len();
                                        if up {
                                            self.mention_sel = (self.mention_sel + n - 1) % n;
                                        }
                                        if down {
                                            self.mention_sel = (self.mention_sel + 1) % n;
                                        }
                                        if accept {
                                            let c = mention_matches[self.mention_sel].clone();
                                            self.accept_completion(&c);
                                        }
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
                                    let tags: Vec<String> = self.picked_mentions.iter().map(|(t, _)| t.clone()).collect();
                                    let mut layouter = |ui: &egui::Ui, text: &dyn egui::TextBuffer, wrap: f32| {
                                        let mut job = composer_job(text.as_str(), &tags);
                                        job.wrap.max_width = wrap;
                                        ui.fonts(|f| f.layout_job(job))
                                    };
                                    theme::text_selection_visuals(ui);
                                    let edit_resp = ui.add(
                                        egui::TextEdit::multiline(&mut self.input)
                                            // Fixed id: the upload strip / reply banner above shift
                                            // auto ids, which dropped focus after pasting an image.
                                            .id(egui::Id::new("composer_input"))
                                            .desired_rows(1)
                                            .desired_width(desired_w)
                                            .frame(false)
                                            .hint_text(hint)
                                            // Keep Tab for completion instead of moving focus away.
                                            .lock_focus(true)
                                            .layouter(&mut layouter),
                                    );
                                    if !mention_matches.is_empty() && edit_resp.has_focus() {
                                        let row_h = 36.0;
                                        let h = row_h * mention_matches.len() as f32 + 40.0;
                                        let pos = egui::pos2(
                                            edit_resp.rect.left() - 8.0,
                                            edit_resp.rect.top() - h - 12.0,
                                        );
                                        let mut clicked_mention = None;
                                        egui::Area::new(egui::Id::new("mention_popup"))
                                            .fixed_pos(pos)
                                            .order(egui::Order::Foreground)
                                            .show(ctx, |ui| {
                                                egui::Frame::new()
                                                    .fill(theme::BG_RAIL)
                                                    .stroke(egui::Stroke::new(1.0, theme::BG_INPUT))
                                                    .corner_radius(8.0)
                                                    .inner_margin(egui::Margin::same(8))
                                                    .show(ui, |ui| {
                                                        ui.set_width(edit_resp.rect.width().max(260.0));
                                                        ui.horizontal(|ui| {
                                                            ui.label(
                                                                egui::RichText::new(mention_matches[0].section)
                                                                    .size(11.5)
                                                                    .strong()
                                                                    .color(theme::TEXT_MUTED),
                                                            );
                                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                                ui.label(
                                                                    egui::RichText::new("TAB or ENTER to select  ·  ↑↓ to move")
                                                                        .size(10.5)
                                                                        .color(theme::TEXT_FAINT),
                                                                );
                                                            });
                                                        });
                                                        ui.add_space(4.0);
                                                        for (i, c) in mention_matches.iter().enumerate() {
                                                            let sel = i == self.mention_sel;
                                                            let (rect, resp) = ui.allocate_exact_size(
                                                                egui::vec2(ui.available_width(), row_h),
                                                                egui::Sense::click(),
                                                            );
                                                            if sel {
                                                                ui.painter().rect_filled(rect, 4.0, theme::BG_SELECTED);
                                                            }
                                                            let icon_rect = egui::Rect::from_center_size(
                                                                rect.left_center() + egui::vec2(18.0, 0.0),
                                                                egui::vec2(22.0, 22.0),
                                                            );
                                                            let is_member = c.section == "MEMBERS";
                                                            match c.image.as_deref().and_then(|u| {
                                                                self.tex.get_or_request(ctx, u, &st.images, &self.cmds)
                                                            }) {
                                                                Some(t) => {
                                                                    let mut img = egui::Image::new((t, icon_rect.size()));
                                                                    if is_member {
                                                                        img = img.corner_radius(11.0);
                                                                    }
                                                                    img.paint_at(ui, icon_rect);
                                                                }
                                                                None => {
                                                                    icons::paint_icon(
                                                                        ui.painter(),
                                                                        icon_rect.center(),
                                                                        c.icon.unwrap_or(icons::ph::AT),
                                                                        18.0,
                                                                        theme::TEXT_MUTED,
                                                                    );
                                                                }
                                                            }
                                                            ui.painter().text(
                                                                rect.left_center() + egui::vec2(38.0, 0.0),
                                                                egui::Align2::LEFT_CENTER,
                                                                &c.label,
                                                                egui::FontId::proportional(15.0),
                                                                if sel { theme::TEXT_PRIMARY } else { theme::TEXT_NORMAL },
                                                            );
                                                            if !c.detail.is_empty() {
                                                                ui.painter().text(
                                                                    rect.right_center() - egui::vec2(10.0, 0.0),
                                                                    egui::Align2::RIGHT_CENTER,
                                                                    &c.detail,
                                                                    egui::FontId::proportional(12.5),
                                                                    theme::TEXT_MUTED,
                                                                );
                                                            }
                                                            if resp.hovered() {
                                                                self.mention_sel = i;
                                                            }
                                                            if resp.clicked() {
                                                                clicked_mention = Some(c.clone());
                                                            }
                                                        }
                                                    });
                                            });
                                        if let Some(c) = clicked_mention {
                                            self.accept_completion(&c);
                                            edit_resp.request_focus();
                                        }
                                    }
                                    if self.focus_input {
                                        edit_resp.request_focus();
                                        if let Some(mut state) =
                                            egui::TextEdit::load_state(ctx, edit_resp.id)
                                        {
                                            let end = egui::text::CCursor::new(
                                                self.input.chars().count(),
                                            );
                                            state.cursor.set_char_range(Some(
                                                egui::text::CCursorRange::one(end),
                                            ));
                                            state.store(ctx, edit_resp.id);
                                        }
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
                                        self.focus_input = true;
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

                                    let gif_btn = icons::icon_button(
                                        ui,
                                        icons::ph::GIF,
                                        if self.modals.gif_picker {
                                            icons::Tone::Active
                                        } else {
                                            icons::Tone::Normal
                                        },
                                        "Open GIF picker",
                                    );
                                    self.gif_btn_rect = Some(gif_btn.rect);
                                    if gif_btn.clicked() {
                                        self.modals.gif_picker = !self.modals.gif_picker;
                                        if self.modals.gif_picker {
                                            self.modals.gif_focus = true;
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

                                    if icons::icon_button(
                                        ui,
                                        icons::ph::SMILEY,
                                        if self.modals.emoji_picker {
                                            icons::Tone::Active
                                        } else {
                                            icons::Tone::Normal
                                        },
                                        "Select emoji",
                                    )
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
                                                    content: emoji::expand_shortcodes(&resolve_mentions(
                                                        cleaned.clone(),
                                                        &std::mem::take(&mut self.picked_mentions),
                                                    )),
                                                });
                                            }
                                            self.input.clear();
                                            edit_resp.request_focus();
                                            self.focus_input = true;
                                        } else if !cleaned.is_empty() || !self.uploads.is_empty() {
                                            // Picked tags first, so a custom :name: is not taken by a standard emoji.
                                            let cleaned = emoji::expand_shortcodes(&resolve_mentions(
                                                cleaned,
                                                &std::mem::take(&mut self.picked_mentions),
                                            ));
                                            let uploads = std::mem::take(&mut self.uploads);
                                            let reply = self
                                                .reply_to
                                                .take()
                                                .map(|r| r.message_id);
                                            let delay = st.slowmode(&ch_id);
                                            if delay > 0 {
                                                self.slowmode_until.insert(
                                                    ch_id.clone(),
                                                    Instant::now() + Duration::from_secs(delay as u64),
                                                );
                                            }
                                            send_cmd = Some(Cmd::Send {
                                                channel_id: ch_id.clone(),
                                                content: cleaned,
                                                reply_to: reply,
                                                uploads,
                                            });
                                            self.input.clear();
                                            self.scroll_to_bottom = true;
                                            edit_resp.request_focus();
                                            // Re-focus next frame too: the composer relayout after send dropped focus.
                                            self.focus_input = true;
                                        }
                                    }
                                });
                            });

                        // Slowmode indicator under the composer, right-aligned like Discord.
                        let delay = st.slowmode(&ch_id);
                        if delay > 0 {
                            let left = self
                                .slowmode_until
                                .get(&ch_id)
                                .map(|t| t.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u64)
                                .unwrap_or(0);
                            ui.add_space(2.0);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let tip = format!(
                                    "Slowmode is enabled. Members can send one message every {}.",
                                    slowmode_label(delay)
                                );
                                let color = if left > 0 { theme::TEXT_NORMAL } else { theme::TEXT_MUTED };
                                if left > 0 {
                                    ui.label(
                                        egui::RichText::new(format!("{:02}:{:02}", left / 60, left % 60))
                                            .size(12.0)
                                            .strong()
                                            .color(color),
                                    )
                                    .on_hover_text(&tip);
                                    ctx.request_repaint_after(Duration::from_millis(250));
                                } else {
                                    ui.label(
                                        egui::RichText::new("Slowmode is enabled")
                                            .size(12.0)
                                            .color(color),
                                    )
                                    .on_hover_text(&tip);
                                }
                                ui.label(
                                    egui::RichText::new(icons::ph::TIMER).size(14.0).color(color),
                                )
                                .on_hover_text(&tip);
                            });
                        }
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
                    // Wheel and scrollbar only: a drag that starts a few pixels off the text
                    // must select text, not scroll the chat.
                    .scroll_source(
                        egui::scroll_area::ScrollSource::MOUSE_WHEEL
                            | egui::scroll_area::ScrollSource::SCROLL_BAR,
                    )
                    .stick_to_bottom(true)
                    .auto_shrink(false);
                // Jump to the end by scrolling to the last laid-out row, not via an f32::MAX
                // offset (that reset the view to the top when the input box resized on Enter).
                let jump_to_end = std::mem::take(&mut self.scroll_to_bottom);

                let mut load_older: Option<(String, String)> = None;
                let mut missing_members: Vec<(String, String)> = Vec::new();
                scroll.show(ui, |ui| {
                    theme::text_selection_visuals(ui);
                    // Drag-selecting text past the top/bottom edge scrolls the chat, so long
                    // selections work like in Discord. Speed grows with distance past the edge.
                    let view = ui.clip_rect();
                    let drag = ui.input(|i| {
                        let p = &i.pointer;
                        match (p.primary_down(), p.press_origin(), p.interact_pos()) {
                            (true, Some(o), Some(pos)) if view.contains(o) => Some(pos.y),
                            _ => None,
                        }
                    });
                    if let Some(y) = drag {
                        let margin = 24.0;
                        let dy = if y < view.top() + margin {
                            (view.top() + margin - y).min(200.0)
                        } else if y > view.bottom() - margin {
                            -(y - (view.bottom() - margin)).min(200.0)
                        } else {
                            0.0
                        };
                        if dy != 0.0 {
                            ui.scroll_with_delta(egui::vec2(0.0, dy * 0.25));
                            ctx.request_repaint();
                        }
                    }
                    egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            let msgs = st.messages.get(&ch_id);
                            let is_loading = st.loading_older.contains(&ch_id);
                            let exhausted = st.no_more_history.contains(&ch_id);

                            if let Some(list) = msgs {
                                if let Some(oldest) = list.first() {
                                    // Auto-load history when the top of the list scrolls into view.
                                    let top = ui.allocate_response(
                                        egui::vec2(ui.available_width(), 1.0),
                                        egui::Sense::hover(),
                                    );
                                    if exhausted {
                                        ui.label(
                                            egui::RichText::new("Beginning of channel history")
                                                .color(theme::TEXT_FAINT)
                                                .small(),
                                        );
                                    } else if is_loading {
                                        ui.spinner();
                                    } else if ui.is_rect_visible(top.rect) {
                                        load_older = Some((ch_id.clone(), oldest.id.clone()));
                                    }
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
                                    // Resolve the author against the live member cache so role colors,
                                    // nicknames and server avatars follow member updates.
                                    let live_guild = m
                                        .guild_id
                                        .as_deref()
                                        .or(self.guild.as_deref())
                                        .and_then(|gid| st.guilds.iter().find(|g| g.id == gid));
                                    let live_member =
                                        live_guild.and_then(|g| g.members.get(&m.author_id));
                                    if let (Some(g), None) = (live_guild, live_member) {
                                        if !m.bot
                                            && self
                                                .requested_members
                                                .insert(format!("{}:{}", g.id, m.author_id))
                                        {
                                            missing_members.push((g.id.clone(), m.author_id.clone()));
                                        }
                                    }
                                    let author = AuthorView::new(st, live_guild, live_member, m);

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

                                    let row_bg_slot = ui.painter().add(egui::Shape::Noop);
                                    let gold_bar = m.mentions_me && !m.ghost_ping && !m.deleted;
                                    let row_resp = row_frame.show(ui, |ui| {
                                        #[allow(deprecated)] // UiBuilder::sense needs a Frame rewrite; this registers beneath children.
                                        let row_click = ui.interact_bg(egui::Sense::click());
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
                                                    author.avatar.as_deref(),
                                                    &author.name,
                                                    38.0,
                                                    None,
                                                );
                                                if let Some(deco) = &author.decoration {
                                                    paint_decoration(ui, ctx, &mut self.tex, &st.images, &self.cmds, av_resp.rect, deco);
                                                }
                                                if av_resp.clicked() {
                                                    open_profile = Some((
                                                        m.guild_id.clone().or(self.guild.clone()),
                                                        m.author_id.clone(),
                                                        ctx.pointer_hover_pos().unwrap_or_default(),
                                                    ));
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
                                                if let (false, Some((user, cmd))) = (grouped, &m.interaction) {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{}  {user} used /{cmd}",
                                                            icons::ph::ARROW_BEND_UP_RIGHT
                                                        ))
                                                        .small()
                                                        .color(theme::TEXT_MUTED),
                                                    );
                                                }
                                                if !grouped {
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 6.0;
                                                        let name_color = author
                                                            .color
                                                            .map(|[r, g, b]| {
                                                                egui::Color32::from_rgb(r, g, b)
                                                            })
                                                            .unwrap_or(theme::TEXT_PRIMARY);
                                                        let name_resp = ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(&author.name)
                                                                    .strong()
                                                                    .color(name_color),
                                                            )
                                                            .sense(egui::Sense::click()),
                                                        );
                                                        draw_name_badges(
                                                            ui,
                                                            ctx,
                                                            &mut self.tex,
                                                            &st.images,
                                                            &self.cmds,
                                                            &author,
                                                        );
                                                        if name_resp
                                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                            .clicked()
                                                        {
                                                            open_profile = Some((
                                                                m.guild_id.clone().or(self.guild.clone()),
                                                                m.author_id.clone(),
                                                                ctx.pointer_hover_pos().unwrap_or_default(),
                                                            ));
                                                        }
                                                        if m.bot {
                                                            egui::Frame::new()
                                                                .fill(theme::BLURPLE)
                                                                .corner_radius(3)
                                                                .inner_margin(egui::Margin::symmetric(4, 1))
                                                                .show(ui, |ui| {
                                                                    ui.label(
                                                                        egui::RichText::new("APP")
                                                                            .size(10.0)
                                                                            .strong()
                                                                            .color(theme::TEXT_PRIMARY),
                                                                    );
                                                                });
                                                        }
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
                                                            if ed_resp.clicked() && hist_n > 0
                                                                && !self
                                                                    .expanded_edits
                                                                    .remove(&m.id)
                                                                {
                                                                    self.expanded_edits
                                                                        .insert(m.id.clone());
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

                                                // Markdown message body (system messages use Discord's wording).
                                                if let Some(sys) = m.system_text() {
                                                    let icon = match m.kind {
                                                        7 => icons::ph::ARROW_RIGHT,
                                                        8..=11 => icons::ph::ROCKET,
                                                        6 => icons::ph::PUSH_PIN,
                                                        3 => icons::ph::PHONE,
                                                        18 | 21 => icons::ph::CHAT_TEXT,
                                                        _ => icons::ph::INFO,
                                                    };
                                                    ui.label(
                                                        egui::RichText::new(format!("{icon}  {sys}"))
                                                            .color(theme::TEXT_MUTED),
                                                    );
                                                } else if !m.content.is_empty() {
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
                                                        &mut |url| {
                                                            self.tex.get_or_request(
                                                                ctx,
                                                                url,
                                                                &st.images,
                                                                &self.cmds,
                                                            )
                                                        },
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
                                                        &mut self.revealed_spoilers,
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

                                                // Forwarded message snapshot.
                                                if let Some(fw) = &m.forwarded {
                                                    let resp = egui::Frame::new()
                                                        .inner_margin(egui::Margin { left: 12, right: 0, top: 2, bottom: 2 })
                                                        .show(ui, |ui| {
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "{}  Forwarded",
                                                                    icons::ph::ARROW_BEND_UP_RIGHT
                                                                ))
                                                                .italics()
                                                                .small()
                                                                .color(theme::TEXT_MUTED),
                                                            );
                                                            if !fw.content.is_empty() {
                                                                let blocks = markdown::parse_markdown(&fw.content, &resolve_ctx);
                                                                if let Some(url) = markdown::render_markdown(
                                                                    ui,
                                                                    &blocks,
                                                                    None,
                                                                    &format!("fw{}", m.id),
                                                                    &mut self.revealed_spoilers,
                                                                    &mut |url| self.tex.get_or_request(ctx, url, &st.images, &self.cmds),
                                                                ) {
                                                                    rest::open_url(&url);
                                                                }
                                                            }
                                                            media::draw_attachments(
                                                                ui,
                                                                ctx,
                                                                &mut self.tex,
                                                                &st.images,
                                                                &self.cmds,
                                                                &fw.attachments,
                                                                &mut media_actions,
                                                                &mut self.revealed_spoilers,
                                                            );
                                                            media::draw_embeds(
                                                                ui,
                                                                ctx,
                                                                &mut self.tex,
                                                                &st.images,
                                                                &self.cmds,
                                                                &fw.embeds,
                                                                &resolve_ctx,
                                                                &mut media_actions,
                                                            );
                                                            if !fw.timestamp.is_empty() {
                                                                ui.label(
                                                                    egui::RichText::new(markdown::format_timestamp(&fw.timestamp))
                                                                        .small()
                                                                        .color(theme::TEXT_FAINT),
                                                                );
                                                            }
                                                        })
                                                        .response;
                                                    ui.painter().rect_filled(
                                                        egui::Rect::from_min_max(
                                                            resp.rect.min,
                                                            egui::pos2(resp.rect.left() + 4.0, resp.rect.bottom()),
                                                        ),
                                                        2.0,
                                                        theme::BG_SELECTED,
                                                    );
                                                }

                                                // Stickers, polls and component buttons.
                                                if !m.stickers.is_empty() {
                                                    media::draw_stickers(ui, ctx, &mut self.tex, &st.images, &self.cmds, &m.stickers);
                                                }
                                                if let Some(poll) = &m.poll {
                                                    media::draw_poll(ui, poll);
                                                }
                                                if !m.buttons.is_empty() {
                                                    media::draw_buttons(ui, &m.buttons, &mut media_actions);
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
                                                        &st.reactors,
                                                        &mut media_actions,
                                                    );
                                                }
                                            });
                                        });
                                        row_click
                                    });

                                    // Floating hover quick-action bar (reactions, reply, edit/delete).
                                    let hover_check_rect = row_resp
                                        .response
                                        .rect
                                        .expand2(egui::vec2(0.0, 6.0));
                                    let row_click = row_resp.inner.clone();
                                    let bar_w = if is_own && !m.deleted { 5.0 * 30.0 + 10.0 } else { 3.0 * 30.0 + 6.0 };
                                    let bar_rect = egui::Rect::from_min_size(
                                        egui::pos2(
                                            (row_resp.response.rect.right() - bar_w).max(8.0),
                                            (row_resp.response.rect.top() - 6.0).max(42.0),
                                        ),
                                        egui::vec2(bar_w, 34.0),
                                    );
                                    let on_bar = ctx
                                        .pointer_hover_pos()
                                        .is_some_and(|p| bar_rect.contains(p))
                                        && ui.clip_rect().contains(bar_rect.center());
                                    let row_hovered = ui.rect_contains_pointer(hover_check_rect)
                                        || on_bar
                                        || row_click.context_menu_opened();
                                    if gold_bar {
                                        // Discord marks messages that mention you with a gold left bar.
                                        let r = row_resp.response.rect;
                                        ui.painter().rect_filled(
                                            egui::Rect::from_min_max(r.left_top(), egui::pos2(r.left() + 2.0, r.bottom())),
                                            0.0,
                                            theme::GHOST_ORANGE,
                                        );
                                    }
                                    if row_hovered && row_bg == egui::Color32::TRANSPARENT {
                                        ui.painter().set(
                                            row_bg_slot,
                                            egui::Shape::rect_filled(
                                                row_resp.response.rect,
                                                4.0,
                                                theme::BG_HOVER,
                                            ),
                                        );
                                    }
                                    // No hover bar mid drag-select: its layer cut the selection off.
                                    let selecting = ctx.input(|i| i.pointer.primary_down())
                                        && !on_bar;
                                    if row_hovered && !selecting {
                                        let bar_pos = bar_rect.min;
                                        egui::Area::new(ui.id().with(("msg_hover_bar", &m.id)))
                                            .fixed_pos(bar_pos)
                                            .order(egui::Order::Foreground)
                                            .show(ctx, |ui| {
                                                egui::Frame::new()
                                                    .fill(theme::BG_RAIL)
                                                    .stroke(egui::Stroke::new(1.0, theme::BG_INPUT))
                                                    .corner_radius(6.0)
                                                    .inner_margin(egui::Margin::same(2))
                                                    .show(ui, |ui| {
                                                        ui.horizontal(|ui| {
                                                            ui.spacing_mut().item_spacing.x = 2.0;
                                                            for em in ["👍", "😂"] {
                                                                let url = emoji::twemoji_url(em);
                                                                let button = match self.tex.get_or_request(
                                                                    ctx, &url, &st.images, &self.cmds,
                                                                ) {
                                                                    Some(t) => egui::Button::image(egui::Image::new((
                                                                        t,
                                                                        egui::vec2(18.0, 18.0),
                                                                    )))
                                                                    .frame_when_inactive(false)
                                                                    .corner_radius(4.0)
                                                                    .min_size(egui::vec2(28.0, 26.0)),
                                                                    None => hover_bar_button(em),
                                                                };
                                                                if ui
                                                                    .add(button)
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
                                                                .add(hover_bar_button("↩"))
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
                                                                    .add(hover_bar_button("✏"))
                                                                    .on_hover_text("Edit")
                                                                    .clicked()
                                                                {
                                                                    start_edit = Some((
                                                                        m.id.clone(),
                                                                        m.content.clone(),
                                                                    ));
                                                                }
                                                                if ui
                                                                    .add(hover_bar_button(
                                                                        egui::RichText::new("🗑")
                                                                            .color(theme::SNIPE_RED),
                                                                    ))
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
                                        && row_click.secondary_clicked()
                                    {
                                        remove_local_msg = Some((ch_id.clone(), m.id.clone()));
                                    } else {
                                        row_click.context_menu(|ui| {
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
                                                    let url = emoji::twemoji_url(em);
                                                    let button = match self.tex.get_or_request(
                                                        ctx, &url, &st.images, &self.cmds,
                                                    ) {
                                                        Some(t) => egui::Button::image(egui::Image::new((
                                                            t,
                                                            egui::vec2(20.0, 20.0),
                                                        ))),
                                                        None => egui::Button::new(em),
                                                    };
                                                    if ui.add(button.frame(false)).clicked() {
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
                // Fetch member objects (roles, nick, server avatar) for authors we have not seen.
                let mut by_guild: HashMap<String, Vec<String>> = HashMap::new();
                for (g, u) in missing_members {
                    by_guild.entry(g).or_default().push(u);
                }
                for (guild_id, ids) in by_guild {
                    for chunk in ids.chunks(100) {
                        let _ = self.gw_cmds.send(GwCmd::RequestMembers {
                            guild_id: guild_id.clone(),
                            user_ids: chunk.to_vec(),
                        });
                    }
                }
                if let Some((ch, before)) = load_older {
                    st.loading_older.insert(ch.clone());
                    let _ = self.cmds.send(Cmd::LoadBefore(ch, before));
                }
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
            // Keys are read before the text box so Tab/arrows/Enter never leave it.
            let (tab, up, down, enter) = ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Tab),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                )
            });
            let results = quick_switch_results(st, &self.modals.quick_query);
            if results.is_empty() {
                self.modals.quick_sel = 0;
            } else {
                if down {
                    self.modals.quick_sel = (self.modals.quick_sel + 1) % results.len();
                }
                if up {
                    self.modals.quick_sel =
                        (self.modals.quick_sel + results.len() - 1) % results.len();
                }
                self.modals.quick_sel = self.modals.quick_sel.min(results.len() - 1);
            }
            let mut chosen: Option<usize> = None;
            if enter && !results.is_empty() {
                chosen = Some(self.modals.quick_sel);
            }
            if tab && !results.is_empty() {
                // Autofill the best match's name; cursor jumps to the end.
                self.modals.quick_query = results[self.modals.quick_sel].name.clone();
                self.modals.quick_autofilled = true;
            }
            egui::Window::new("Quick Switcher")
                .open(&mut open)
                .collapsible(false)
                .title_bar(false)
                .fixed_size([520.0, 360.0])
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 90.0))
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new("Search for servers, channels or DMs")
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.add_space(4.0);
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.modals.quick_query)
                            .hint_text("Where would you like to go?")
                            .font(egui::FontId::proportional(18.0))
                            .margin(egui::Margin::symmetric(10, 8))
                            .desired_width(ui.available_width()),
                    );
                    r.request_focus();
                    if std::mem::take(&mut self.modals.quick_autofilled) {
                        if let Some(mut state) = egui::TextEdit::load_state(ctx, r.id) {
                            let end =
                                egui::text::CCursor::new(self.modals.quick_query.chars().count());
                            state
                                .cursor
                                .set_char_range(Some(egui::text::CCursorRange::one(end)));
                            state.store(ctx, r.id);
                        }
                    }
                    if r.changed() {
                        self.modals.quick_sel = 0;
                    }
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .max_height(270.0)
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            for (i, item) in results.iter().enumerate() {
                                let sel = i == self.modals.quick_sel;
                                let text =
                                    egui::RichText::new(format!("{}  {}", item.icon, item.name))
                                        .size(15.0)
                                        .color(if item.unread || sel {
                                            theme::TEXT_PRIMARY
                                        } else {
                                            theme::TEXT_NORMAL
                                        });
                                let resp = ui
                                    .horizontal(|ui| {
                                        let b = ui.add_sized(
                                            [ui.available_width() - 150.0, 30.0],
                                            egui::Button::selectable(sel, text),
                                        );
                                        ui.label(
                                            egui::RichText::new(&item.sub)
                                                .small()
                                                .strong()
                                                .color(theme::TEXT_MUTED),
                                        );
                                        b
                                    })
                                    .inner;
                                if sel && (up || down) {
                                    resp.scroll_to_me(None);
                                }
                                if resp.hovered()
                                    && ui.input(|i| i.pointer.delta() != egui::Vec2::ZERO)
                                {
                                    self.modals.quick_sel = i;
                                }
                                if resp.clicked() {
                                    chosen = Some(i);
                                }
                            }
                        });
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "Tab to autofill · ↑↓ to choose · Enter to go · Esc to close",
                        )
                        .small()
                        .color(theme::TEXT_FAINT),
                    );
                });
            if let Some(i) = chosen {
                let item = &results[i];
                pick_guild = Some(item.guild.clone());
                pick_channel = item.channel.clone();
                close_now = true;
            }
            self.modals.quick_switcher = open && !close_now;
        }

        // ===================== GIF PICKER MODAL (FAVORITES + SEARCH/TRENDING) =====================
        if self.modals.gif_picker {
            let mut open = self.modals.gif_picker;
            let mut close_now = false;
            let win = egui::Window::new("GIF Picker")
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
                            self.modals.gif_focus = true;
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
                            self.modals.gif_focus = true;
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
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut self.modals.gif_fav_filter)
                                .hint_text("Filter favorited GIFs by URL/name…")
                                .desired_width(ui.available_width()),
                        );
                        if std::mem::take(&mut self.modals.gif_focus) {
                            focus_text_end(ctx, &r, self.modals.gif_fav_filter.chars().count());
                        }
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
                                                            let scale = (rect.width()
                                                                / sz.x.max(1.0))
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
                                                                            egui::RichText::new(
                                                                                "★",
                                                                            )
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
                            if std::mem::take(&mut self.modals.gif_focus) {
                                focus_text_end(ctx, &r, self.modals.gif_query.chars().count());
                            }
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
                        // Search as you type, 300 ms after the last keystroke.
                        let q = self.modals.gif_query.trim().to_owned();
                        if q != self.modals.gif_sent_query {
                            match &self.modals.gif_pending {
                                Some((p, at)) if *p == q => {
                                    if at.elapsed() >= Duration::from_millis(300) {
                                        let _ = self.cmds.send(if q.is_empty() {
                                            Cmd::TrendingGifs
                                        } else {
                                            Cmd::SearchGifs(q.clone())
                                        });
                                        self.modals.gif_sent_query = q;
                                        self.modals.gif_pending = None;
                                    } else {
                                        ctx.request_repaint_after(Duration::from_millis(50));
                                    }
                                }
                                _ => {
                                    self.modals.gif_pending = Some((q, Instant::now()));
                                    ctx.request_repaint_after(Duration::from_millis(50));
                                }
                            }
                        }
                        ui.add_space(6.0);
                        if st.gif_loading {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new("Searching GIFs…").color(theme::TEXT_MUTED),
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
                                                    f.url == item.url || f.src == item.preview_url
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
                                                            let scale = (rect.width()
                                                                / sz.x.max(1.0))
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
                                                                            .color(
                                                                                theme::TEXT_MUTED,
                                                                            )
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
                                                                            item.preview_url
                                                                                .clone(),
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
            // Clicking anywhere outside the picker (e.g. back on the chat) closes it, like Discord.
            if let Some(win) = win {
                let outside = ctx.input(|i| {
                    i.pointer.any_pressed()
                        && i.pointer.interact_pos().is_some_and(|p| {
                            !win.response.rect.contains(p)
                                && !self.gif_btn_rect.is_some_and(|b| b.contains(p))
                        })
                });
                if outside {
                    close_now = true;
                }
            }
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
                            // Server custom emojis first (Discord order), standard groups after.
                            let mut std_pick: Option<String> = None;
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
                                        q.is_empty() || e.name.to_ascii_lowercase().contains(&q)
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
                                            ui.painter().rect_filled(rect, 4.0, theme::BG_SELECTED);
                                        }
                                        // Off-screen emoji must not take texture memory.
                                        let tex = if ui.is_rect_visible(rect) {
                                            self.tex.get_or_request(ctx, &url, &st.images, &self.cmds)
                                        } else {
                                            None
                                        };
                                        if let Some(tex_id) = tex {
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
                                        if resp.on_hover_text(format!(":{}:", em.name)).clicked() {
                                            insert_emoji_text = Some(em.markdown_tag());
                                            close_now = true;
                                        }
                                    }
                                });
                                ui.add_space(6.0);
                            }
                            let groups: Vec<(String, Vec<&'static emojis::Emoji>)> = if q.is_empty()
                            {
                                emoji::groups()
                                    .map(|(label, g)| (label.to_string(), g.emojis().collect()))
                                    .collect()
                            } else {
                                vec![("STANDARD".to_string(), emoji::search(&q))]
                            };
                            for (label, list) in groups {
                                if list.is_empty() {
                                    continue;
                                }
                                ui.label(
                                    egui::RichText::new(label)
                                        .small()
                                        .strong()
                                        .color(theme::TEXT_MUTED),
                                );
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                                    for em in list {
                                        let (rect, resp) = ui.allocate_exact_size(
                                            egui::vec2(30.0, 30.0),
                                            egui::Sense::click(),
                                        );
                                        if !ui.is_rect_visible(rect) {
                                            continue;
                                        }
                                        if resp.hovered() {
                                            ui.painter().rect_filled(rect, 4.0, theme::BG_SELECTED);
                                        }
                                        let url = emoji::twemoji_url(em.as_str());
                                        if let Some(tex_id) = self
                                            .tex
                                            .get_or_request(ctx, &url, &st.images, &self.cmds)
                                        {
                                            ui.painter().image(
                                                tex_id,
                                                rect.shrink(3.0),
                                                egui::Rect::from_min_max(
                                                    egui::pos2(0.0, 0.0),
                                                    egui::pos2(1.0, 1.0),
                                                ),
                                                egui::Color32::WHITE,
                                            );
                                        }
                                        if resp
                                            .on_hover_text(format!(
                                                ":{}:",
                                                em.shortcode().unwrap_or(em.name())
                                            ))
                                            .clicked()
                                        {
                                            std_pick = Some(em.as_str().to_string());
                                        }
                                    }
                                });
                                ui.add_space(6.0);
                            }
                            if let Some(e) = std_pick {
                                insert_emoji_text = Some(e);
                                close_now = true;
                            }
                        });
                });
            self.modals.emoji_picker = open && !close_now;
        }

        // ===================== USER PROFILE CARD =====================
        if let Some(p) = open_profile.take() {
            if !st.profiles.contains_key(&p.1) {
                let _ = self.cmds.send(Cmd::FetchProfile {
                    user_id: p.1.clone(),
                    guild_id: p.0.clone(),
                });
            }
            self.profile = Some(p);
        }
        if let Some((gid, uid, anchor)) = self.profile.clone() {
            let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            let mut mention: Option<(String, String)> = None;
            let area = egui::Area::new(egui::Id::new("profile_card"))
                .fixed_pos(anchor + egui::vec2(12.0, 0.0))
                .constrain(true)
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    draw_profile_card(
                        ui,
                        ctx,
                        st,
                        &mut self.tex,
                        &self.cmds,
                        gid.as_deref(),
                        &uid,
                        &mut media_actions,
                        &mut mention,
                        &mut self.lightbox,
                    )
                });
            if ctx.input(|i| i.pointer.any_pressed())
                && ctx
                    .pointer_interact_pos()
                    .is_some_and(|p| !area.response.rect.contains(p))
                && !ctx.is_popup_open()
            {
                close = true;
            }
            if let Some((name, id)) = mention {
                if !self.input.is_empty() && !self.input.ends_with(' ') {
                    self.input.push(' ');
                }
                let tag = format!("@{name}");
                self.input.push_str(&tag);
                self.input.push(' ');
                self.picked_mentions.push((tag, format!("<@{id}>")));
                self.focus_input = true;
                close = true;
            }
            if close {
                self.profile = None;
            }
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

        // Free decoded pixels that now live on the GPU; evicted ones re-load (disk cache) on demand.
        for url in self.tex.uploaded.drain(..) {
            if let Some(img) = st.images.get_mut(&url) {
                if matches!(
                    img,
                    model::ImgState::Ready(_) | model::ImgState::Animated(_)
                ) {
                    *img = model::ImgState::Uploaded;
                }
            }
        }
        for url in self.tex.evicted.drain(..) {
            if matches!(st.images.get(&url), Some(model::ImgState::Uploaded)) {
                st.images.remove(&url);
            }
        }

        // ===================== APPLY DEFERRED MUTATIONS =====================
        if let Some(g) = pick_guild {
            self.guild = g;
            self.channel_filter.clear();
        }
        if let Some(ch) = pick_channel.or(forum_open_post) {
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
        if open_screen_picker {
            self.show_screen_picker = true;
            let _ = self.screen_cmds.send(ScreenShareCmd::RefreshSources);
        }
        if do_stop_screenshare {
            self.stop_screenshare(st);
        }
        if do_toggle_screen_pause {
            self.toggle_screenshare_pause(st);
        }
        if let Some((gid, cid, uid)) = watch_stream_req {
            self.watch_user_stream(st, gid, cid, uid);
        }
        if let Some((gid, cid, cname)) = join_voice {
            self.join_voice_channel(st, gid, cid, cname);
        }

        // Screen Share Picker modal (monitors, windows, 480p/720p/1080p/1440p/Source, 15/30/60 FPS, presets, encoder).
        if self.show_screen_picker {
            let mut open = self.show_screen_picker;
            let mut start_cfg: Option<ScreenShareConfig> = None;
            let mut do_refresh_sources = false;
            egui::Window::new("Share Your Screen")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .min_width(480.0)
                .show(ctx, |ui| {
                    if !st.screenshare.ffmpeg_available {
                        ui.label(
                            egui::RichText::new("FFmpeg was not found in PATH. Install FFmpeg to enable screen sharing.")
                                .color(theme::SNIPE_RED),
                        );
                        return;
                    }

                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Select a Screen or Window")
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Refresh").clicked() {
                                do_refresh_sources = true;
                            }
                        });
                    });
                    ui.add_space(4.0);

                    if self.selected_source_idx >= st.screenshare.available_sources.len() {
                        self.selected_source_idx = 0;
                    }

                    egui::ScrollArea::vertical()
                        .max_height(190.0)
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("SCREENS")
                                    .size(11.0)
                                    .strong()
                                    .color(theme::TEXT_MUTED),
                            );
                            for (idx, src) in st.screenshare.available_sources.iter().enumerate() {
                                if matches!(src, CaptureSource::Monitor { .. }) {
                                    let selected = self.selected_source_idx == idx;
                                    if ui
                                        .selectable_label(selected, src.display_name())
                                        .clicked()
                                    {
                                        self.selected_source_idx = idx;
                                    }
                                }
                            }
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new("APPLICATIONS")
                                    .size(11.0)
                                    .strong()
                                    .color(theme::TEXT_MUTED),
                            );
                            for (idx, src) in st.screenshare.available_sources.iter().enumerate() {
                                if matches!(src, CaptureSource::Window { .. }) {
                                    let selected = self.selected_source_idx == idx;
                                    if ui
                                        .selectable_label(selected, src.display_name())
                                        .clicked()
                                    {
                                        self.selected_source_idx = idx;
                                    }
                                }
                            }
                        });

                    ui.separator();
                    ui.add_space(4.0);

                    // Resolution selector (480p / 720p / 1080p / 1440p / Source)
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Resolution")
                                .strong()
                                .color(theme::TEXT_NORMAL),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            for q in ScreenQuality::ALL.iter().rev() {
                                let sel = st.settings.screen_quality == *q;
                                if ui.selectable_label(sel, q.label()).clicked() {
                                    st.settings.screen_quality = *q;
                                }
                            }
                        });
                    });

                    // Frame Rate selector (15 / 30 / 60 FPS)
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Frame Rate")
                                .strong()
                                .color(theme::TEXT_NORMAL),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            for fps in ScreenFps::ALL.iter().rev() {
                                let sel = st.settings.screen_fps == *fps;
                                if ui.selectable_label(sel, fps.label()).clicked() {
                                    st.settings.screen_fps = *fps;
                                }
                            }
                        });
                    });

                    // Quality Preset selector
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Quality Mode")
                                .strong()
                                .color(theme::TEXT_NORMAL),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            for preset in ScreenPreset::ALL.iter().rev() {
                                let sel = st.settings.screen_preset == *preset;
                                if ui.selectable_label(sel, preset.label()).clicked() {
                                    st.settings.screen_preset = *preset;
                                }
                            }
                        });
                    });

                    // Encoder selector
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("Encoder")
                                .strong()
                                .color(theme::TEXT_NORMAL),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            egui::ComboBox::from_id_salt("screen_encoder_combo")
                                .selected_text(st.settings.screen_encoder.label())
                                .show_ui(ui, |ui| {
                                    for pref in VideoEncoderPref::ALL {
                                        ui.selectable_value(
                                            &mut st.settings.screen_encoder,
                                            pref,
                                            pref.label(),
                                        );
                                    }
                                });
                        });
                    });

                    // Live output preview summary
                    if let Some(src) = st
                        .screenshare
                        .available_sources
                        .get(self.selected_source_idx)
                        .cloned()
                    {
                        let preview_cfg = ScreenShareConfig {
                            source: src,
                            quality: st.settings.screen_quality,
                            fps: st.settings.screen_fps,
                            preset: st.settings.screen_preset,
                            encoder_pref: st.settings.screen_encoder,
                            share_audio: st.settings.screen_share_audio,
                        };
                        let enc = screenshare_capture::select_encoder(
                            preview_cfg.encoder_pref,
                            &st.screenshare.detected_encoders,
                        );
                        let prof = screenshare_capture::EncodingProfile::compute(&preview_cfg, enc);
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "Output: {}×{} @ {} FPS · {:.1} Mbps · {}",
                                prof.width,
                                prof.height,
                                prof.fps,
                                (prof.target_bitrate_kbps as f32) / 1000.0,
                                prof.encoder.display_name()
                            ))
                            .small()
                            .color(theme::TEXT_MUTED),
                        );

                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            let is_live = st.screenshare.is_live();
                            let btn_lbl = if is_live {
                                "Apply Stream Settings"
                            } else {
                                "Go Live"
                            };
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(btn_lbl)
                                            .strong()
                                            .color(egui::Color32::WHITE),
                                    )
                                    .fill(theme::BLURPLE),
                                )
                                .clicked()
                            {
                                start_cfg = Some(preview_cfg);
                            }
                            if is_live && ui.button("Stop Streaming").clicked() {
                                do_stop_screenshare = true;
                            }
                        });
                    }
                });
            self.show_screen_picker = open;
            if do_refresh_sources {
                let _ = self.screen_cmds.send(ScreenShareCmd::RefreshSources);
            }
            if do_stop_screenshare {
                self.stop_screenshare(st);
                self.show_screen_picker = false;
            }
            if let Some(cfg) = start_cfg {
                self.start_or_update_screenshare(st, cfg);
                self.show_screen_picker = false;
            }
        }

        // Stream Viewer modal when watching another user's Go Live stream.
        if st.screenshare.watching_stream_key.is_some() {
            let mut open = true;
            if let Some(img) = st.screenshare.watching_frame.take() {
                if st.screenshare.watching_frame_seq != self.watch_tex_seq {
                    self.watch_tex_seq = st.screenshare.watching_frame_seq;
                    self.watch_tex = Some(ctx.load_texture(
                        "watching_stream_frame",
                        img,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
            let streamer_name = st
                .screenshare
                .watching_streamer_id
                .as_deref()
                .and_then(|id| st.users.get(id))
                .map(|u| u.display_name().to_string())
                .unwrap_or_else(|| "Stream".into());
            egui::Window::new(format!("Watching {streamer_name}"))
                .open(&mut open)
                .default_size([860.0, 520.0])
                .resizable(true)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        let (w, h) = st.screenshare.watching_resolution;
                        let info = if w > 0 {
                            format!("{w}×{h} · {:.0} FPS", st.screenshare.watching_fps)
                        } else {
                            format!("{:?}", st.screenshare.watching_status)
                        };
                        ui.label(egui::RichText::new(info).small().color(theme::TEXT_MUTED));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Stop Watching").clicked() {
                                do_stop_watch = true;
                            }
                        });
                    });
                    ui.separator();
                    if let Some(tex) = &self.watch_tex {
                        let avail = ui.available_size();
                        let tex_sz = tex.size_vec2();
                        let scale = (avail.x / tex_sz.x).min(avail.y / tex_sz.y).max(0.1);
                        ui.centered_and_justified(|ui| {
                            ui.image((tex.id(), tex_sz * scale));
                        });
                    } else {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                egui::RichText::new("Waiting for video keyframes…")
                                    .color(theme::TEXT_MUTED),
                            );
                        });
                    }
                });
            if !open || do_stop_watch {
                self.stop_watching_stream(st);
            }
        }
    }
}

fn find_channel_header(st: &State, ch_id: &str) -> (String, Option<String>, model::ChanKind) {
    if let Some(dm) = st.dms.iter().find(|c| c.id == ch_id) {
        return (dm.name.clone(), dm.topic.clone(), dm.kind);
    }
    for g in &st.guilds {
        for sec in &g.sections {
            if let Some(c) = sec.channels.iter().find(|c| c.id == ch_id) {
                return (c.name.clone(), c.topic.clone(), c.kind);
            }
        }
    }
    for f in st.forums.values() {
        if let Some(c) = f.posts.iter().find(|c| c.id == ch_id) {
            return (c.name.clone(), None, c.kind);
        }
    }
    (ch_id.to_string(), None, model::ChanKind::Text)
}

/// Discord forum/media channel: a list of post cards. Returns the post the user opened.
fn draw_forum_view(
    ui: &mut egui::Ui,
    st: &State,
    forum_id: &str,
    cmds: &mut tokio::sync::mpsc::UnboundedSender<Cmd>,
) -> Option<String> {
    let mut open = None;
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(24, 16))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Posts")
                        .size(18.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icons::icon_button(
                        ui,
                        icons::ph::ARROWS_CLOCKWISE,
                        icons::Tone::Normal,
                        "Refresh",
                    )
                    .clicked()
                    {
                        let _ = cmds.send(Cmd::LoadForum(forum_id.to_owned()));
                    }
                });
            });
            ui.add_space(8.0);
            let Some(f) = st.forums.get(forum_id) else {
                ui.spinner();
                return;
            };
            if let Some(e) = &f.error {
                ui.colored_label(theme::SNIPE_RED, format!("Could not load posts: {e}"));
            }
            if f.loading && f.posts.is_empty() {
                ui.spinner();
            }
            if !f.loading && f.posts.is_empty() && f.error.is_none() {
                ui.label(egui::RichText::new("No active posts.").color(theme::TEXT_MUTED));
            }
            egui::ScrollArea::vertical()
                .id_salt(("forum", forum_id))
                .auto_shrink(false)
                .show(ui, |ui| {
                    for post in &f.posts {
                        let resp = egui::Frame::new()
                            .fill(theme::BG_SIDEBAR)
                            .corner_radius(8.0)
                            .inner_margin(egui::Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    egui::RichText::new(&post.name)
                                        .size(16.0)
                                        .strong()
                                        .color(theme::TEXT_PRIMARY),
                                );
                                if let Some(p) = f.previews.get(&post.id).filter(|p| !p.is_empty())
                                {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(truncate_chars(
                                                &p.replace('\n', " "),
                                                160,
                                            ))
                                            .color(theme::TEXT_MUTED),
                                        )
                                        .wrap(),
                                    );
                                }
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}  {}",
                                        icons::ph::CHAT_CIRCLE_TEXT,
                                        post.message_count
                                    ))
                                    .small()
                                    .color(theme::TEXT_MUTED),
                                );
                            })
                            .response
                            .interact(egui::Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() {
                            open = Some(post.id.clone());
                        }
                        ui.add_space(8.0);
                    }
                });
        });
    open
}

struct QuickItem {
    name: String,
    sub: String,
    icon: &'static str,
    guild: Option<String>,
    channel: Option<String>,
    unread: bool,
    rank: (u8, usize),
}

/// Match quality: 0 exact, 1 prefix, 2 word prefix, 3 substring, 4 in-order letters; None = no match.
fn quick_rank(name: &str, q: &str) -> Option<u8> {
    if q.is_empty() {
        return Some(4);
    }
    let n = name.to_lowercase();
    if n == q {
        return Some(0);
    }
    if n.starts_with(q) {
        return Some(1);
    }
    if n.split(|c: char| !c.is_alphanumeric())
        .any(|w| w.starts_with(q))
    {
        return Some(2);
    }
    if n.contains(q) {
        return Some(3);
    }
    let mut chars = n.chars();
    q.chars()
        .all(|qc| chars.by_ref().any(|c| c == qc))
        .then_some(4)
}

/// Ranked quick-switcher targets: DMs, channels (incl. threads and forum posts) and servers.
fn quick_switch_results(st: &State, query: &str) -> Vec<QuickItem> {
    let q = query
        .trim()
        .trim_start_matches(['#', '@', '*'])
        .to_lowercase();
    let mut out = Vec::new();
    for dm in &st.dms {
        if let Some(r) = quick_rank(&dm.name, &q) {
            out.push(QuickItem {
                name: dm.name.clone(),
                sub: "DIRECT MESSAGE".into(),
                icon: icons::ph::AT,
                guild: None,
                channel: Some(dm.id.clone()),
                unread: dm.unread,
                rank: (r, 0),
            });
        }
    }
    for g in &st.guilds {
        if let Some(r) = quick_rank(&g.name, &q) {
            let first = g
                .sections
                .iter()
                .flat_map(|s| &s.channels)
                .find(|c| c.kind.is_text_readable() && c.kind != ChanKind::Thread)
                .map(|c| c.id.clone());
            out.push(QuickItem {
                name: g.name.clone(),
                sub: "SERVER".into(),
                icon: icons::ph::SQUARES_FOUR,
                guild: Some(g.id.clone()),
                channel: first,
                unread: g.unread,
                rank: (r, 1),
            });
        }
        for c in g.sections.iter().flat_map(|s| &s.channels) {
            if let Some(r) = quick_rank(&c.name, &q) {
                out.push(QuickItem {
                    name: c.name.clone(),
                    sub: g.name.to_uppercase(),
                    icon: icons::channel_icon(c.kind),
                    guild: Some(g.id.clone()),
                    channel: Some(c.id.clone()),
                    unread: c.unread,
                    rank: (r, 2),
                });
            }
        }
    }
    // Unread and exact/prefix matches first; stable within the same quality.
    out.sort_by_key(|i| (i.rank.0, !i.unread, i.rank.1));
    out.truncate(60);
    out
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
    let label = if count > 9 {
        "9+".to_string()
    } else {
        count.to_string()
    };
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(9.5),
        theme::TEXT_PRIMARY,
    );
}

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
        if let Some(stem) = mapped
            .strip_suffix(".mp4")
            .or_else(|| mapped.strip_suffix(".webm"))
        {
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
        icons::ph::SPEAKER_HIGH,
        egui::FontId::proportional(9.5),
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
) -> egui::Response {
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
    resp
}

/// Discord-style member row: avatar + status, role-colored name, activity line.
#[allow(clippy::too_many_arguments)]
fn draw_member_row(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    tex: &mut TextureCache,
    images: &HashMap<String, model::ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    avatar: Option<&str>,
    name: &str,
    color: egui::Color32,
    status: PresenceStatus,
    activity: Option<&str>,
    bot: bool,
    owner: bool,
    boosting: bool,
    decoration: Option<&str>,
) -> egui::Response {
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 42.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, theme::BG_HOVER);
    }
    let offline = status == PresenceStatus::Offline;
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::vec2(8.0, 5.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    if offline && !resp.hovered() {
        child.set_opacity(0.35);
    }
    let av = media::draw_avatar(
        &mut child,
        ctx,
        tex,
        images,
        cmds,
        avatar,
        name,
        32.0,
        (!offline).then_some(status),
    );
    if let Some(deco) = decoration {
        paint_decoration(&mut child, ctx, tex, images, cmds, av.rect, deco);
    }
    child.add_space(10.0);
    child.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        if activity.is_none() {
            ui.add_space(7.0);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.add(
                egui::Label::new(egui::RichText::new(name).size(14.5).color(color))
                    .truncate()
                    .selectable(false),
            );
            if boosting {
                ui.label(
                    egui::RichText::new(icons::ph::DIAMOND)
                        .size(13.0)
                        .color(theme::BOOST_PINK),
                )
                .on_hover_text("Server Booster");
            }
            if owner {
                ui.label(
                    egui::RichText::new(icons::ph::CROWN)
                        .size(13.0)
                        .color(theme::IDLE),
                )
                .on_hover_text("Server Owner");
            }
            if bot {
                egui::Frame::new()
                    .fill(theme::BLURPLE)
                    .corner_radius(3)
                    .inner_margin(egui::Margin::symmetric(4, 0))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new("APP")
                                .size(10.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                    });
            }
        });
        if let Some(a) = activity {
            ui.add(
                egui::Label::new(egui::RichText::new(a).size(12.0).color(theme::TEXT_MUTED))
                    .truncate()
                    .selectable(false),
            );
        }
    });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Discord profile popout: banner, avatar, names, activity, roles and quick actions.
#[allow(clippy::too_many_arguments)]
fn draw_profile_card(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    st: &State,
    tex: &mut TextureCache,
    cmds: &mpsc::UnboundedSender<Cmd>,
    gid: Option<&str>,
    uid: &str,
    actions: &mut Vec<MediaAction>,
    mention: &mut Option<(String, String)>,
    lightbox: &mut Option<Lightbox>,
) {
    let g = gid.and_then(|gid| st.guilds.iter().find(|g| g.id == gid));
    let m = g.and_then(|g| g.members.get(uid));
    let u = st.users.get(uid);
    let display = m
        .and_then(|m| m.nick.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| u.map(|u| u.display_name().to_owned()))
        .unwrap_or_else(|| uid.to_owned());
    let avatar = m
        .zip(gid)
        .and_then(|(m, gid)| {
            model::server_avatar_url_sized(gid, uid, m.guild_avatar_hash.as_deref(), 128)
        })
        .or_else(|| u.and_then(|u| u.avatar_url(128)));
    let hires = m
        .zip(gid)
        .and_then(|(m, gid)| {
            model::server_avatar_url_sized(gid, uid, m.guild_avatar_hash.as_deref(), 1024)
        })
        .or_else(|| u.and_then(|u| u.avatar_url(1024)));
    let roles = match (g, m) {
        (Some(g), Some(m)) => g.member_roles(&m.role_ids),
        _ => Vec::new(),
    };
    let prof = st.profiles.get(uid);
    let banner = prof
        .and_then(|p| p.accent_color)
        .map(|c| egui::Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8))
        .or_else(|| {
            roles
                .iter()
                .find_map(|r| r.rgb())
                .map(|[r, gg, b]| egui::Color32::from_rgb(r, gg, b))
        })
        .unwrap_or(theme::BLURPLE);
    let banner_img = prof.and_then(|p| p.banner_url.as_deref());
    let status = st
        .presences
        .get(uid)
        .copied()
        .unwrap_or(PresenceStatus::Offline);
    egui::Frame::new()
        .fill(theme::BG_RAIL)
        .corner_radius(8)
        .shadow(egui::epaint::Shadow {
            offset: [0, 4],
            blur: 16,
            spread: 0,
            color: egui::Color32::from_black_alpha(140),
        })
        .show(ui, |ui| {
            ui.set_width(300.0);
            let banner_h = if banner_img.is_some() { 105.0 } else { 60.0 };
            let (banner_rect, _) =
                ui.allocate_exact_size(egui::vec2(300.0, banner_h), egui::Sense::hover());
            ui.painter().rect_filled(
                banner_rect,
                egui::CornerRadius {
                    nw: 8,
                    ne: 8,
                    sw: 0,
                    se: 0,
                },
                banner,
            );
            if let Some(t) = banner_img.and_then(|u| tex.get_or_request(ctx, u, &st.images, cmds)) {
                egui::Image::new((t, banner_rect.size()))
                    .corner_radius(egui::CornerRadius {
                        nw: 8,
                        ne: 8,
                        sw: 0,
                        se: 0,
                    })
                    .paint_at(ui, banner_rect);
            }
            egui::Frame::new()
                .inner_margin(egui::Margin {
                    left: 16,
                    right: 16,
                    top: 0,
                    bottom: 14,
                })
                .show(ui, |ui| {
                    ui.add_space(-34.0);
                    let av = ui
                        .horizontal(|ui| {
                            let av = media::draw_avatar(
                                ui,
                                ctx,
                                tex,
                                &st.images,
                                cmds,
                                avatar.as_deref(),
                                &display,
                                80.0,
                                Some(status),
                            );
                            if let Some(deco) = u.and_then(|u| u.decoration.as_deref()) {
                                paint_decoration(ui, ctx, tex, &st.images, cmds, av.rect, deco);
                            }
                            // Badges (Nitro, booster, HypeSquad, ...) sit beside the avatar like Discord.
                            if let Some(p) = prof {
                                ui.add_space(8.0);
                                ui.vertical(|ui| {
                                    ui.add_space(42.0);
                                    egui::Frame::new()
                                        .fill(theme::BG_SIDEBAR)
                                        .corner_radius(8)
                                        .inner_margin(egui::Margin::symmetric(4, 2))
                                        .show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing.x = 2.0;
                                                for (desc, url) in &p.badges {
                                                    if let Some(t) = tex
                                                        .get_or_request(ctx, url, &st.images, cmds)
                                                    {
                                                        ui.add(egui::Image::new((
                                                            t,
                                                            egui::vec2(22.0, 22.0),
                                                        )))
                                                        .on_hover_text(desc);
                                                    }
                                                }
                                            });
                                        });
                                });
                            }
                            av
                        })
                        .inner;
                    if av.on_hover_text("View avatar").clicked() {
                        if let Some(url) = &hires {
                            *lightbox = Some(Lightbox {
                                url: url.clone(),
                                title: format!("{display}'s Avatar"),
                            });
                        }
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(&display)
                            .size(20.0)
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    if let Some(u) = u {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&u.username).color(theme::TEXT_NORMAL));
                            if u.bot {
                                ui.label(
                                    egui::RichText::new("APP")
                                        .small()
                                        .strong()
                                        .color(theme::BLURPLE),
                                );
                            }
                        });
                    }
                    if let Some(p) = prof.filter(|p| !p.pronouns.is_empty()) {
                        ui.label(
                            egui::RichText::new(&p.pronouns)
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                    }
                    if let Some(a) = st.activities.get(uid) {
                        ui.label(egui::RichText::new(a).color(theme::TEXT_MUTED));
                    }
                    if prof.is_some_and(|p| p.loading) {
                        ui.spinner();
                    }
                    if let Some(p) = prof.filter(|p| !p.bio.is_empty()) {
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new("ABOUT ME")
                                .size(11.5)
                                .strong()
                                .color(theme::TEXT_MUTED),
                        );
                        ui.add(
                            egui::Label::new(egui::RichText::new(&p.bio).color(theme::TEXT_NORMAL))
                                .wrap(),
                        );
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("MEMBER SINCE")
                            .size(11.5)
                            .strong()
                            .color(theme::TEXT_MUTED),
                    );
                    let created = uid
                        .parse::<u64>()
                        .ok()
                        .and_then(|id| {
                            chrono::DateTime::from_timestamp_millis(
                                ((id >> 22) + 1_420_070_400_000) as i64,
                            )
                        })
                        .map(|d| d.format("%b %-d, %Y").to_string());
                    let joined = m
                        .and_then(|m| m.joined_at.as_deref())
                        .map(markdown::format_date_divider);
                    ui.horizontal(|ui| {
                        if let Some(c) = created {
                            ui.label(
                                egui::RichText::new(format!("{}  {c}", icons::ph::DISCORD_LOGO))
                                    .color(theme::TEXT_NORMAL),
                            )
                            .on_hover_text("Discord");
                        }
                        if let (Some(j), Some(g)) = (joined, g) {
                            ui.label(
                                egui::RichText::new(format!("•  {j}")).color(theme::TEXT_NORMAL),
                            )
                            .on_hover_text(format!("Joined {}", g.name));
                        }
                    });
                    if let Some(since) = m.and_then(|m| m.premium_since.as_deref()) {
                        ui.label(
                            egui::RichText::new(format!(
                                "{}  Boosting since {}",
                                icons::ph::DIAMOND,
                                markdown::format_date_divider(since)
                            ))
                            .color(theme::BOOST_PINK),
                        );
                    }
                    if let Some(since) = prof.and_then(|p| p.premium_since.as_deref()) {
                        ui.label(
                            egui::RichText::new(format!(
                                "{}  Nitro since {}",
                                icons::ph::SEAL_CHECK,
                                markdown::format_date_divider(since)
                            ))
                            .color(theme::BLURPLE),
                        );
                    }
                    if !roles.is_empty() {
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new("ROLES")
                                .size(11.5)
                                .strong()
                                .color(theme::TEXT_MUTED),
                        );
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                            for r in &roles {
                                let col = r
                                    .rgb()
                                    .map(|[a, b, c]| egui::Color32::from_rgb(a, b, c))
                                    .unwrap_or(theme::TEXT_MUTED);
                                egui::Frame::new()
                                    .fill(theme::BG_SIDEBAR)
                                    .corner_radius(4)
                                    .inner_margin(egui::Margin::symmetric(6, 2))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            let (dot, _) = ui.allocate_exact_size(
                                                egui::vec2(10.0, 10.0),
                                                egui::Sense::hover(),
                                            );
                                            ui.painter().circle_filled(dot.center(), 5.0, col);
                                            if let Some(e) = &r.unicode_emoji {
                                                ui.label(e);
                                            }
                                            ui.label(
                                                egui::RichText::new(&r.name)
                                                    .size(12.0)
                                                    .color(theme::TEXT_NORMAL),
                                            );
                                        });
                                    });
                            }
                        });
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(format!("{}  Mention", icons::ph::AT)).clicked() {
                            *mention = Some((display.clone(), uid.to_owned()));
                        }
                        if ui.button(format!("{}  Copy ID", icons::ph::COPY)).clicked() {
                            actions.push(MediaAction::CopyText {
                                text: uid.to_owned(),
                                label: "User ID".into(),
                            });
                        }
                    });
                });
        });
}

/// Message author resolved against the live member cache.
struct AuthorView {
    name: String,
    color: Option<[u8; 3]>,
    avatar: Option<String>,
    decoration: Option<String>,
    /// Highest role icon: image URL or unicode emoji, with the role name.
    role_icon: Option<(Option<String>, Option<String>, String)>,
    boosting_since: Option<String>,
    server_tag: Option<(String, Option<String>)>,
}

impl AuthorView {
    fn new(st: &State, g: Option<&model::Guild>, mm: Option<&model::MemberInfo>, m: &Msg) -> Self {
        let user = st.users.get(&m.author_id);
        let name = mm
            .and_then(|x| x.nick.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| m.author.clone());
        let color = g
            .zip(mm)
            .and_then(|(g, x)| g.role_color_for(&x.role_ids))
            .or(m.author_color);
        let avatar = g
            .zip(mm)
            .and_then(|(g, x)| {
                model::server_avatar_url_sized(
                    &g.id,
                    &m.author_id,
                    x.guild_avatar_hash.as_deref(),
                    64,
                )
            })
            .or_else(|| m.display_avatar().map(str::to_owned));
        let role_icon = g.zip(mm).and_then(|(g, x)| {
            g.member_roles(&x.role_ids)
                .into_iter()
                .find(|r| r.icon.is_some() || r.unicode_emoji.is_some())
                .map(|r| {
                    (
                        r.icon.as_deref().map(|i| model::role_icon_url(&r.id, i)),
                        r.unicode_emoji.clone(),
                        r.name.clone(),
                    )
                })
        });
        Self {
            name,
            color,
            avatar,
            decoration: user.and_then(|u| u.decoration.clone()),
            role_icon,
            boosting_since: mm.and_then(|x| x.premium_since.clone()),
            server_tag: user.and_then(|u| u.server_tag.clone()),
        }
    }
}

/// Role icon, server tag and booster gem after a name, as Discord shows them.
fn draw_name_badges(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    tex: &mut TextureCache,
    images: &HashMap<String, model::ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    a: &AuthorView,
) {
    if let Some((url, emoji, role)) = &a.role_icon {
        match (
            url.as_deref()
                .and_then(|u| tex.get_or_request(ctx, u, images, cmds)),
            emoji,
        ) {
            (Some(t), _) => {
                ui.add(egui::Image::new((t, egui::vec2(18.0, 18.0))))
                    .on_hover_text(role);
            }
            (None, Some(e)) => {
                let u = emoji::twemoji_url(e);
                if let Some(t) = tex.get_or_request(ctx, &u, images, cmds) {
                    ui.add(egui::Image::new((t, egui::vec2(18.0, 18.0))))
                        .on_hover_text(role);
                }
            }
            _ => {}
        }
    }
    if let Some((tag, badge)) = &a.server_tag {
        egui::Frame::new()
            .fill(theme::BG_SELECTED)
            .corner_radius(4)
            .inner_margin(egui::Margin::symmetric(4, 1))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    if let Some(t) = badge
                        .as_deref()
                        .and_then(|u| tex.get_or_request(ctx, u, images, cmds))
                    {
                        ui.add(egui::Image::new((t, egui::vec2(12.0, 12.0))));
                    }
                    ui.label(
                        egui::RichText::new(tag)
                            .size(11.0)
                            .strong()
                            .color(theme::TEXT_NORMAL),
                    );
                });
            })
            .response
            .on_hover_text("Server Tag");
    }
    if let Some(since) = &a.boosting_since {
        ui.label(
            egui::RichText::new(icons::ph::DIAMOND)
                .size(14.0)
                .color(theme::BOOST_PINK),
        )
        .on_hover_text(format!(
            "Server boosting since {}",
            markdown::format_date_divider(since)
        ));
    }
}

/// Avatar decoration drawn over an avatar (it extends ~20% past the avatar).
fn paint_decoration(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    tex: &mut TextureCache,
    images: &HashMap<String, model::ImgState>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    avatar_rect: egui::Rect,
    asset: &str,
) {
    if let Some(t) = tex.get_or_request(ctx, &model::decoration_url(asset), images, cmds) {
        let r = egui::Rect::from_center_size(avatar_rect.center(), avatar_rect.size() * 1.2);
        egui::Image::new((t, r.size())).paint_at(ui, r);
    }
}

/// Composer text with picked mentions/channels (and @everyone/@here) drawn as blue mention pills.
/// Focus a text box and put the caret at the end.
fn focus_text_end(ctx: &egui::Context, r: &egui::Response, chars: usize) {
    r.request_focus();
    if let Some(mut state) = egui::TextEdit::load_state(ctx, r.id) {
        let end = egui::text::CCursor::new(chars);
        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
        state.store(ctx, r.id);
    }
}

/// Discord's slowmode wording: "5 seconds", "1 minute", "2 hours".
fn slowmode_label(secs: u32) -> String {
    let (n, unit) = match secs {
        s if s >= 3600 && s % 3600 == 0 => (s / 3600, "hour"),
        s if s >= 60 && s % 60 == 0 => (s / 60, "minute"),
        s => (s, "second"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

fn composer_job(text: &str, tags: &[String]) -> egui::text::LayoutJob {
    let normal = egui::TextFormat {
        font_id: egui::FontId::proportional(15.0),
        color: theme::TEXT_NORMAL,
        ..Default::default()
    };
    let pill = egui::TextFormat {
        color: theme::MENTION_TEXT,
        background: theme::MENTION_PILL_BG,
        ..normal.clone()
    };
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut all: Vec<&str> = tags.iter().map(String::as_str).collect();
    all.extend(["@everyone", "@here"]);
    all.sort_by_key(|t| std::cmp::Reverse(t.len()));
    for tag in all {
        let mut from = 0;
        while let Some(i) = text[from..].find(tag) {
            let (a, b) = (from + i, from + i + tag.len());
            if !ranges.iter().any(|&(x, y)| a < y && b > x) {
                ranges.push((a, b));
            }
            from = b;
        }
    }
    ranges.sort();
    let mut job = egui::text::LayoutJob::default();
    let mut pos = 0;
    for (a, b) in ranges {
        job.append(&text[pos..a], 0.0, normal.clone());
        job.append(&text[a..b], 0.0, pill.clone());
        pos = b;
    }
    job.append(&text[pos..], 0.0, normal);
    job
}

/// Profile card target: (guild, user id, anchor position).
type ProfileTarget = (Option<String>, String, egui::Pos2);

enum FolderEdit {
    Rename(String),
    Color(u32),
    Ungroup,
}

/// Make a rail icon draggable and, while something is dragged, a drop target.
/// Top/bottom quarter = insert before/after; middle = make or join a folder.
fn rail_dnd(
    ui: &mut egui::Ui,
    resp: &egui::Response,
    payload: rail::RailDrag,
    target_gid: &str,
    folder_level: bool,
    dragging: Option<&rail::RailDrag>,
    out: &mut Option<rail::DropTarget>,
) {
    if resp.is_pointer_button_down_on() && !egui::DragAndDrop::has_any_payload(ui.ctx()) {
        let moved = ui.input(|i| {
            i.pointer
                .press_origin()
                .zip(i.pointer.latest_pos())
                .is_some_and(|(a, b)| a.distance(b) > 6.0)
        });
        if moved {
            egui::DragAndDrop::set_payload(ui.ctx(), payload);
        }
    }
    let Some(d) = dragging else {
        return;
    };
    let Some(p) = ui.ctx().pointer_hover_pos() else {
        return;
    };
    let rect = resp.rect;
    if !rect.expand2(egui::vec2(12.0, 4.0)).contains(p) {
        return;
    }
    let rel = (p.y - rect.top()) / rect.height().max(1.0);
    let can_combine = matches!(d, rail::RailDrag::Guild(_)) && rect.height() > 40.0;
    let zone = if can_combine && (0.25..0.75).contains(&rel) {
        rail::Zone::Combine
    } else if rel < 0.5 {
        rail::Zone::Before
    } else {
        rail::Zone::After
    };
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("rail_drop_hint"),
    ));
    match zone {
        rail::Zone::Combine => {
            painter.rect_stroke(
                rect.expand(2.0),
                16.0,
                egui::Stroke::new(2.0, theme::TEXT_PRIMARY),
                egui::StrokeKind::Outside,
            );
        }
        rail::Zone::Before | rail::Zone::After => {
            let y = if zone == rail::Zone::Before {
                rect.top() - 4.0
            } else {
                rect.bottom() + 4.0
            };
            painter.line_segment(
                [
                    egui::pos2(rect.left() - 4.0, y),
                    egui::pos2(rect.right() + 4.0, y),
                ],
                egui::Stroke::new(3.0, theme::ONLINE),
            );
        }
    }
    *out = Some(rail::DropTarget {
        guild_id: target_gid.to_owned(),
        folder_level,
        zone,
    });
}

#[allow(clippy::too_many_arguments)]
/// Members matching the `@query` at the end of `input`: (user id, display name), best first.
#[derive(Clone)]
struct Completion {
    /// Byte offset in the input where the completed token starts.
    from: usize,
    insert: String,
    label: String,
    image: Option<String>,
    /// (visible tag, wire form) resolved on send, e.g. (`@name`, `<@id>`).
    mention: Option<(String, String)>,
    section: &'static str,
    /// Muted text on the right: username, server, or category.
    detail: String,
    /// Phosphor icon for rows without an image (channels).
    icon: Option<&'static str>,
}

/// Completions for the token being typed at the end of the input.
fn completions(
    st: &State,
    guild_id: Option<&str>,
    channel_id: &str,
    input: &str,
) -> Vec<Completion> {
    let start = input.rfind(char::is_whitespace).map_or(0, |i| {
        i + input[i..].chars().next().map_or(1, char::len_utf8)
    });
    let token = &input[start..];
    if let Some(q) = token.strip_prefix('@') {
        let _ = q;
        return mention_candidates(st, guild_id, channel_id, input)
            .into_iter()
            .map(|(id, name)| Completion {
                from: start,
                insert: format!("@{name}"),
                label: name.clone(),
                image: st.users.get(&id).and_then(|u| u.avatar_url(64)),
                detail: st
                    .users
                    .get(&id)
                    .map(|u| u.username.clone())
                    .unwrap_or_default(),
                mention: Some((format!("@{name}"), format!("<@{id}>"))),
                section: "MEMBERS",
                icon: None,
            })
            .collect();
    }
    if let Some(q) = token.strip_prefix(':') {
        if q.chars().count() < 2 || q.contains(':') {
            return Vec::new();
        }
        let ql = q.to_lowercase();
        let mut out: Vec<Completion> = Vec::new();
        // Custom emoji: current server first, then the rest.
        let mut guilds: Vec<&model::Guild> = st.guilds.iter().collect();
        guilds.sort_by_key(|g| Some(g.id.as_str()) != guild_id);
        for g in guilds {
            for e in &g.emojis {
                if e.name.to_lowercase().starts_with(&ql) && out.len() < 10 {
                    out.push(Completion {
                        from: start,
                        insert: format!(":{}:", e.name),
                        label: format!(":{}:", e.name),
                        image: Some(e.url(48)),
                        mention: Some((format!(":{}:", e.name), e.markdown_tag())),
                        section: "EMOJI MATCHING",
                        detail: g.name.clone(),
                        icon: None,
                    });
                }
            }
        }
        let mut std: Vec<(bool, &'static emojis::Emoji, &str)> = emojis::iter()
            .filter_map(|e| {
                let code = e.shortcodes().find(|s| s.contains(&ql))?;
                Some((!code.starts_with(&ql), e, code))
            })
            .collect();
        std.sort_by_key(|(contains_only, _, code)| (*contains_only, code.len()));
        for (_, e, code) in std
            .into_iter()
            .take(10usize.saturating_sub(out.len()).max(4))
        {
            out.push(Completion {
                from: start,
                insert: e.as_str().to_string(),
                label: format!(":{code}:"),
                image: Some(emoji::twemoji_url(e.as_str())),
                mention: None,
                section: "EMOJI MATCHING",
                detail: String::new(),
                icon: None,
            });
        }
        return out;
    }
    if let Some(q) = token.strip_prefix('#') {
        let ql = q.to_lowercase();
        let Some(g) = guild_id.and_then(|gid| st.guilds.iter().find(|g| g.id == gid)) else {
            return Vec::new();
        };
        let mut out: Vec<(bool, Completion)> = g
            .sections
            .iter()
            .flat_map(|s| s.channels.iter().map(move |c| (s, c)))
            .filter(|(_, c)| !c.archived && c.name.to_lowercase().contains(&ql))
            .map(|(sec, c)| {
                (
                    !c.name.to_lowercase().starts_with(&ql),
                    Completion {
                        from: start,
                        insert: format!("#{}", c.name),
                        label: c.name.clone(),
                        image: None,
                        mention: Some((format!("#{}", c.name), format!("<#{}>", c.id))),
                        section: "CHANNELS",
                        detail: sec.name.clone().unwrap_or_default().to_uppercase(),
                        icon: Some(icons::channel_icon(c.kind)),
                    },
                )
            })
            .collect();
        out.sort_by_key(|(rank, _)| *rank);
        return out.into_iter().take(10).map(|(_, c)| c).collect();
    }
    Vec::new()
}

fn mention_candidates(
    st: &State,
    guild_id: Option<&str>,
    channel_id: &str,
    input: &str,
) -> Vec<(String, String)> {
    let Some(at) = input.rfind('@') else {
        return Vec::new();
    };
    let query = &input[at + 1..];
    let starts_token = at == 0 || input[..at].ends_with(char::is_whitespace);
    if !starts_token || query.contains(char::is_whitespace) || query.len() > 32 {
        return Vec::new();
    }
    let q = query.to_lowercase();
    let guild = guild_id.and_then(|gid| st.guilds.iter().find(|g| g.id == gid));
    let name_of = |uid: &str| -> Option<(String, String)> {
        let nick = guild
            .and_then(|g| g.members.get(uid))
            .and_then(|m| m.nick.clone())
            .filter(|n| !n.is_empty());
        let user = st.users.get(uid);
        let display = nick.or_else(|| user.map(|u| u.display_name().to_string()))?;
        let username = user.map(|u| u.username.to_lowercase()).unwrap_or_default();
        Some((display, username))
    };
    // Recent authors first (most likely targets), then the rest of the guild.
    let mut ids: Vec<&str> = Vec::new();
    if let Some(list) = st.messages.get(channel_id) {
        for m in list.iter().rev() {
            if !ids.contains(&m.author_id.as_str()) {
                ids.push(&m.author_id);
            }
        }
    }
    if let Some(g) = guild {
        ids.extend(g.members.keys().map(String::as_str));
    }
    let me = st.me.as_ref().map(|m| m.id.as_str());
    let mut out: Vec<(u8, String, String)> = Vec::new();
    for uid in ids {
        if Some(uid) == me || out.iter().any(|(_, id, _)| id == uid) {
            continue;
        }
        let Some((display, username)) = name_of(uid) else {
            continue;
        };
        let d = display.to_lowercase();
        let rank = if d.starts_with(&q) || username.starts_with(&q) {
            0
        } else if d.contains(&q) || username.contains(&q) {
            1
        } else {
            continue;
        };
        out.push((rank, uid.to_string(), display));
    }
    out.sort_by_key(|(rank, _, _)| *rank);
    out.into_iter()
        .take(8)
        .map(|(_, id, name)| (id, name))
        .collect()
}

/// Turn picked `@Name` tags into Discord `<@id>` mentions.
/// Discord's own icon for the window and taskbar (also embedded in the exe by build.rs).
fn discord_icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../assets/discord.ico"))
        .expect("bundled icon")
        .into_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

/// Replace the visible tags picked in the composer (`@name`, `#channel`, `:emoji:`) with
/// their wire form (`<@id>`, `<#id>`, `<:name:id>`). Longest tags first so `@al` never eats `@alice`.
fn resolve_mentions(mut content: String, picked: &[(String, String)]) -> String {
    let mut picked: Vec<&(String, String)> = picked.iter().collect();
    picked.sort_by_key(|(tag, _)| std::cmp::Reverse(tag.len()));
    for (tag, wire) in picked {
        content = content.replace(tag.as_str(), wire);
    }
    content
}

/// Discord-style toolbar icon: flat until hovered, fixed square size.
fn hover_bar_button(text: impl Into<egui::RichText>) -> egui::Button<'static> {
    egui::Button::new(text.into().size(16.0))
        .frame_when_inactive(false)
        .corner_radius(4.0)
        .min_size(egui::vec2(28.0, 26.0))
}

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
            for (lbl, v) in [
                ("0%", 0.0),
                ("50%", 0.5),
                ("100%", 1.0),
                ("150%", 1.5),
                ("200%", 2.0),
            ] {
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
) -> (egui::Response, bool) {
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
        #[allow(deprecated)] // registers beneath children, so the × and name still click.
        let row = ui.interact_bg(egui::Sense::click());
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
        row
    });
    let row = out.inner;
    clicked |= row.clicked();
    row.context_menu(|ui| {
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
    (row, clicked)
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
        [
            egui::pos2(tx, rect.min.y - 1.0),
            egui::pos2(tx, rect.max.y + 1.0),
        ],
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
    let is_voice = c.kind.is_voice();
    let text_color = if voice_connected {
        theme::ONLINE
    } else if selected || c.unread {
        theme::TEXT_PRIMARY
    } else {
        theme::TEXT_MUTED
    };
    let mut label = egui::RichText::new(format!("{}  {}", icons::channel_icon(c.kind), c.name))
        .size(14.5)
        .color(text_color);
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
            if c.kind == ChanKind::Thread {
                ui.add_space(16.0);
            }
            let btn = ui.add_sized(
                [(ui.available_width() - right_reserve).max(60.0), 24.0],
                egui::Button::selectable(selected || voice_connected, label),
            );
            if is_voice {
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new(icons::ph::CHAT_CIRCLE_TEXT)
                                .size(15.0)
                                .color(theme::TEXT_MUTED),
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
            // Discord's white unread pill on the left edge.
            if c.unread && !selected {
                let r = btn.rect;
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(r.left() - 8.0, r.center().y - 4.0),
                        egui::vec2(4.0, 8.0),
                    ),
                    2.0,
                    theme::TEXT_PRIMARY,
                );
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
    let (screen_tx, screen_rx) = mpsc::unbounded_channel();
    let screen_tx_app = screen_tx.clone();
    let tok = load_token();
    let st2 = st.clone();

    shortcut::set_process_app_id();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Discord (DCMod Native v2)")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([260.0, 200.0])
            .with_icon(discord_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "Discord (DCMod Native v2)",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            theme::install_fonts(&ctx);
            shortcut::ensure_start_menu();
            theme::apply_discord_theme(&ctx, initial_scale);

            match tok {
                None => {
                    logger::warn(
                        "app",
                        "no Discord token found in DCMOD_TOKEN or Credential Manager",
                    );
                    st2.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status =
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
                            tokio::spawn(screenshare::run_screenshare_manager(
                                st2.clone(),
                                ctx.clone(),
                                screen_rx,
                            ));
                            gateway::run_gateway(t, st2, ctx, gw_rx, voice_tx, screen_tx).await;
                        });
                    });
                }
            }

            Ok(Box::new(App {
                st,
                cmds: cmd_tx,
                gw_cmds: gw_tx,
                voice_cmds: voice_tx_app,
                screen_cmds: screen_tx_app,
                show_screen_picker: false,
                selected_source_idx: 0,
                watch_tex: None,
                watch_tex_seq: 0,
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
                gif_btn_rect: None,
                slowmode_until: HashMap::new(),
                mention_sel: 0,
                picked_mentions: Vec::new(),
                folder_name_buf: HashMap::new(),
                requested_members: HashSet::new(),
                profile: None,
                last_member_query: None,
                gif_prefetched: false,
                gif_fetch_sent: false,
                muted_guild_count: 0,
                initial_sync_done: false,
            }))
        }),
    )
}

#[cfg(test)]
mod mention_tests {
    use super::*;

    #[test]
    fn mention_autocomplete_and_resolve() {
        let mut st = State::default();
        for (id, name) in [("1", "alice"), ("2", "albert"), ("3", "bob")] {
            st.users.insert(
                id.into(),
                model::UserInfo {
                    id: id.into(),
                    username: name.into(),
                    global_name: None,
                    avatar_hash: None,
                    bot: false,
                    decoration: None,
                    server_tag: None,
                },
            );
        }
        fn ids(st: &State, input: &str) -> Vec<String> {
            let mut v: Vec<_> = mention_candidates(st, None, "c", input)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            v.sort();
            v
        }
        // No guild and no messages: nothing to suggest.
        assert!(ids(&st, "hi @al").is_empty());
        let msgs = ["1", "2", "3"]
            .iter()
            .map(|a| {
                gateway::parse_msg(
                    &serde_json::json!({"id": a, "channel_id": "c", "author": {"id": a}}),
                    &st,
                )
            })
            .collect();
        st.messages.insert("c".into(), msgs);
        assert_eq!(ids(&st, "hi @al"), ["1", "2"]);
        assert_eq!(ids(&st, "@bo"), ["3"]);
        assert!(ids(&st, "mail@al").is_empty());
        assert!(ids(&st, "@al done").is_empty());
        assert_eq!(
            resolve_mentions("hey @alice ".into(), &[("@alice".into(), "<@1>".into())]),
            "hey <@1> "
        );
    }
}
