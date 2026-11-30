//! Shared data model, state, commands, and CDN URL helpers for DCMod native v2.
#![allow(dead_code)]

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

pub const API_BASE: &str = "https://discord.com/api/v9";
pub const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=9&encoding=json";
pub const MAX_MSGS: usize = 500;
pub const MAX_EDIT_HISTORY: usize = 20;
pub const MAX_GHOST_PINGS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresenceStatus {
    Online,
    Idle,
    Dnd,
    #[default]
    Offline,
}

impl PresenceStatus {
    pub fn from_str(s: &str) -> Self {
        match s {
            "online" => Self::Online,
            "idle" => Self::Idle,
            "dnd" => Self::Dnd,
            _ => Self::Offline,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UserInfo {
    pub id: String,
    pub username: String,
    pub global_name: Option<String>,
    pub avatar_hash: Option<String>,
    pub bot: bool,
}

impl UserInfo {
    pub fn display_name(&self) -> &str {
        self.global_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.username)
    }

    pub fn avatar_url(&self, size: u32) -> Option<String> {
        avatar_url_sized(&self.id, self.avatar_hash.as_deref(), size)
    }
}

#[derive(Debug, Clone)]
pub struct RoleInfo {
    pub id: String,
    pub name: String,
    pub color: u32, // 0 = no color
    pub position: i64,
    /// Shown as its own group in the member list.
    pub hoist: bool,
    pub icon: Option<String>,
    pub unicode_emoji: Option<String>,
}

impl RoleInfo {
    pub fn rgb(&self) -> Option<[u8; 3]> {
        if self.color == 0 {
            None
        } else {
            Some([
                ((self.color >> 16) & 0xff) as u8,
                ((self.color >> 8) & 0xff) as u8,
                (self.color & 0xff) as u8,
            ])
        }
    }
}

#[derive(Debug, Clone)]
pub struct MemberInfo {
    pub user_id: String,
    pub nick: Option<String>,
    pub guild_avatar_hash: Option<String>,
    pub role_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChanKind {
    Text,
    Announcement,
    Voice,
    Stage,
    Thread,
    Forum,
    Media,
    Dm,
    GroupDm,
}

impl ChanKind {
    pub fn prefix(&self) -> &'static str {
        match self {
            Self::Text => "#",
            Self::Announcement => "📢",
            Self::Voice => "🔊",
            Self::Stage => "🎙",
            Self::Media => "🖼",
            Self::Thread => "↳",
            Self::Forum => "💬",
            Self::Dm | Self::GroupDm => "@",
        }
    }

    pub fn is_text_readable(&self) -> bool {
        !matches!(self, Self::Forum | Self::Media)
    }

    /// Joinable voice-like channel (voice or stage).
    pub fn is_voice(&self) -> bool {
        matches!(self, Self::Voice | Self::Stage)
    }

    /// Forum or media channel: a list of posts (threads), not messages.
    pub fn is_forum(&self) -> bool {
        matches!(self, Self::Forum | Self::Media)
    }
}

#[derive(Debug, Clone)]
pub struct Chan {
    pub id: String,
    pub guild_id: Option<String>,
    pub name: String,
    pub topic: Option<String>,
    pub kind: ChanKind,
    pub icon: Option<String>,         // DM recipient avatar URL (64px)
    pub icon_hires: Option<String>,   // DM recipient hi-res avatar URL (1024px)
    pub recipient_id: Option<String>, // Primary DM recipient user id (for presence/copy)
    pub last_message_id: Option<String>,
    pub unread: bool,
    pub mention_count: u32,
    pub nsfw: bool,
    /// Parent text/forum channel for threads; category id for normal channels.
    pub parent_id: Option<String>,
    /// Forum posts: message count and archived flag.
    pub message_count: u32,
    pub archived: bool,
}

/// Insert a channel into its guild: threads go right under their parent channel.
pub fn place_channel(g: &mut Guild, chan: Chan) {
    if chan.kind == ChanKind::Thread {
        if let Some(parent) = chan.parent_id.clone() {
            for sec in &mut g.sections {
                if let Some(pos) = sec.channels.iter().position(|c| c.id == parent) {
                    let mut at = pos + 1;
                    while at < sec.channels.len()
                        && sec.channels[at].kind == ChanKind::Thread
                        && sec.channels[at].parent_id.as_deref() == Some(parent.as_str())
                    {
                        at += 1;
                    }
                    sec.channels.insert(at, chan);
                    return;
                }
            }
        }
    }
    let idx = g
        .sections
        .iter()
        .position(|s| s.id.is_some() && s.id == chan.parent_id)
        .unwrap_or(0);
    g.sections[idx].channels.push(chan);
}

/// Forum post list state for one forum/media channel.
#[derive(Debug, Clone, Default)]
pub struct ForumState {
    pub loading: bool,
    pub posts: Vec<Chan>,
    /// First message preview per post id.
    pub previews: HashMap<String, String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Section {
    pub id: Option<String>,
    pub name: Option<String>, // None = uncategorized channels above categories
    pub channels: Vec<Chan>,
}

#[derive(Debug, Clone)]
pub struct GuildEmoji {
    pub id: String,
    pub name: String,
    pub animated: bool,
}

impl GuildEmoji {
    pub fn url(&self, size: u32) -> String {
        emoji_url(&self.id, size)
    }

    pub fn markdown_tag(&self) -> String {
        if self.animated {
            format!("<a:{}:{}>", self.name, self.id)
        } else {
            format!("<:{}:{}>", self.name, self.id)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuildFolder {
    pub id: Option<String>,
    pub name: Option<String>,
    pub color: Option<u32>,
    pub guild_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FavoriteGif {
    pub url: String,
    pub src: String,
    pub format: u32, // 1 = IMAGE, 2 = VIDEO
    pub width: u32,
    pub height: u32,
    pub order: u32,
}

#[derive(Debug, Clone)]
pub struct GifSearchItem {
    pub url: String,
    pub preview_url: String,
    pub width: u32,
    pub height: u32,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct Guild {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub sections: Vec<Section>,
    pub roles: HashMap<String, RoleInfo>,
    pub members: HashMap<String, MemberInfo>,
    pub emojis: Vec<GuildEmoji>,
    pub unread: bool,
    pub mention_count: u32,
    /// Discord's lazy member list (op 14): groups and members in display order.
    pub member_list: Vec<ListItem>,
    pub online_count: u32,
    pub member_count: u32,
    pub owner_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListItem {
    /// Role id, "online" or "offline".
    Group {
        id: String,
        count: u32,
    },
    Member(String),
}

impl Guild {
    /// Display name of a member-list group.
    pub fn group_name(&self, id: &str) -> String {
        match id {
            "online" => "Online".into(),
            "offline" => "Offline".into(),
            id => self
                .roles
                .get(id)
                .map_or_else(|| id.to_owned(), |r| r.name.clone()),
        }
    }

    /// Roles of a member, highest first (excluding @everyone).
    pub fn member_roles(&self, role_ids: &[String]) -> Vec<&RoleInfo> {
        let mut roles: Vec<&RoleInfo> = role_ids
            .iter()
            .filter_map(|r| self.roles.get(r))
            .filter(|r| r.id != self.id)
            .collect();
        roles.sort_by_key(|r| std::cmp::Reverse(r.position));
        roles
    }

    pub fn role_color_for(&self, role_ids: &[String]) -> Option<[u8; 3]> {
        role_ids
            .iter()
            .filter_map(|rid| self.roles.get(rid))
            .filter(|r| r.color != 0)
            .max_by_key(|r| r.position)
            .and_then(|r| r.rgb())
    }

    pub fn initials(&self) -> String {
        let out: String = self
            .name
            .split_whitespace()
            .filter_map(|w| w.chars().next())
            .take(3)
            .collect();
        if out.is_empty() {
            "?".to_string()
        } else {
            out
        }
    }
}

#[derive(Debug, Clone)]
pub struct Attachment {
    pub id: String,
    pub filename: String,
    pub url: String,
    pub proxy_url: String,
    pub content_type: Option<String>,
    pub size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct EmbedField {
    pub name: String,
    pub value: String,
    pub inline: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Embed {
    pub title: Option<String>,
    pub url: Option<String>,
    pub description: Option<String>,
    pub color: Option<u32>,
    pub author_name: Option<String>,
    pub author_icon: Option<String>,
    pub image_url: Option<String>,
    pub image_size: Option<(u32, u32)>,
    pub thumbnail_url: Option<String>,
    pub video_url: Option<String>,
    pub footer_text: Option<String>,
    pub timestamp: Option<String>,
    pub fields: Vec<EmbedField>,
    pub kind: String, // "rich", "image", "gifv", "video", "link", etc.
    pub provider_name: Option<String>,
    pub author_url: Option<String>,
    pub footer_icon: Option<String>,
    pub thumbnail_size: Option<(u32, u32)>,
}

#[derive(Debug, Clone)]
pub struct Sticker {
    pub id: String,
    pub name: String,
    /// 1 PNG, 2 APNG, 3 Lottie, 4 GIF.
    pub format: u32,
}

impl Sticker {
    pub fn url(&self) -> Option<String> {
        match self.format {
            3 => None,
            4 => Some(format!(
                "https://media.discordapp.net/stickers/{}.gif?size=160",
                self.id
            )),
            _ => Some(format!(
                "https://media.discordapp.net/stickers/{}.png?size=160",
                self.id
            )),
        }
    }
}

/// A forwarded message's snapshot.
#[derive(Debug, Clone)]
pub struct Forwarded {
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<Embed>,
    pub timestamp: String,
}

#[derive(Debug, Clone)]
pub struct PollAnswer {
    pub id: u64,
    pub text: String,
    pub emoji: Option<String>,
    pub count: u32,
    pub me: bool,
}

#[derive(Debug, Clone)]
pub struct Poll {
    pub question: String,
    pub answers: Vec<PollAnswer>,
    pub expiry: Option<String>,
    pub finalized: bool,
    pub multiselect: bool,
}

/// A message component button (link buttons open their URL).
#[derive(Debug, Clone)]
pub struct ButtonComp {
    pub label: String,
    pub emoji: Option<String>,
    pub url: Option<String>,
    pub style: u32,
    pub disabled: bool,
}

#[derive(Debug, Clone)]
pub struct Reaction {
    pub emoji_id: Option<String>,
    pub emoji_name: String,
    pub animated: bool,
    pub count: u32,
    pub me: bool,
}

impl Reaction {
    /// API path key: `name:id` for custom emoji, or unicode name for standard emoji.
    pub fn api_key(&self) -> String {
        match &self.emoji_id {
            Some(id) if !id.is_empty() => format!("{}:{id}", self.emoji_name),
            _ => self.emoji_name.clone(),
        }
    }

    pub fn custom_url(&self) -> Option<String> {
        self.emoji_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| emoji_url(id, 48))
    }
}

#[derive(Debug, Clone)]
pub struct ReplyRef {
    pub message_id: String,
    pub author_name: String,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct EditRevision {
    pub timestamp: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct Msg {
    pub id: String,
    pub channel_id: String,
    pub guild_id: Option<String>,
    pub author_id: String,
    pub author: String,
    pub author_color: Option<[u8; 3]>,
    pub avatar: Option<String>,              // 64px CDN URL
    pub avatar_hires: Option<String>,        // 1024px CDN URL (Copy Avatar)
    pub server_avatar: Option<String>,       // 64px per-guild avatar URL
    pub server_avatar_hires: Option<String>, // 1024px per-guild avatar URL (Copy Server Avatar)
    pub timestamp: String,                   // ISO8601
    pub edited_timestamp: Option<String>,
    pub content: String,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<Embed>,
    pub reactions: Vec<Reaction>,
    pub reply_to: Option<ReplyRef>,
    pub pinned: bool,
    pub mentions_me: bool,
    pub deleted: bool,
    pub ghost_ping: bool,
    pub edited: bool,
    pub edit_history: Vec<EditRevision>,
    /// Discord message type (0 default, 19 reply, 7 join, 8 boost, 6 pin, ...).
    pub kind: u32,
    pub bot: bool,
    pub stickers: Vec<Sticker>,
    pub forwarded: Option<Forwarded>,
    pub poll: Option<Poll>,
    pub buttons: Vec<ButtonComp>,
    /// "used /command" for slash command replies: (user name, command name).
    pub interaction: Option<(String, String)>,
}

impl Msg {
    /// System message text in Discord's wording, or None for normal messages.
    pub fn system_text(&self) -> Option<String> {
        let a = &self.author;
        Some(match self.kind {
            1 => format!("{a} added someone to the group."),
            2 => format!("{a} removed someone from the group."),
            3 => format!("{a} started a call."),
            4 => format!("{a} changed the channel name: {}", self.content),
            5 => format!("{a} changed the channel icon."),
            6 => format!("{a} pinned a message to this channel."),
            7 => format!("{a} joined the server."),
            8 => format!("{a} just boosted the server!"),
            9..=11 => format!("{a} just boosted the server! The server reached a new level."),
            12 => format!("{a} added a channel to follow here."),
            18 => format!("{a} started a thread: {}", self.content),
            21 => "Thread starter message".to_string(),
            24 => "AutoMod blocked a message.".to_string(),
            46 => format!("{a}'s poll has closed."),
            _ => return None,
        })
    }
}

impl Msg {
    /// Preferred display avatar (server avatar first, else global avatar).
    pub fn display_avatar(&self) -> Option<&str> {
        self.server_avatar.as_deref().or(self.avatar.as_deref())
    }
}

#[derive(Debug, Clone)]
pub struct GhostPingEntry {
    pub msg_id: String,
    pub channel_id: String,
    pub guild_id: Option<String>,
    pub author: String,
    pub content: String,
    pub timestamp: String,
}

#[derive(Debug, Clone)]
pub struct TypingEntry {
    pub user_id: String,
    pub username: String,
    pub expires_at: Instant,
}

pub enum ImgState {
    Ready(egui::ColorImage),
    /// Animated GIF/WebP: frames with per-frame delay in milliseconds.
    Animated(std::sync::Arc<Vec<(egui::ColorImage, u32)>>),
    Failed,
}

#[derive(Clone)]
pub struct PendingUpload {
    pub filename: String,
    pub bytes: Vec<u8>,
    pub mime: String,
    pub preview: Option<egui::ColorImage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub snipe_enabled: bool,
    pub ghost_ping_enabled: bool,
    pub hover_prefetch: bool,
    pub show_guilds: bool,
    pub show_channels: bool,
    pub show_members: bool,
    pub compact_mode: bool,
    pub ui_scale: f32,
    pub collapsed_categories: HashSet<String>,
    pub collapsed_folders: HashSet<String>,
    pub last_guild: Option<String>,
    pub last_channel: Option<String>,
    pub voice_input_device: Option<String>,
    pub voice_output_device: Option<String>,
    pub voice_input_gain: f32,
    pub voice_output_volume: f32,
    pub voice_vad_threshold: f32,
    pub voice_user_volumes: HashMap<String, f32>,
    pub voice_user_muted: HashSet<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            snipe_enabled: true,
            ghost_ping_enabled: true,
            hover_prefetch: true,
            show_guilds: true,
            show_channels: true,
            show_members: false,
            compact_mode: false,
            ui_scale: 1.15,
            collapsed_categories: HashSet::new(),
            collapsed_folders: HashSet::new(),
            last_guild: None,
            last_channel: None,
            voice_input_device: None,
            voice_output_device: None,
            voice_input_gain: 1.0,
            voice_output_volume: 1.0,
            voice_vad_threshold: 0.015,
            voice_user_volumes: HashMap::new(),
            voice_user_muted: HashSet::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VoiceMemberState {
    pub user_id: String,
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub session_id: String,
    pub self_mute: bool,
    pub self_deaf: bool,
    pub mute: bool,
    pub deaf: bool,
    pub suppress: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum VoiceConnectionStatus {
    #[default]
    Disconnected,
    Signaling,
    Connecting,
    Connected,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct VoiceServerInfo {
    pub guild_id: String,
    pub channel_id: String,
    pub endpoint: String,
    pub token: String,
    pub session_id: String,
    pub user_id: String,
}

#[derive(Default)]
pub struct VoiceState {
    /// Connected participants grouped by voice `channel_id`.
    pub members: HashMap<String, Vec<VoiceMemberState>>,
    pub connected_guild_id: Option<String>,
    pub connected_channel_id: Option<String>,
    pub connected_channel_name: Option<String>,
    pub status: VoiceConnectionStatus,
    pub self_mute: bool,
    pub self_deaf: bool,
    pub input_level: f32,
    pub speaking_users: HashMap<String, Instant>,
    pub dave_active: bool,
    pub dave_privacy_code: Option<String>,
    pub ping_ms: Option<u32>,
    pub input_devices: Vec<String>,
    pub output_devices: Vec<String>,
    pub pending_session_id: Option<String>,
    pub pending_server_token: Option<(String, String, String)>, // (guild_id, endpoint, token)
    pub pending_connect: Option<VoiceServerInfo>,
    pub pending_disconnect: bool,
}

impl VoiceState {
    pub fn is_speaking(&self, user_id: &str) -> bool {
        self.speaking_users
            .get(user_id)
            .is_some_and(|t| t.elapsed().as_millis() < 450)
    }

    pub fn try_build_connect(&mut self, me_user_id: &str) -> Option<VoiceServerInfo> {
        let session_id = self.pending_session_id.clone()?;
        let channel_id = self.connected_channel_id.clone()?;
        let (guild_id, endpoint, token) = self.pending_server_token.clone()?;
        if self.connected_guild_id.as_deref() != Some(guild_id.as_str()) {
            return None;
        }
        Some(VoiceServerInfo {
            guild_id,
            channel_id,
            endpoint,
            token,
            session_id,
            user_id: me_user_id.to_string(),
        })
    }
}

/// Read-only resolution context passed to the markdown renderer for mentions.
pub struct ResolveCtx<'a> {
    pub users: &'a HashMap<String, String>, // user_id -> display_name
    pub channels: &'a HashMap<String, String>, // channel_id -> name
    pub roles: &'a HashMap<String, (String, Option<[u8; 3]>)>, // role_id -> (name, rgb)
    pub me_id: Option<&'a str>,
}

impl<'a> ResolveCtx<'a> {
    pub fn empty() -> Self {
        static EMPTY_STR: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
        static EMPTY_ROLES: std::sync::OnceLock<HashMap<String, (String, Option<[u8; 3]>)>> =
            std::sync::OnceLock::new();
        Self {
            users: EMPTY_STR.get_or_init(HashMap::new),
            channels: EMPTY_STR.get_or_init(HashMap::new),
            roles: EMPTY_ROLES.get_or_init(HashMap::new),
            me_id: None,
        }
    }
}

#[derive(Default)]
pub struct State {
    pub status: String,
    pub connected: bool,
    pub me: Option<UserInfo>,
    pub my_status: PresenceStatus,
    pub active_channel: Option<String>,
    pub guilds: Vec<Guild>,
    pub guild_folders: Vec<GuildFolder>,
    pub dms: Vec<Chan>,
    pub users: HashMap<String, UserInfo>,
    pub presences: HashMap<String, PresenceStatus>,
    pub messages: HashMap<String, Vec<Msg>>,
    pub pins: HashMap<String, Vec<Msg>>,
    pub loading_older: HashSet<String>,
    pub no_more_history: HashSet<String>,
    pub own_deletes: HashSet<String>,
    pub ghost_pings: Vec<GhostPingEntry>,
    pub typing: HashMap<String, Vec<TypingEntry>>,
    pub images: HashMap<String, ImgState>,
    pub toast: Option<(String, Instant)>,
    pub settings: Settings,
    pub voice: VoiceState,
    pub favorite_gifs: Vec<FavoriteGif>,
    pub frecency_proto_raw: Option<Vec<u8>>,
    pub frecency_loaded: bool,
    pub gif_results: Vec<GifSearchItem>,
    pub gif_loading: bool,
    pub forums: HashMap<String, ForumState>,
    /// Custom status / activity line per user ("Playing X").
    pub activities: HashMap<String, String>,
}

impl State {
    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    pub fn active_toast(&self) -> Option<&str> {
        self.toast.as_ref().and_then(|(msg, at)| {
            if at.elapsed().as_secs() < 4 {
                Some(msg.as_str())
            } else {
                None
            }
        })
    }

    pub fn channel_name(&self, channel_id: &str) -> Option<String> {
        if let Some(dm) = self.dms.iter().find(|c| c.id == channel_id) {
            return Some(dm.name.clone());
        }
        for g in &self.guilds {
            for sec in &g.sections {
                if let Some(c) = sec.channels.iter().find(|c| c.id == channel_id) {
                    return Some(c.name.clone());
                }
            }
        }
        None
    }
}

pub enum GwCmd {
    UpdateVoiceState {
        guild_id: Option<String>,
        channel_id: Option<String>,
        self_mute: bool,
        self_deaf: bool,
    },
    UpdatePresence {
        status: String,
    },
    /// Op 8: search a guild's members by name prefix (for @mention autocomplete).
    SearchMembers {
        guild_id: String,
        query: String,
    },
    /// Op 14: subscribe to a guild channel's member list, typing and threads.
    SubscribeGuild {
        guild_id: String,
        channel_id: String,
    },
}

pub enum VoiceCmd {
    Connect(VoiceServerInfo),
    Disconnect,
    SetMute(bool),
    SetDeaf(bool),
    SetAudioConfig {
        input_device: Option<String>,
        output_device: Option<String>,
        input_gain: f32,
        output_volume: f32,
        vad_threshold: f32,
    },
    SetUserVolume {
        user_id: String,
        volume: f32,
    },
    SetUserLocalMute {
        user_id: String,
        muted: bool,
    },
    RefreshDevices,
}

pub enum Cmd {
    /// Mute these guilds on the account (auto-mute every server).
    MuteGuilds(Vec<String>),
    Load(String),
    LoadBefore(String, String),
    LoadPins(String),
    Send {
        channel_id: String,
        content: String,
        reply_to: Option<String>,
        uploads: Vec<PendingUpload>,
    },
    Edit {
        channel_id: String,
        message_id: String,
        content: String,
    },
    Delete {
        channel_id: String,
        message_id: String,
    },
    CloseDm(String),
    ToggleReaction {
        channel_id: String,
        message_id: String,
        emoji: String,
        add: bool,
    },
    Ack {
        channel_id: String,
        message_id: String,
    },
    TriggerTyping(String),
    Image(String),
    RetryImage(String),
    CopyImageUrl {
        url: String,
        label: String,
    },
    FetchFrecency,
    SaveFrecency {
        favorites: Vec<FavoriteGif>,
        raw_proto: Option<Vec<u8>>,
    },
    SearchGifs(String),
    TrendingGifs,
    BackfillGuildIcons,
    /// Fetch active posts of a forum/media channel.
    LoadForum(String),
    /// Sync the server rail order/folders to the account (settings-proto/1 field 14).
    SaveGuildFolders(Vec<GuildFolder>),
}

// --- CDN & link helpers ---

pub fn avatar_url_sized(user_id: &str, hash: Option<&str>, size: u32) -> Option<String> {
    if user_id.is_empty() {
        return None;
    }
    hash.filter(|h| !h.is_empty())
        .map(|h| format!("https://cdn.discordapp.com/avatars/{user_id}/{h}.png?size={size}"))
}

pub fn server_avatar_url_sized(
    guild_id: &str,
    user_id: &str,
    hash: Option<&str>,
    size: u32,
) -> Option<String> {
    if guild_id.is_empty() || user_id.is_empty() {
        return None;
    }
    hash.filter(|h| !h.is_empty()).map(|h| {
        format!(
            "https://cdn.discordapp.com/guilds/{guild_id}/users/{user_id}/avatars/{h}.png?size={size}"
        )
    })
}

pub fn guild_icon_url(guild_id: &str, hash: Option<&str>, size: u32) -> Option<String> {
    if guild_id.is_empty() {
        return None;
    }
    hash.filter(|h| !h.is_empty())
        .map(|h| format!("https://cdn.discordapp.com/icons/{guild_id}/{h}.png?size={size}"))
}

pub fn emoji_url(emoji_id: &str, size: u32) -> String {
    format!("https://cdn.discordapp.com/emojis/{emoji_id}.png?size={size}")
}

pub fn message_link(guild_id: Option<&str>, channel_id: &str, msg_id: &str) -> String {
    let g = guild_id.unwrap_or("@me");
    format!("https://discord.com/channels/{g}/{channel_id}/{msg_id}")
}
