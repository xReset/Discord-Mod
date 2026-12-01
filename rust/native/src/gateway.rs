//! Discord Gateway v9 client (resume, heartbeat ACK, backoff) and event dispatch.

use crate::model::*;
use eframe::egui;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};

fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}

fn optional(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::to_owned)
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn user(v: &Value) -> UserInfo {
    UserInfo {
        id: text(v, "id"),
        username: text(v, "username"),
        global_name: optional(v, "global_name"),
        avatar_hash: optional(v, "avatar"),
        bot: v["bot"].as_bool().unwrap_or(false),
        decoration: optional(&v["avatar_decoration_data"], "asset"),
        server_tag: server_tag(v),
    }
}

fn server_tag(v: &Value) -> Option<(String, Option<String>)> {
    let pg = v
        .get("primary_guild")
        .or(v.get("clan"))
        .filter(|p| p.is_object())?;
    if pg["identity_enabled"].as_bool() == Some(false) {
        return None;
    }
    let tag = optional(pg, "tag")?;
    let badge = optional(pg, "badge")
        .zip(optional(pg, "identity_guild_id"))
        .map(|(b, g)| format!("https://cdn.discordapp.com/guild-tag-badges/{g}/{b}.png?size=32"));
    Some((tag, badge))
}

fn cache_user(st: &mut State, v: &Value) {
    let id = text(v, "id");
    if id.is_empty() {
        return;
    }
    if let Some(old) = st.users.get_mut(&id) {
        if v.get("username").is_some() {
            old.username = text(v, "username");
        }
        if v.get("global_name").is_some() {
            old.global_name = optional(v, "global_name");
        }
        if v.get("avatar").is_some() {
            old.avatar_hash = optional(v, "avatar");
        }
        if let Some(bot) = v["bot"].as_bool() {
            old.bot = bot;
        }
        if v.get("avatar_decoration_data").is_some() {
            old.decoration = optional(&v["avatar_decoration_data"], "asset");
        }
        if v.get("primary_guild").is_some() || v.get("clan").is_some() {
            old.server_tag = server_tag(v);
        }
    } else {
        st.users.insert(id, user(v));
    }
}

fn member(v: &Value) -> MemberInfo {
    MemberInfo {
        user_id: optional(v, "user_id").unwrap_or_else(|| text(&v["user"], "id")),
        nick: optional(v, "nick"),
        guild_avatar_hash: optional(v, "avatar"),
        role_ids: array(&v["roles"])
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        premium_since: optional(v, "premium_since"),
        joined_at: optional(v, "joined_at"),
    }
}

/// Store a GET /users/{id}/profile response: badges, bio, banner, boost/Nitro dates, and the member.
pub fn apply_profile(st: &mut State, uid: &str, gid: Option<&str>, v: &Value) {
    cache_user(st, &v["user"]);
    let gp = &v["guild_member_profile"];
    let up = &v["user_profile"];
    let pick = |k: &str| {
        optional(gp, k)
            .filter(|s| !s.is_empty())
            .or_else(|| optional(up, k))
    };
    let banner = match (gid, optional(gp, "banner")) {
        (Some(g), Some(b)) => Some(format!(
            "https://cdn.discordapp.com/guilds/{g}/users/{uid}/banners/{b}.png?size=600"
        )),
        _ => optional(up, "banner")
            .or_else(|| optional(&v["user"], "banner"))
            .map(|b| format!("https://cdn.discordapp.com/banners/{uid}/{b}.png?size=600")),
    };
    let info = ProfileInfo {
        bio: pick("bio").unwrap_or_default(),
        pronouns: pick("pronouns").unwrap_or_default(),
        banner_url: banner,
        accent_color: up["accent_color"]
            .as_u64()
            .or(v["user"]["accent_color"].as_u64())
            .map(|c| c as u32),
        badges: array(&v["badges"])
            .iter()
            .filter_map(|b| {
                Some((
                    text(b, "description"),
                    format!(
                        "https://cdn.discordapp.com/badge-icons/{}.png",
                        b["icon"].as_str()?
                    ),
                ))
            })
            .collect(),
        premium_since: optional(v, "premium_since"),
        premium_guild_since: optional(v, "premium_guild_since"),
        created_at: None,
        loading: false,
    };
    st.profiles.insert(uid.to_owned(), info);
    if let (Some(g), true) = (gid, v["guild_member"].is_object()) {
        let mut m = member(&v["guild_member"]);
        if m.user_id.is_empty() {
            m.user_id = uid.to_owned();
        }
        if let Some(guild) = st.guilds.iter_mut().find(|x| x.id == g) {
            guild.members.insert(uid.to_owned(), m);
        }
    }
}

fn role_color(r: &Value) -> u32 {
    r["colors"]["primary_color"]
        .as_u64()
        .filter(|c| *c != 0)
        .or(r["color"].as_u64())
        .unwrap_or(0) as u32
}

fn reaction(v: &Value) -> Reaction {
    Reaction {
        emoji_id: optional(&v["emoji"], "id"),
        emoji_name: text(&v["emoji"], "name"),
        animated: v["emoji"]["animated"].as_bool().unwrap_or(false),
        count: v["count"].as_u64().unwrap_or(0) as u32,
        me: v["me"].as_bool().unwrap_or(false),
    }
}

/// Parse a message, resolving cached guild members and users where available.
pub fn parse_msg(v: &Value, st: &State) -> Msg {
    let author_id = text(&v["author"], "id");
    let channel_id = text(v, "channel_id");
    let guild_id = optional(v, "guild_id").or_else(|| {
        st.guilds
            .iter()
            .find(|g| {
                g.sections
                    .iter()
                    .any(|s| s.channels.iter().any(|c| c.id == channel_id))
            })
            .map(|g| g.id.clone())
    });
    let guild = guild_id
        .as_ref()
        .and_then(|id| st.guilds.iter().find(|g| &g.id == id));
    let cached_member = guild.and_then(|g| g.members.get(&author_id));
    let inline_member = v.get("member").filter(|m| m.is_object()).map(member);
    let nick = if v["member"].get("nick").is_some() {
        inline_member.as_ref().and_then(|m| m.nick.as_deref())
    } else {
        cached_member.and_then(|m| m.nick.as_deref())
    };
    let cached_user = st.users.get(&author_id);
    let author = nick
        .or(v["author"]["global_name"].as_str())
        .or(v["author"]["username"].as_str())
        .or_else(|| cached_user.map(UserInfo::display_name))
        .unwrap_or("?")
        .to_owned();
    let hash = if v["author"].get("avatar").is_some() {
        v["author"]["avatar"].as_str()
    } else {
        cached_user.and_then(|u| u.avatar_hash.as_deref())
    };
    let guild_hash = if v["member"].get("avatar").is_some() {
        inline_member
            .as_ref()
            .and_then(|m| m.guild_avatar_hash.as_deref())
    } else {
        cached_member.and_then(|m| m.guild_avatar_hash.as_deref())
    };
    let roles = if v["member"]["roles"].is_array() {
        inline_member.as_ref()
    } else {
        cached_member
    };
    let content = text(v, "content");
    let mentions_me = st.me.as_ref().is_some_and(|me| {
        array(&v["mentions"])
            .iter()
            .any(|u| u["id"].as_str() == Some(&me.id))
    }) || v["mention_everyone"].as_bool().unwrap_or(false)
        || content.contains("@everyone")
        || content.contains("@here");
    Msg {
        id: text(v, "id"),
        channel_id,
        guild_id: guild_id.clone(),
        author_id: author_id.clone(),
        author,
        author_color: guild.and_then(|g| roles.and_then(|m| g.role_color_for(&m.role_ids))),
        avatar: avatar_url_sized(&author_id, hash, 64),
        avatar_hires: avatar_url_sized(&author_id, hash, 1024),
        server_avatar: guild_id
            .as_deref()
            .and_then(|g| server_avatar_url_sized(g, &author_id, guild_hash, 64)),
        server_avatar_hires: guild_id
            .as_deref()
            .and_then(|g| server_avatar_url_sized(g, &author_id, guild_hash, 1024)),
        timestamp: text(v, "timestamp"),
        edited_timestamp: optional(v, "edited_timestamp"),
        content,
        attachments: array(&v["attachments"])
            .iter()
            .map(|a| Attachment {
                id: text(a, "id"),
                filename: text(a, "filename"),
                url: text(a, "url"),
                proxy_url: text(a, "proxy_url"),
                content_type: optional(a, "content_type"),
                size: a["size"].as_u64().unwrap_or(0),
                width: a["width"].as_u64().map(|n| n as u32),
                height: a["height"].as_u64().map(|n| n as u32),
            })
            .collect(),
        embeds: array(&v["embeds"])
            .iter()
            .map(|e| Embed {
                title: optional(e, "title"),
                url: optional(e, "url"),
                description: optional(e, "description"),
                color: e["color"].as_u64().map(|n| n as u32),
                author_name: optional(&e["author"], "name"),
                author_icon: optional(&e["author"], "icon_url"),
                image_url: optional(&e["image"], "url"),
                image_size: e["image"]["width"]
                    .as_u64()
                    .zip(e["image"]["height"].as_u64())
                    .map(|(w, h)| (w as u32, h as u32)),
                thumbnail_url: optional(&e["thumbnail"], "url"),
                video_url: optional(&e["video"], "url"),
                footer_text: optional(&e["footer"], "text"),
                timestamp: optional(e, "timestamp"),
                kind: text(e, "type"),
                provider_name: optional(&e["provider"], "name"),
                author_url: optional(&e["author"], "url"),
                footer_icon: optional(&e["footer"], "icon_url"),
                thumbnail_size: e["thumbnail"]["width"]
                    .as_u64()
                    .zip(e["thumbnail"]["height"].as_u64())
                    .map(|(w, h)| (w as u32, h as u32)),
                fields: array(&e["fields"])
                    .iter()
                    .map(|f| EmbedField {
                        name: text(f, "name"),
                        value: text(f, "value"),
                        inline: f["inline"].as_bool().unwrap_or(false),
                    })
                    .collect(),
            })
            .collect(),
        reactions: array(&v["reactions"]).iter().map(reaction).collect(),
        reply_to: v
            .get("referenced_message")
            .filter(|r| r.is_object())
            .map(|r| {
                let reply_author = &r["author"];
                ReplyRef {
                    message_id: text(r, "id"),
                    author_name: reply_author["global_name"]
                        .as_str()
                        .or(reply_author["username"].as_str())
                        .unwrap_or("?")
                        .to_owned(),
                    snippet: text(r, "content"),
                }
            }),
        pinned: v["pinned"].as_bool().unwrap_or(false),
        mentions_me,
        deleted: false,
        ghost_ping: false,
        edited: v["edited_timestamp"].is_string(),
        edit_history: Vec::new(),
        kind: v["type"].as_u64().unwrap_or(0) as u32,
        bot: v["author"]["bot"].as_bool().unwrap_or(false)
            || v.get("webhook_id").is_some_and(|w| !w.is_null()),
        stickers: array(&v["sticker_items"])
            .iter()
            .map(|s| Sticker {
                id: text(s, "id"),
                name: text(s, "name"),
                format: s["format_type"].as_u64().unwrap_or(1) as u32,
            })
            .collect(),
        forwarded: array(&v["message_snapshots"]).first().map(|snap| {
            let inner = &snap["message"];
            let parsed = parse_msg(inner, st);
            Forwarded {
                content: parsed.content,
                attachments: parsed.attachments,
                embeds: parsed.embeds,
                timestamp: parsed.timestamp,
            }
        }),
        poll: v.get("poll").filter(|p| p.is_object()).map(|p| {
            let counts = array(&p["results"]["answer_counts"]);
            Poll {
                question: text(&p["question"], "text"),
                answers: array(&p["answers"])
                    .iter()
                    .map(|a| {
                        let id = a["answer_id"].as_u64().unwrap_or(0);
                        let c = counts.iter().find(|c| c["id"].as_u64() == Some(id));
                        PollAnswer {
                            id,
                            text: text(&a["poll_media"], "text"),
                            emoji: optional(&a["poll_media"]["emoji"], "name"),
                            count: c.and_then(|c| c["count"].as_u64()).unwrap_or(0) as u32,
                            me: c.and_then(|c| c["me_voted"].as_bool()).unwrap_or(false),
                        }
                    })
                    .collect(),
                expiry: optional(p, "expiry"),
                finalized: p["results"]["is_finalized"].as_bool().unwrap_or(false),
                multiselect: p["allow_multiselect"].as_bool().unwrap_or(false),
            }
        }),
        buttons: collect_buttons(&v["components"]),
        interaction: v
            .get("interaction_metadata")
            .or(v.get("interaction"))
            .filter(|i| i.is_object())
            .map(|i| {
                let u = &i["user"];
                (
                    u["global_name"]
                        .as_str()
                        .or(u["username"].as_str())
                        .unwrap_or("?")
                        .to_owned(),
                    text(i, "name"),
                )
            })
            .filter(|(_, name)| !name.is_empty()),
    }
}

/// Buttons from action rows (type 2), in display order; nested layouts are walked.
fn collect_buttons(v: &Value) -> Vec<ButtonComp> {
    let mut out = Vec::new();
    for c in array(v) {
        if c["type"] == 2 {
            out.push(ButtonComp {
                label: text(c, "label"),
                emoji: optional(&c["emoji"], "name"),
                url: optional(c, "url"),
                style: c["style"].as_u64().unwrap_or(2) as u32,
                disabled: c["disabled"].as_bool().unwrap_or(false),
            });
        } else if c.get("components").is_some() {
            out.extend(collect_buttons(&c["components"]));
        }
    }
    out
}

pub fn channel(v: &Value, guild_id: Option<&str>, st: &mut State) -> Option<Chan> {
    let kind = match v["type"].as_u64().unwrap_or(0) {
        0 => ChanKind::Text,
        1 => ChanKind::Dm,
        2 => ChanKind::Voice,
        13 => ChanKind::Stage,
        3 => ChanKind::GroupDm,
        5 => ChanKind::Announcement,
        10..=12 => ChanKind::Thread,
        15 => ChanKind::Forum,
        16 => ChanKind::Media,
        _ => return None,
    };
    for u in array(&v["recipients"]) {
        cache_user(st, u);
    }
    let recipient = array(&v["recipients"]).first().map(user).or_else(|| {
        array(&v["recipient_ids"])
            .first()
            .and_then(Value::as_str)
            .and_then(|id| st.users.get(id))
            .cloned()
    });
    Some(Chan {
        id: text(v, "id"),
        guild_id: optional(v, "guild_id").or_else(|| guild_id.map(str::to_owned)),
        name: optional(v, "name")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                recipient
                    .as_ref()
                    .map(|u| u.display_name().to_owned())
                    .unwrap_or_else(|| "Unknown".into())
            }),
        topic: optional(v, "topic"),
        kind,
        icon: recipient.as_ref().and_then(|u| u.avatar_url(64)),
        icon_hires: recipient.as_ref().and_then(|u| u.avatar_url(1024)),
        recipient_id: recipient.map(|u| u.id),
        last_message_id: optional(v, "last_message_id"),
        unread: false,
        mention_count: 0,
        nsfw: v["nsfw"].as_bool().unwrap_or(false),
        rate_limit_per_user: v["rate_limit_per_user"].as_u64().unwrap_or(0) as u32,
        parent_id: optional(v, "parent_id"),
        message_count: v["message_count"].as_u64().unwrap_or(0) as u32,
        archived: v["thread_metadata"]["archived"].as_bool().unwrap_or(false),
    })
}

fn build_guild(v: &Value, st: &mut State) -> Guild {
    // READY can nest guild metadata under `properties`.
    let props = v.get("properties").unwrap_or(v);
    let id = text(v, "id");
    let mut g = Guild {
        id: id.clone(),
        name: text(props, "name"),
        icon: guild_icon_url(
            &id,
            props["icon"]
                .as_str()
                .or_else(|| v["icon"].as_str())
                .or_else(|| props["icon_hash"].as_str()),
            64,
        ),
        sections: vec![Section {
            id: None,
            name: None,
            channels: Vec::new(),
        }],
        roles: HashMap::new(),
        members: HashMap::new(),
        emojis: array(&v["emojis"])
            .iter()
            .filter(|e| e["unavailable"].as_bool() != Some(true))
            .filter_map(|e| {
                let id = text(e, "id");
                let name = text(e, "name");
                if id.is_empty() || name.is_empty() {
                    return None;
                }
                Some(GuildEmoji {
                    id,
                    name,
                    animated: e["animated"].as_bool().unwrap_or(false),
                })
            })
            .collect(),
        unread: false,
        mention_count: 0,
        member_list: Vec::new(),
        online_count: 0,
        member_count: v["member_count"]
            .as_u64()
            .or(props["member_count"].as_u64())
            .unwrap_or(0) as u32,
        owner_id: optional(props, "owner_id").or_else(|| optional(v, "owner_id")),
    };
    for r in array(&v["roles"]) {
        let role = RoleInfo {
            id: text(r, "id"),
            name: text(r, "name"),
            color: role_color(r),
            position: r["position"].as_i64().unwrap_or(0),
            hoist: r["hoist"].as_bool().unwrap_or(false),
            icon: optional(r, "icon"),
            unicode_emoji: optional(r, "unicode_emoji"),
        };
        g.roles.insert(role.id.clone(), role);
    }
    for m in array(&v["members"]) {
        cache_user(st, &m["user"]);
        let m = member(m);
        g.members.insert(m.user_id.clone(), m);
    }
    let mut channels: Vec<_> = array(&v["channels"])
        .iter()
        .chain(array(&v["threads"]))
        .collect();
    channels.sort_by_key(|c| c["position"].as_i64().unwrap_or(0));
    for c in &channels {
        if c["type"] == 4 {
            g.sections.push(Section {
                id: optional(c, "id"),
                name: optional(c, "name"),
                channels: Vec::new(),
            });
        }
    }
    // Parents first so threads can attach under them.
    let (threads, normal): (Vec<_>, Vec<_>) = channels
        .into_iter()
        .partition(|c| matches!(c["type"].as_u64(), Some(10..=12)));
    for c in normal.into_iter().chain(threads) {
        if let Some(chan) = channel(c, Some(&id), st) {
            crate::model::place_channel(&mut g, chan);
        }
    }
    for p in array(&v["presences"]) {
        presence(st, p);
    }
    // Clear stale voice members for this guild before populating fresh voice_states.
    st.voice.members.retain(|_, list| {
        list.retain(|m| m.guild_id.as_deref() != Some(id.as_str()));
        !list.is_empty()
    });
    for vs in array(&v["voice_states"]) {
        apply_voice_state(st, vs, Some(&id), false);
    }
    g
}

fn apply_voice_state(
    st: &mut State,
    v: &Value,
    fallback_guild_id: Option<&str>,
    from_live_event: bool,
) {
    let user_id = text(v, "user_id");
    if user_id.is_empty() {
        return;
    }
    let guild_id = optional(v, "guild_id").or_else(|| fallback_guild_id.map(str::to_owned));
    if let Some(m_obj) = v.get("member").filter(|m| m.is_object()) {
        cache_user(st, &m_obj["user"]);
        if let Some(gid) = &guild_id {
            if let Some(g) = st.guilds.iter_mut().find(|g| &g.id == gid) {
                let info = member(m_obj);
                if !info.user_id.is_empty() {
                    g.members.entry(info.user_id.clone()).or_insert(info);
                }
            }
        }
    }
    let channel_id = optional(v, "channel_id").filter(|s| !s.is_empty());

    // Remove user from any prior voice channel in the same guild (or all channels if DM).
    st.voice.members.retain(|_, list| {
        list.retain(|m| !(m.user_id == user_id && (guild_id.is_none() || m.guild_id == guild_id)));
        !list.is_empty()
    });

    let self_mute = v["self_mute"].as_bool().unwrap_or(false);
    let self_deaf = v["self_deaf"].as_bool().unwrap_or(false);
    let self_stream = v["self_stream"].as_bool().unwrap_or(false);
    let self_video = v["self_video"].as_bool().unwrap_or(false);
    let mute = v["mute"].as_bool().unwrap_or(false);
    let deaf = v["deaf"].as_bool().unwrap_or(false);
    let suppress = v["suppress"].as_bool().unwrap_or(false);
    let session_id = text(v, "session_id");

    if let Some(ch_id) = &channel_id {
        let entry = VoiceMemberState {
            user_id: user_id.clone(),
            guild_id: guild_id.clone(),
            channel_id: ch_id.clone(),
            session_id: session_id.clone(),
            self_mute,
            self_deaf,
            self_stream,
            self_video,
            mute,
            deaf,
            suppress,
        };
        st.voice
            .members
            .entry(ch_id.clone())
            .or_default()
            .push(entry);
    }

    // Track our own live voice session state for Voice Gateway handoff.
    if from_live_event && st.me.as_ref().is_some_and(|me| me.id == user_id) {
        let me_id = user_id;
        match channel_id {
            None => {
                st.voice.connected_channel_id = None;
                st.voice.connected_guild_id = None;
                st.voice.connected_channel_name = None;
                st.voice.pending_session_id = None;
                st.voice.pending_server_token = None;
                st.voice.pending_connect = None;
                st.voice.pending_disconnect = true;
                st.voice.status = VoiceConnectionStatus::Disconnected;
                st.voice.dave_active = false;
                st.voice.dave_privacy_code = None;
                st.voice.ping_ms = None;
                if st.screenshare.active_stream_key.is_some()
                    || !matches!(st.screenshare.status, ScreenShareStatus::Idle)
                {
                    st.screenshare.pending_stop = true;
                }
            }
            Some(ch_id) => {
                let channel_changed =
                    st.voice.connected_channel_id.as_deref() != Some(ch_id.as_str());
                let session_changed = !session_id.is_empty()
                    && st.voice.pending_session_id.as_deref() != Some(session_id.as_str());
                let awaiting_connect = st.voice.status == VoiceConnectionStatus::Signaling;
                st.voice.connected_guild_id = guild_id;
                st.voice.connected_channel_id = Some(ch_id.clone());
                st.voice.connected_channel_name = st.channel_name(&ch_id);
                st.voice.self_mute = self_mute;
                st.voice.self_deaf = self_deaf;
                if !session_id.is_empty() {
                    st.voice.pending_session_id = Some(session_id);
                }
                if channel_changed || session_changed || awaiting_connect {
                    if channel_changed {
                        st.voice.status = VoiceConnectionStatus::Signaling;
                    }
                    if let Some(info) = st.voice.try_build_connect(&me_id) {
                        st.voice.pending_connect = Some(info);
                    }
                }
            }
        }
    }
}

fn presence(st: &mut State, v: &Value) {
    cache_user(st, &v["user"]);
    let id = optional(&v["user"], "id").or_else(|| optional(v, "user_id"));
    if let Some(id) = id {
        st.presences
            .insert(id.clone(), PresenceStatus::from_str(&text(v, "status")));
        if v.get("activities").is_some() {
            match activity_line(&v["activities"]) {
                Some(line) => st.activities.insert(id, line),
                None => st.activities.remove(&id),
            };
        }
    }
}

/// Discord's one-line activity: custom status text, else "Playing X" / "Listening to X" etc.
fn activity_line(acts: &Value) -> Option<String> {
    let acts = acts.as_array()?;
    if let Some(custom) = acts.iter().find(|a| a["type"] == 4) {
        let emoji = custom["emoji"]["name"]
            .as_str()
            .filter(|_| custom["emoji"]["id"].is_null());
        let state = custom["state"].as_str().unwrap_or("");
        let line = format!("{} {state}", emoji.unwrap_or("")).trim().to_owned();
        if !line.is_empty() {
            return Some(line);
        }
    }
    let a = acts.iter().find(|a| a["type"] != 4)?;
    let name = a["name"].as_str()?;
    Some(match a["type"].as_u64() {
        Some(1) => format!("Streaming {name}"),
        Some(2) => format!("Listening to {name}"),
        Some(3) => format!("Watching {name}"),
        Some(5) => format!("Competing in {name}"),
        _ => format!("Playing {name}"),
    })
}

/// Apply one GUILD_MEMBER_LIST_UPDATE item, caching members and presences it carries.
fn list_item(st: &mut State, gid: &str, item: &Value) -> Option<ListItem> {
    if let Some(g) = item.get("group") {
        return Some(ListItem::Group {
            id: text(g, "id"),
            count: g["count"].as_u64().unwrap_or(0) as u32,
        });
    }
    let m = item.get("member")?;
    cache_user(st, &m["user"]);
    let info = member(m);
    let uid = info.user_id.clone();
    if !m["presence"].is_null() {
        let mut p = m["presence"].clone();
        p["user"] = json!({"id": uid});
        presence(st, &p);
    }
    if let Some(g) = st.guilds.iter_mut().find(|g| g.id == gid) {
        g.members.insert(uid.clone(), info);
    }
    Some(ListItem::Member(uid))
}

fn member_list_update(st: &mut State, d: &Value) {
    let gid = text(d, "guild_id");
    let mut list = st
        .guilds
        .iter()
        .find(|g| g.id == gid)
        .map(|g| g.member_list.clone())
        .unwrap_or_default();
    for op in array(&d["ops"]) {
        match op["op"].as_str() {
            Some("SYNC") => {
                let start = op["range"][0].as_u64().unwrap_or(0) as usize;
                let items: Vec<ListItem> = array(&op["items"])
                    .iter()
                    .filter_map(|i| list_item(st, &gid, i))
                    .collect();
                if list.len() < start {
                    list.resize(start, ListItem::Member(String::new()));
                }
                let end = (start + items.len()).min(list.len());
                list.splice(start..end, items);
            }
            Some("INSERT") => {
                let i = op["index"].as_u64().unwrap_or(0) as usize;
                if let Some(item) = list_item(st, &gid, &op["item"]) {
                    list.insert(i.min(list.len()), item);
                }
            }
            Some("UPDATE") => {
                let i = op["index"].as_u64().unwrap_or(0) as usize;
                if let Some(item) = list_item(st, &gid, &op["item"]) {
                    if i < list.len() {
                        list[i] = item;
                    }
                }
            }
            Some("DELETE") => {
                let i = op["index"].as_u64().unwrap_or(0) as usize;
                if i < list.len() {
                    list.remove(i);
                }
            }
            Some("INVALIDATE") => {
                let start = op["range"][0].as_u64().unwrap_or(0) as usize;
                let end = (op["range"][1].as_u64().unwrap_or(0) as usize + 1).min(list.len());
                if start < end {
                    list.drain(start..end);
                }
            }
            _ => {}
        }
    }
    if let Some(g) = st.guilds.iter_mut().find(|g| g.id == gid) {
        // Group counts come with the event; keep headers current.
        for grp in array(&d["groups"]) {
            let id = text(grp, "id");
            let count = grp["count"].as_u64().unwrap_or(0) as u32;
            for item in &mut list {
                if let ListItem::Group { id: gi, count: c } = item {
                    if *gi == id {
                        *c = count;
                    }
                }
            }
        }
        list.retain(|i| !matches!(i, ListItem::Member(id) if id.is_empty()));
        if g.member_list.is_empty() && !list.is_empty() {
            crate::logger::info(
                "members",
                format!("member list for {}: {} rows", g.name, list.len()),
            );
        }
        g.member_list = list;
        if let Some(n) = d["online_count"].as_u64() {
            g.online_count = n as u32;
        }
        if let Some(n) = d["member_count"].as_u64() {
            g.member_count = n as u32;
        }
    }
}

fn sort_dms(st: &mut State) {
    st.dms.sort_by(|a, b| {
        let a = a.last_message_id.as_deref().unwrap_or("");
        let b = b.last_message_id.as_deref().unwrap_or("");
        b.len().cmp(&a.len()).then_with(|| b.cmp(a))
    });
}

fn guild_unreads(st: &mut State) {
    for g in &mut st.guilds {
        g.unread = g
            .sections
            .iter()
            .flat_map(|s| &s.channels)
            .any(|c| c.unread);
        g.mention_count = g
            .sections
            .iter()
            .flat_map(|s| &s.channels)
            .map(|c| c.mention_count)
            .sum();
    }
}

fn all_channels(st: &mut State) -> impl Iterator<Item = &mut Chan> {
    st.dms.iter_mut().chain(
        st.guilds
            .iter_mut()
            .flat_map(|g| g.sections.iter_mut().flat_map(|s| &mut s.channels)),
    )
}

fn update_message(old: &mut Msg, parsed: &Msg, d: &Value) {
    if d.get("content").is_some() && old.content != parsed.content {
        old.edit_history.push(EditRevision {
            timestamp: old
                .edited_timestamp
                .clone()
                .unwrap_or_else(|| old.timestamp.clone()),
            content: old.content.clone(),
        });
        if old.edit_history.len() > MAX_EDIT_HISTORY {
            old.edit_history.remove(0);
        }
        old.content = parsed.content.clone();
        old.edited = true;
        old.mentions_me = parsed.mentions_me;
    }
    if d.get("mentions").is_some() || d.get("mention_everyone").is_some() {
        old.mentions_me = parsed.mentions_me;
    }
    if d.get("edited_timestamp").is_some() {
        old.edited_timestamp = parsed.edited_timestamp.clone();
        old.edited |= parsed.edited;
    }
    if d.get("attachments").is_some() {
        old.attachments = parsed.attachments.clone();
    }
    if d.get("embeds").is_some() {
        old.embeds = parsed.embeds.clone();
    }
    if d.get("reactions").is_some() {
        old.reactions = parsed.reactions.clone();
    }
    if d.get("pinned").is_some() {
        old.pinned = parsed.pinned;
    }
}

fn delete_message(st: &mut State, channel_id: &str, id: &str) {
    let own = st.own_deletes.remove(id);
    let mut ghost = None;
    for cache in [&mut st.messages, &mut st.pins] {
        if let Some(messages) = cache.get_mut(channel_id) {
            if own || !st.settings.snipe_enabled {
                messages.retain(|m| m.id != id);
            } else if let Some(m) = messages.iter_mut().find(|m| m.id == id) {
                if !m.deleted && m.mentions_me && st.settings.ghost_ping_enabled {
                    m.ghost_ping = true;
                    ghost = Some(GhostPingEntry {
                        msg_id: m.id.clone(),
                        channel_id: m.channel_id.clone(),
                        guild_id: m.guild_id.clone(),
                        author: m.author.clone(),
                        content: m.content.clone(),
                        timestamp: m.timestamp.clone(),
                    });
                }
                m.deleted = true;
            }
        }
    }
    if let Some(ghost) = ghost {
        if !st.ghost_pings.iter().any(|g| g.msg_id == id) {
            st.ghost_pings.push(ghost);
        }
        if st.ghost_pings.len() > MAX_GHOST_PINGS {
            st.ghost_pings.remove(0);
        }
    }
}

/// Apply a Gateway dispatch event to the UI state.
pub fn handle_dispatch(st: &mut State, event: &str, d: &Value) {
    match event {
        "READY" => {
            st.me = Some(user(&d["user"]));
            st.users.clear();
            st.presences.clear();
            st.guilds.clear();
            st.dms.clear();
            st.voice.members.clear();
            cache_user(st, &d["user"]);
            for u in array(&d["users"]) {
                cache_user(st, u);
            }
            for g in array(&d["guilds"]) {
                let g = build_guild(g, st);
                st.guilds.push(g);
            }
            for (i, members) in array(&d["merged_members"]).iter().enumerate() {
                for m in array(members) {
                    cache_user(st, &m["user"]);
                    let m = member(m);
                    if let Some(g) = st.guilds.get_mut(i) {
                        g.members.insert(m.user_id.clone(), m);
                    }
                }
            }
            st.guild_folders = array(&d["user_settings"]["guild_folders"])
                .iter()
                .map(|f| GuildFolder {
                    id: optional(f, "id").or_else(|| f["id"].as_u64().map(|id| id.to_string())),
                    name: optional(f, "name"),
                    color: f["color"].as_u64().map(|color| color as u32),
                    guild_ids: array(&f["guild_ids"])
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                })
                .collect();
            let mut order: Vec<&str> = st
                .guild_folders
                .iter()
                .flat_map(|f| f.guild_ids.iter().map(String::as_str))
                .collect();
            if order.is_empty() {
                order = array(&d["user_settings"]["guild_positions"])
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
            }
            st.guilds.sort_by_key(|g| {
                order
                    .iter()
                    .position(|id| *id == g.id)
                    .unwrap_or(usize::MAX)
            });
            for c in array(&d["private_channels"]) {
                if let Some(c) = channel(c, None, st) {
                    st.dms.push(c);
                }
            }
            sort_dms(st);
            for p in array(&d["presences"]) {
                presence(st, p);
            }
            for p in array(&d["merged_presences"]["friends"]) {
                presence(st, p);
            }
            for group in array(&d["merged_presences"]["guilds"]) {
                for p in array(group) {
                    presence(st, p);
                }
            }
            let reads = d["read_state"].get("entries").unwrap_or(&d["read_state"]);
            for r in array(reads) {
                for c in all_channels(st).filter(|c| c.id == text(r, "id")) {
                    c.mention_count = r["mention_count"].as_u64().unwrap_or(0) as u32;
                    c.unread = c
                        .last_message_id
                        .as_deref()
                        .and_then(|s| s.parse::<u64>().ok())
                        .is_some_and(|last| {
                            r["last_message_id"]
                                .as_str()
                                .and_then(|s| s.parse::<u64>().ok())
                                .is_none_or(|read| last > read)
                        });
                }
            }
            guild_unreads(st);
            st.connected = true;
            st.status = "Connected".into();
        }
        "RESUMED" => {
            st.connected = true;
            st.status = "Connected".into();
        }
        "GUILD_CREATE" if !d["unavailable"].as_bool().unwrap_or(false) => {
            let g = build_guild(d, st);
            if let Some(old) = st.guilds.iter_mut().find(|old| old.id == g.id) {
                *old = g;
            } else {
                st.guilds.push(g);
            }
        }
        "GUILD_DELETE" if !d["unavailable"].as_bool().unwrap_or(false) => {
            st.guilds.retain(|g| g.id != text(d, "id"));
        }
        "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => {
            let id = text(d, "id");
            let guild_id = optional(d, "guild_id").or_else(|| {
                st.guilds
                    .iter()
                    .find(|g| {
                        g.sections.iter().any(|s| {
                            s.id.as_deref() == Some(&id) || s.channels.iter().any(|c| c.id == id)
                        })
                    })
                    .map(|g| g.id.clone())
            });
            if d["type"] == 4 {
                if let Some(g) = st
                    .guilds
                    .iter_mut()
                    .find(|g| Some(&g.id) == guild_id.as_ref())
                {
                    if let Some(s) = g.sections.iter_mut().find(|s| s.id.as_deref() == Some(&id)) {
                        s.name = optional(d, "name");
                    } else {
                        g.sections.push(Section {
                            id: Some(id),
                            name: optional(d, "name"),
                            channels: Vec::new(),
                        });
                    }
                }
            } else {
                let old = all_channels(st).find(|c| c.id == id).cloned();
                let mut c = if let Some(old) = old {
                    old
                } else if let Some(c) = channel(d, guild_id.as_deref(), st) {
                    c
                } else {
                    return;
                };
                if d.get("name").is_some() {
                    c.name = text(d, "name");
                }
                if d.get("topic").is_some() {
                    c.topic = optional(d, "topic");
                }
                if d.get("last_message_id").is_some() {
                    c.last_message_id = optional(d, "last_message_id");
                }
                if let Some(nsfw) = d["nsfw"].as_bool() {
                    c.nsfw = nsfw;
                }
                if let Some(r) = d["rate_limit_per_user"].as_u64() {
                    c.rate_limit_per_user = r as u32;
                }
                if d.get("parent_id").is_some() {
                    c.parent_id = optional(d, "parent_id");
                }
                if let Some(n) = d["message_count"].as_u64() {
                    c.message_count = n as u32;
                }
                if let Some(a) = d["thread_metadata"]["archived"].as_bool() {
                    c.archived = a;
                }
                if d.get("type").is_some() {
                    if let Some(new) = channel(d, guild_id.as_deref(), st) {
                        c.kind = new.kind;
                    }
                }
                if let Some(gid) = guild_id {
                    if let Some(g) = st.guilds.iter_mut().find(|g| g.id == gid) {
                        let previous = g
                            .sections
                            .iter()
                            .position(|s| s.channels.iter().any(|ch| ch.id == id))
                            .unwrap_or(0);
                        for s in &mut g.sections {
                            s.channels.retain(|ch| ch.id != id);
                        }
                        if d.get("parent_id").is_some() {
                            crate::model::place_channel(g, c);
                        } else if let Some(s) = g.sections.get_mut(previous) {
                            s.channels.push(c);
                        }
                    }
                } else {
                    st.dms.retain(|ch| ch.id != id);
                    st.dms.push(c);
                    sort_dms(st);
                }
            }
            guild_unreads(st);
        }
        "CHANNEL_DELETE" | "THREAD_DELETE" => {
            let id = text(d, "id");
            st.dms.retain(|c| c.id != id);
            for g in &mut st.guilds {
                let mut displaced = Vec::new();
                g.sections.retain_mut(|s| {
                    s.channels.retain(|c| c.id != id);
                    if s.id.as_deref() == Some(&id) {
                        displaced.append(&mut s.channels);
                        false
                    } else {
                        true
                    }
                });
                if let Some(s) = g.sections.iter_mut().find(|s| s.id.is_none()) {
                    s.channels.extend(displaced);
                }
            }
            st.typing.remove(&id);
            if st.active_channel.as_ref() == Some(&id) {
                st.active_channel = None;
            }
            guild_unreads(st);
        }
        "MESSAGE_CREATE" => {
            cache_user(st, &d["author"]);
            let m = parse_msg(d, st);
            let active = st.active_channel.as_ref() == Some(&m.channel_id);
            let own = st.me.as_ref().is_some_and(|me| me.id == m.author_id);
            let messages = st.messages.entry(m.channel_id.clone()).or_default();
            if messages.iter().any(|old| old.id == m.id) {
                return;
            }
            messages.push(m.clone());
            if messages.len() > MAX_MSGS {
                messages.remove(0);
            }
            if let Some(typing) = st.typing.get_mut(&m.channel_id) {
                typing.retain(|t| t.user_id != m.author_id);
            }
            for c in all_channels(st).filter(|c| c.id == m.channel_id) {
                c.last_message_id = Some(m.id.clone());
                if !active && !own {
                    c.unread = true;
                    c.mention_count += u32::from(m.mentions_me);
                }
            }
            sort_dms(st);
            guild_unreads(st);
        }
        "MESSAGE_UPDATE" => {
            let parsed = parse_msg(d, st);
            for cache in [&mut st.messages, &mut st.pins] {
                if let Some(messages) = cache.get_mut(&parsed.channel_id) {
                    if let Some(old) = messages.iter_mut().find(|m| m.id == parsed.id) {
                        update_message(old, &parsed, d);
                    }
                }
            }
        }
        "MESSAGE_DELETE" => delete_message(st, &text(d, "channel_id"), &text(d, "id")),
        "MESSAGE_DELETE_BULK" => {
            for id in array(&d["ids"]).iter().filter_map(Value::as_str) {
                delete_message(st, &text(d, "channel_id"), id);
            }
        }
        "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE" => {
            let add = event == "MESSAGE_REACTION_ADD";
            let me = st
                .me
                .as_ref()
                .is_some_and(|me| Some(me.id.as_str()) == d["user_id"].as_str());
            let r = reaction(d);
            for cache in [&mut st.messages, &mut st.pins] {
                if let Some(m) = cache
                    .get_mut(&text(d, "channel_id"))
                    .and_then(|ms| ms.iter_mut().find(|m| m.id == text(d, "message_id")))
                {
                    if let Some(old) = m
                        .reactions
                        .iter_mut()
                        .find(|old| old.api_key() == r.api_key())
                    {
                        old.count = if add {
                            old.count.saturating_add(1)
                        } else {
                            old.count.saturating_sub(1)
                        };
                        if me {
                            old.me = add;
                        }
                    } else if add {
                        m.reactions.push(Reaction {
                            count: 1,
                            me,
                            ..r.clone()
                        });
                    }
                    m.reactions.retain(|r| r.count > 0);
                }
            }
        }
        "TYPING_START" => {
            let uid = text(d, "user_id");
            if st.me.as_ref().is_some_and(|me| me.id == uid) {
                return;
            }
            cache_user(st, &d["member"]["user"]);
            let username = optional(&d["member"], "nick")
                .or_else(|| st.users.get(&uid).map(|u| u.display_name().to_owned()))
                .unwrap_or_else(|| uid.clone());
            let now = Instant::now();
            let entries = st.typing.entry(text(d, "channel_id")).or_default();
            entries.retain(|t| t.expires_at > now && t.user_id != uid);
            entries.push(TypingEntry {
                user_id: uid,
                username,
                expires_at: now + Duration::from_secs(8),
            });
        }
        "PRESENCE_UPDATE" => presence(st, d),
        "GUILD_MEMBER_LIST_UPDATE" => member_list_update(st, d),
        "THREAD_LIST_SYNC" => {
            let gid = text(d, "guild_id");
            for t in array(&d["threads"]) {
                if let Some(c) = channel(t, Some(&gid), st) {
                    if let Some(g) = st.guilds.iter_mut().find(|g| g.id == gid) {
                        if !g
                            .sections
                            .iter()
                            .any(|s| s.channels.iter().any(|x| x.id == c.id))
                        {
                            crate::model::place_channel(g, c);
                        }
                    }
                }
            }
        }
        "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
            let r = &d["role"];
            if let Some(g) = st.guilds.iter_mut().find(|g| g.id == text(d, "guild_id")) {
                let role = RoleInfo {
                    id: text(r, "id"),
                    name: text(r, "name"),
                    color: role_color(r),
                    position: r["position"].as_i64().unwrap_or(0),
                    hoist: r["hoist"].as_bool().unwrap_or(false),
                    icon: optional(r, "icon"),
                    unicode_emoji: optional(r, "unicode_emoji"),
                };
                g.roles.insert(role.id.clone(), role);
            }
        }
        "GUILD_ROLE_DELETE" => {
            if let Some(g) = st.guilds.iter_mut().find(|g| g.id == text(d, "guild_id")) {
                g.roles.remove(&text(d, "role_id"));
            }
        }
        "GUILD_MEMBERS_CHUNK" => {
            let gid = text(d, "guild_id");
            for v in d["members"].as_array().into_iter().flatten() {
                cache_user(st, &v["user"]);
                let mut m = member(v);
                if m.user_id.is_empty() {
                    m.user_id = text(&v["user"], "id");
                }
                if let Some(g) = st.guilds.iter_mut().find(|g| g.id == gid) {
                    g.members.insert(m.user_id.clone(), m);
                }
            }
        }
        "GUILD_MEMBER_ADD" | "GUILD_MEMBER_UPDATE" => {
            cache_user(st, &d["user"]);
            let m = member(d);
            if let Some(g) = st.guilds.iter_mut().find(|g| g.id == text(d, "guild_id")) {
                if let Some(old) = g.members.get_mut(&m.user_id) {
                    if d.get("nick").is_some() {
                        old.nick = m.nick;
                    }
                    if d.get("avatar").is_some() {
                        old.guild_avatar_hash = m.guild_avatar_hash;
                    }
                    if d.get("roles").is_some() {
                        old.role_ids = m.role_ids;
                    }
                } else {
                    g.members.insert(m.user_id.clone(), m);
                }
            }
        }
        "VOICE_STATE_UPDATE" => {
            apply_voice_state(st, d, None, true);
        }
        "VOICE_SERVER_UPDATE" => {
            let guild_id = text(d, "guild_id");
            let token = text(d, "token");
            let endpoint = text(d, "endpoint");
            if !guild_id.is_empty() && !token.is_empty() && !endpoint.is_empty() {
                st.voice.pending_server_token = Some((guild_id, endpoint, token));
                if let Some(me_id) = st.me.as_ref().map(|u| u.id.clone()) {
                    if let Some(info) = st.voice.try_build_connect(&me_id) {
                        st.voice.pending_connect = Some(info);
                    }
                }
            }
        }
        "STREAM_CREATE" => {
            let stream_key = text(d, "stream_key");
            let rtc_server_id = text(d, "rtc_server_id");
            let viewer_ids: Vec<String> = array(&d["viewer_ids"])
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let me_id = st.me.as_ref().map(|u| u.id.clone()).unwrap_or_default();
            let is_own = !me_id.is_empty() && stream_key.ends_with(&format!(":{me_id}"));
            if is_own {
                st.screenshare.pending_stream_key = Some(stream_key.clone());
                st.screenshare.pending_rtc_server_id = Some(rtc_server_id);
                st.screenshare.active_stream_key = Some(stream_key);
                st.screenshare.viewer_ids = viewer_ids;
                if let Some(info) = st.screenshare.try_build_broadcast_connect(&st.voice, &me_id) {
                    st.screenshare.pending_connect = Some(info);
                }
            } else if st.screenshare.watching_stream_key.as_deref() == Some(stream_key.as_str()) {
                st.screenshare.pending_watch_rtc_server_id = Some(rtc_server_id);
                if !me_id.is_empty() {
                    if let Some(info) = st.screenshare.try_build_watch_connect(&st.voice, &me_id) {
                        st.screenshare.pending_watch_connect = Some(info);
                    }
                }
            }
        }
        "STREAM_SERVER_UPDATE" => {
            let stream_key = text(d, "stream_key");
            let token = text(d, "token");
            let endpoint = text(d, "endpoint");
            if !stream_key.is_empty() && !token.is_empty() && !endpoint.is_empty() {
                let me_id = st.me.as_ref().map(|u| u.id.clone()).unwrap_or_default();
                let is_own = !me_id.is_empty() && stream_key.ends_with(&format!(":{me_id}"));
                if is_own {
                    st.screenshare.pending_stream_server = Some((stream_key, endpoint, token));
                    if let Some(info) = st.screenshare.try_build_broadcast_connect(&st.voice, &me_id) {
                        st.screenshare.pending_connect = Some(info);
                    }
                } else if st.screenshare.watching_stream_key.as_deref() == Some(stream_key.as_str()) {
                    st.screenshare.pending_watch_server = Some((stream_key, endpoint, token));
                    if !me_id.is_empty() {
                        if let Some(info) = st.screenshare.try_build_watch_connect(&st.voice, &me_id) {
                            st.screenshare.pending_watch_connect = Some(info);
                        }
                    }
                }
            }
        }
        "STREAM_UPDATE" => {
            let stream_key = text(d, "stream_key");
            if st.screenshare.active_stream_key.as_deref() == Some(stream_key.as_str()) {
                st.screenshare.viewer_ids = array(&d["viewer_ids"])
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if let Some(paused) = d["paused"].as_bool() {
                    st.screenshare.paused = paused;
                }
            }
        }
        "STREAM_DELETE" => {
            let stream_key = text(d, "stream_key");
            if st.screenshare.active_stream_key.as_deref() == Some(stream_key.as_str())
                || st.screenshare.pending_stream_key.as_deref() == Some(stream_key.as_str())
            {
                st.screenshare.pending_stream_key = None;
                st.screenshare.pending_rtc_server_id = None;
                st.screenshare.pending_stream_server = None;
                st.screenshare.pending_connect = None;
                st.screenshare.pending_stop = true;
            }
            if st.screenshare.watching_stream_key.as_deref() == Some(stream_key.as_str()) {
                st.screenshare.watching_stream_key = None;
                st.screenshare.watching_streamer_id = None;
                st.screenshare.watching_status = ScreenShareStatus::Idle;
                st.screenshare.watching_frame = None;
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct Session {
    id: Option<String>,
    resume_url: Option<String>,
    seq: Option<u64>,
}

impl Session {
    fn authentication(&self, token: &str) -> Value {
        if let (Some(id), Some(seq)) = (&self.id, self.seq) {
            json!({"op": 6, "d": {"token": token, "session_id": id, "seq": seq}})
        } else {
            json!({"op": 2, "d": {"token": token, "capabilities": 0,
                "properties": {"os": "Windows", "browser": "DCMod", "device": "DCMod"},
                "compress": false, "presence": {"status": "online", "since": 0, "activities": [], "afk": false}}})
        }
    }

    fn dispatch(&mut self, v: &Value) {
        if let Some(seq) = v["s"].as_u64() {
            self.seq = Some(seq);
        }
        if v["t"] == "READY" {
            self.id = optional(&v["d"], "session_id");
            self.resume_url = optional(&v["d"], "resume_gateway_url");
        }
    }

    fn url(&self) -> String {
        self.resume_url
            .as_ref()
            .filter(|_| self.id.is_some() && self.seq.is_some())
            .map(|url| {
                format!(
                    "{}/?v=9&encoding=json",
                    url.split('?').next().unwrap_or(url).trim_end_matches('/')
                )
            })
            .unwrap_or_else(|| GATEWAY_URL.to_owned())
    }
}

/// Run the reconnecting Gateway loop. No state lock is held across an await.
pub async fn run_gateway(
    token: String,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
    mut gw_cmds: mpsc::UnboundedReceiver<GwCmd>,
    voice_tx: mpsc::UnboundedSender<VoiceCmd>,
    screen_tx: mpsc::UnboundedSender<ScreenShareCmd>,
) {
    let mut session = Session::default();
    let mut backoff = 2u64;
    let mut typing_tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        {
            let mut state = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.connected = false;
            state.status = "Connecting…".into();
        }
        ctx.request_repaint();
        let mut fatal = false;
        if let Ok((mut ws, _)) = connect_async(session.url()).await {
            let mut heartbeat = None;
            let mut next_beat = tokio::time::Instant::now() + Duration::from_secs(60);
            let mut awaiting_ack = false;
            let mut authenticated = false;
            // A stalled connection must not wait forever for Hello.
            let hello_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                tokio::select! {
                    Some(cmd) = gw_cmds.recv(), if authenticated => {
                        match cmd {
                            GwCmd::UpdateVoiceState { guild_id, channel_id, self_mute, self_deaf } => {
                                let payload = json!({
                                    "op": 4,
                                    "d": {
                                        "guild_id": guild_id,
                                        "channel_id": channel_id,
                                        "self_mute": self_mute,
                                        "self_deaf": self_deaf,
                                    }
                                });
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::UpdatePresence { status } => {
                                let payload = json!({"op":3,"d":{"since":0,"activities":[],"status":status,"afk":false}});
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::SearchMembers { guild_id, query } => {
                                let payload = json!({"op":8,"d":{"guild_id":[guild_id],"query":query,"limit":10,"presences":false}});
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::SubscribeGuild { guild_id, channel_id } => {
                                // Op 37 (bulk guild subscriptions) replaced op 14 for the member list.
                                let mut channels = serde_json::Map::new();
                                channels.insert(channel_id, json!([[0, 99], [100, 199]]));
                                let mut subs = serde_json::Map::new();
                                subs.insert(guild_id, json!({"typing":true,"threads":true,"activities":true,"member_updates":false,"channels":channels}));
                                let payload = json!({"op":37,"d":{"subscriptions":subs}});
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::RequestMembers { guild_id, user_ids } => {
                                let payload = json!({"op":8,"d":{"guild_id":[guild_id],"user_ids":user_ids,"presences":true}});
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::StreamCreate { guild_id, channel_id } => {
                                let stream_type = if guild_id.is_some() { "guild" } else { "call" };
                                let payload = json!({
                                    "op": 18,
                                    "d": {
                                        "type": stream_type,
                                        "guild_id": guild_id,
                                        "channel_id": channel_id,
                                        "preferred_region": Value::Null,
                                    }
                                });
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::StreamDelete { stream_key } => {
                                let payload = json!({
                                    "op": 19,
                                    "d": { "stream_key": stream_key }
                                });
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::StreamWatch { stream_key } => {
                                let payload = json!({
                                    "op": 20,
                                    "d": { "stream_key": stream_key }
                                });
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            GwCmd::StreamSetPaused { stream_key, paused } => {
                                let payload = json!({
                                    "op": 22,
                                    "d": {
                                        "stream_key": stream_key,
                                        "paused": paused,
                                    }
                                });
                                if ws.send(Message::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    _ = typing_tick.tick() => {
                        let mut state = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        let now = Instant::now();
                        let mut changed = false;
                        state.typing.retain(|_, entries| {
                            let before = entries.len();
                            entries.retain(|entry| entry.expires_at > now);
                            changed |= before != entries.len();
                            !entries.is_empty()
                        });
                        if changed { ctx.request_repaint(); }
                    }
                    _ = tokio::time::sleep_until(hello_deadline), if !authenticated => break,
                    _ = tokio::time::sleep_until(next_beat), if heartbeat.is_some() => {
                        if awaiting_ack { break; }
                        if ws.send(Message::Text(json!({"op": 1, "d": session.seq}).to_string().into())).await.is_err() { break; }
                        awaiting_ack = true;
                        next_beat = tokio::time::Instant::now() + heartbeat.unwrap_or(Duration::from_secs(60));
                    }
                    incoming = ws.next() => {
                        let payload = match incoming {
                            Some(Ok(Message::Text(t))) => t.to_string(),
                            Some(Ok(Message::Binary(b))) => match String::from_utf8(b.to_vec()) { Ok(t) => t, Err(_) => break },
                            Some(Ok(Message::Ping(p))) => {
                                if ws.send(Message::Pong(p)).await.is_err() { break; }
                                continue;
                            }
                            Some(Ok(Message::Close(frame))) => {
                                if let Some(frame) = frame {
                                    let code = u16::from(frame.code);
                                    fatal = matches!(code, 4004 | 4010..=4014);
                                    if matches!(code, 4007 | 4009) { session = Session::default(); }
                                }
                                break;
                            }
                            Some(Ok(_)) => continue,
                            _ => break,
                        };
                        let Ok(v) = serde_json::from_str::<Value>(&payload) else { continue; };
                        match v["op"].as_u64() {
                            Some(10) => {
                                let Some(ms) = v["d"]["heartbeat_interval"].as_u64().filter(|n| *n > 0) else { break; };
                                heartbeat = Some(Duration::from_millis(ms));
                                next_beat = tokio::time::Instant::now() + Duration::from_millis(ms);
                                if ws.send(Message::Text(session.authentication(&token).to_string().into())).await.is_err() { break; }
                                authenticated = true;
                            }
                            Some(0) => {
                                session.dispatch(&v);
                                let event = text(&v, "t");
                                if event == "READY" || event == "RESUMED" { backoff = 2; }
                                let (connect_info, disconnect_now, stream_connect, stream_stop, watch_connect) = {
                                    let mut guard = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    handle_dispatch(&mut guard, &event, &v["d"]);
                                    let c = guard.voice.pending_connect.take();
                                    let d = std::mem::take(&mut guard.voice.pending_disconnect);
                                    let sc = guard.screenshare.pending_connect.take().and_then(|info| {
                                        guard.screenshare.active_config.clone().map(|cfg| (info, cfg))
                                    });
                                    let ss = std::mem::take(&mut guard.screenshare.pending_stop);
                                    let wc = guard.screenshare.pending_watch_connect.take();
                                    (c, d, sc, ss, wc)
                                };
                                if disconnect_now {
                                    let _ = voice_tx.send(VoiceCmd::Disconnect);
                                }
                                if let Some(info) = connect_info {
                                    let _ = voice_tx.send(VoiceCmd::Connect(info));
                                }
                                if stream_stop {
                                    let _ = screen_tx.send(ScreenShareCmd::StopBroadcast);
                                }
                                if let Some((info, config)) = stream_connect {
                                    let _ = screen_tx.send(ScreenShareCmd::StartBroadcast { info, config });
                                }
                                if let Some(info) = watch_connect {
                                    let _ = screen_tx.send(ScreenShareCmd::StartWatch(info));
                                }
                                ctx.request_repaint();
                            }
                            Some(1) => {
                                if ws.send(Message::Text(json!({"op": 1, "d": session.seq}).to_string().into())).await.is_err() { break; }
                                awaiting_ack = true;
                            }
                            Some(11) => awaiting_ack = false,
                            Some(7) => break,
                            Some(9) => {
                                if !v["d"].as_bool().unwrap_or(false) { session = Session::default(); }
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        {
            let mut state = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.connected = false;
            state.status = if fatal {
                "Gateway authentication/configuration rejected".into()
            } else {
                format!("Disconnected; reconnecting in {backoff}s…")
            };
        }
        ctx.request_repaint();
        if fatal {
            return;
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_guild_icon_fallback() {
        for (v, hash) in [
            (
                json!({"icon":"top","properties":{"icon":"nested","icon_hash":"hash"}}),
                Some("nested"),
            ),
            (
                json!({"icon":"top","properties":{"icon":null,"icon_hash":"hash"}}),
                Some("top"),
            ),
            (json!({"properties":{"icon_hash":"hash"}}), Some("hash")),
            (json!({"icon":"flat"}), Some("flat")),
            (json!({"properties":{}}), None),
        ] {
            let mut v = v;
            v["id"] = json!("g");
            let g = build_guild(&v, &mut State::default());
            assert_eq!(g.icon, guild_icon_url("g", hash, 64));
        }
    }

    #[test]
    fn gateway_member_list_threads_and_message_parts() {
        let mut st = ready();
        // Thread "t" sits directly under its parent "c" in the Category section.
        let sec = st.guilds[0]
            .sections
            .iter()
            .find(|s| s.id.as_deref() == Some("cat"))
            .unwrap();
        let ids: Vec<&str> = sec.channels.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["c", "t"]);
        handle_dispatch(
            &mut st,
            "GUILD_MEMBER_LIST_UPDATE",
            &json!({"guild_id":"g","online_count":1,"member_count":2,"groups":[{"id":"high","count":1}],"ops":[
                {"op":"SYNC","range":[0,99],"items":[
                    {"group":{"id":"high","count":1}},
                    {"member":{"user":{"id":"x","username":"X"},"roles":["high"],"presence":{"status":"dnd","activities":[{"type":0,"name":"Game"}]}}},
                    {"group":{"id":"offline","count":1}},
                    {"member":{"user":{"id":"u","username":"User"},"roles":[]}}]},
                {"op":"DELETE","index":3},
                {"op":"INSERT","index":3,"item":{"member":{"user":{"id":"y","username":"Y"},"roles":[]}}}]}),
        );
        let g = &st.guilds[0];
        assert_eq!(g.member_list.len(), 4);
        assert_eq!(g.member_list[1], ListItem::Member("x".into()));
        assert_eq!(g.member_list[3], ListItem::Member("y".into()));
        assert_eq!(st.presences["x"], PresenceStatus::Dnd);
        assert_eq!(st.activities["x"], "Playing Game");
        assert_eq!(g.online_count, 1);

        let mut v = message();
        v["type"] = json!(7);
        v["author"]["bot"] = json!(true);
        v["sticker_items"] = json!([{"id":"s","name":"wave","format_type":4}]);
        v["message_snapshots"] = json!([{"message":{"content":"fw text","timestamp":"t1"}}]);
        v["components"] = json!([{"type":1,"components":[{"type":2,"style":5,"label":"Site","url":"https://x"}]}]);
        v["poll"] = json!({"question":{"text":"Q"},"answers":[{"answer_id":1,"poll_media":{"text":"A"}}],
            "results":{"is_finalized":false,"answer_counts":[{"id":1,"count":3,"me_voted":true}]}});
        let m = parse_msg(&v, &st);
        assert!(m.bot);
        assert_eq!(m.system_text().unwrap(), "User joined the server.");
        assert!(m.stickers[0].url().unwrap().ends_with("s.gif?size=160"));
        assert_eq!(m.forwarded.as_ref().unwrap().content, "fw text");
        assert_eq!(m.buttons[0].url.as_deref(), Some("https://x"));
        let poll = m.poll.unwrap();
        assert_eq!((poll.answers[0].count, poll.answers[0].me), (3, true));
    }

    #[test]
    fn gateway_guild_emojis() {
        let g = build_guild(
            &json!({"id":"g","emojis":[
                {"id":"1","name":"static"},
                {"id":"2","name":"animated","animated":true,"unavailable":false},
                {"id":"3","name":"hidden","unavailable":true},
                {"id":"","name":"empty_id"}, {"id":"4","name":""},
                {"name":"missing_id"}, {"id":"5","name":null}
            ]}),
            &mut State::default(),
        );
        assert_eq!(g.emojis.len(), 2);
        assert_eq!((&*g.emojis[0].id, &*g.emojis[0].name), ("1", "static"));
        assert!(!g.emojis[0].animated);
        assert_eq!((&*g.emojis[1].id, &*g.emojis[1].name), ("2", "animated"));
        assert!(g.emojis[1].animated);
    }

    #[test]
    fn gateway_ready_folder_ordering() {
        let mut st = State::default();
        let mut d = json!({
            "guilds":[{"id":"a"},{"id":"b"},{"id":"c"},{"id":"d"}],
            "merged_members":[[{"user":{"id":"u"},"nick":"A member"}]],
            "user_settings":{
                "guild_folders":[
                    {"id":42,"name":"Folder","color":123,"guild_ids":["c","missing","b","c"]},
                    {"id":null,"guild_ids":["a"]}
                ],
                "guild_positions":["d","a"]
            }
        });
        handle_dispatch(&mut st, "READY", &d);
        assert_eq!(
            st.guilds.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
            ["c", "b", "a", "d"]
        );
        assert_eq!(st.guilds[2].members["u"].nick.as_deref(), Some("A member"));
        assert_eq!(st.guild_folders.len(), 2);
        let f = &st.guild_folders[0];
        assert_eq!(f.id.as_deref(), Some("42"));
        assert_eq!(f.name.as_deref(), Some("Folder"));
        assert_eq!(f.color, Some(123));
        assert_eq!(f.guild_ids, ["c", "missing", "b", "c"]);
        assert!(st.guild_folders[1].id.is_none());
        for folders in [json!([]), Value::Null] {
            d["user_settings"]["guild_folders"] = folders;
            handle_dispatch(&mut st, "READY", &d);
            assert!(st.guild_folders.is_empty());
            assert_eq!(
                st.guilds.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
                ["d", "a", "b", "c"]
            );
        }
        d["user_settings"] = Value::Null;
        handle_dispatch(&mut st, "READY", &d);
        assert_eq!(
            st.guilds.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c", "d"]
        );
    }

    fn ready() -> State {
        let mut st = State::default();
        handle_dispatch(
            &mut st,
            "READY",
            &json!({
                "user": {"id":"me", "username":"Self"},
                "users":[{"id":"u", "username":"User", "avatar":"global"}],
                "guilds":[{"id":"g", "name":"Guild", "roles":[
                    {"id":"low", "color":255, "position":1}, {"id":"high", "color":16711680, "position":2}],
                    "members":[{"user":{"id":"u", "username":"User", "avatar":"global"}, "nick":"Nick", "avatar":"server", "roles":["low","high"]}],
                    "channels":[{"id":"cat", "type":4,"name":"Category"}, {"id":"c", "type":0,"parent_id":"cat", "last_message_id":"20"},
                        {"id":"v", "type":2}], "threads":[{"id":"t", "type":11,"parent_id":"c"}]}],
                "private_channels":[{"id":"dm1", "type":1,"recipient_ids":["u"], "last_message_id":"9"},
                    {"id":"dm2", "type":1,"recipient_ids":["u"], "last_message_id":"100"}],
                "read_state":{"entries":[{"id":"c","last_message_id":"19","mention_count":2}]},
                "presences":[{"user":{"id":"u"},"status":"idle"}]
            }),
        );
        st
    }

    fn message() -> Value {
        json!({"id":"m", "channel_id":"c", "guild_id":"g", "author":{"id":"u", "username":"User", "avatar":"global"},
            "content":"hello", "timestamp":"t0", "mentions":[{"id":"me"}]})
    }

    #[test]
    fn gateway_ready_and_parser() {
        let st = ready();
        assert!(st.connected);
        assert_eq!(st.dms[0].id, "dm2");
        assert_eq!(st.dms[0].name, "User");
        assert_eq!(st.guilds[0].sections[1].channels[0].id, "c");
        assert_eq!(st.guilds[0].mention_count, 2);
        assert!(st.guilds[0].unread);
        assert_eq!(st.presences["u"], PresenceStatus::Idle);
        let mut v = message();
        v["attachments"] = json!([{"id":"a","filename":"pic.png","url":"url","proxy_url":"proxy","width":10,"height":20,"size":12}]);
        v["embeds"] = json!([{"title":"Title", "image":{"url":"image","width":3,"height":4},"fields":[{"name":"N","value":"V","inline":true}]}]);
        v["reactions"] = json!([{"emoji":{"id":null,"name":"x"},"count":2,"me":true}]);
        v["referenced_message"] =
            json!({"id":"ref","author":{"username":"Other"},"content":"reply"});
        let m = parse_msg(&v, &st);
        assert_eq!(m.author, "Nick");
        assert_eq!(m.author_color, Some([255, 0, 0]));
        assert!(m.avatar.unwrap().ends_with("global.png?size=64"));
        assert!(m.avatar_hires.unwrap().ends_with("size=1024"));
        assert!(m
            .server_avatar
            .unwrap()
            .contains("guilds/g/users/u/avatars/server"));
        assert!(m.server_avatar_hires.unwrap().ends_with("size=1024"));
        assert_eq!(m.attachments[0].width, Some(10));
        assert_eq!(m.embeds[0].image_size, Some((3, 4)));
        assert!(m.embeds[0].fields[0].inline);
        assert_eq!(m.reactions[0].count, 2);
        assert_eq!(m.reply_to.unwrap().message_id, "ref");
        assert!(m.mentions_me);
        assert!(parse_msg(&json!({"content":"@here"}), &st).mentions_me);
    }

    #[test]
    fn gateway_messages_edits_and_deletes() {
        let mut st = ready();
        handle_dispatch(
            &mut st,
            "TYPING_START",
            &json!({"channel_id":"c","user_id":"u"}),
        );
        assert_eq!(st.typing["c"].len(), 1);
        let remaining = st.typing["c"][0].expires_at.duration_since(Instant::now());
        assert!(remaining <= Duration::from_secs(8) && remaining > Duration::from_secs(7));
        handle_dispatch(&mut st, "MESSAGE_CREATE", &message());
        handle_dispatch(&mut st, "MESSAGE_CREATE", &message());
        assert_eq!(st.messages["c"].len(), 1);
        assert!(st.typing["c"].is_empty());
        assert_eq!(st.guilds[0].mention_count, 3);
        handle_dispatch(
            &mut st,
            "MESSAGE_UPDATE",
            &json!({"id":"m","channel_id":"c","embeds":[{"title":"new"}]}),
        );
        assert_eq!(st.messages["c"][0].content, "hello");
        assert!(!st.messages["c"][0].edited);
        for n in 0..25 {
            handle_dispatch(
                &mut st,
                "MESSAGE_UPDATE",
                &json!({"id":"m","channel_id":"c","content":n.to_string(),"edited_timestamp":format!("t{n}")}),
            );
        }
        let m = &st.messages["c"][0];
        assert_eq!(m.edit_history.len(), MAX_EDIT_HISTORY);
        assert_eq!(m.edit_history.last().unwrap().content, "23");
        assert_eq!(m.edit_history.last().unwrap().timestamp, "t23");
        // Explicit mentions restore mention status after partial content edits.
        handle_dispatch(
            &mut st,
            "MESSAGE_UPDATE",
            &json!({"id":"m","channel_id":"c","mentions":[{"id":"me"}]}),
        );
        handle_dispatch(
            &mut st,
            "MESSAGE_DELETE",
            &json!({"id":"m","channel_id":"c"}),
        );
        handle_dispatch(
            &mut st,
            "MESSAGE_DELETE",
            &json!({"id":"m","channel_id":"c"}),
        );
        assert!(st.messages["c"][0].deleted && st.messages["c"][0].ghost_ping);
        assert_eq!(st.ghost_pings.len(), 1);
        st.own_deletes.insert("m".into());
        handle_dispatch(
            &mut st,
            "MESSAGE_DELETE_BULK",
            &json!({"ids":["m"],"channel_id":"c"}),
        );
        assert!(st.messages["c"].is_empty());
        assert!(st.own_deletes.is_empty());
        st.settings.snipe_enabled = false;
        handle_dispatch(&mut st, "MESSAGE_CREATE", &message());
        handle_dispatch(
            &mut st,
            "MESSAGE_DELETE",
            &json!({"id":"m","channel_id":"c"}),
        );
        assert!(st.messages["c"].is_empty());
    }

    #[test]
    fn gateway_reactions_presence_members_channels() {
        let mut st = ready();
        handle_dispatch(&mut st, "MESSAGE_CREATE", &message());
        let r = json!({"channel_id":"c","message_id":"m","user_id":"me","emoji":{"id":"e","name":"test","animated":true}});
        handle_dispatch(&mut st, "MESSAGE_REACTION_ADD", &r);
        assert!(st.messages["c"][0].reactions[0].me);
        assert!(st.messages["c"][0].reactions[0].animated);
        handle_dispatch(&mut st, "MESSAGE_REACTION_REMOVE", &r);
        assert!(st.messages["c"][0].reactions.is_empty());
        handle_dispatch(
            &mut st,
            "PRESENCE_UPDATE",
            &json!({"user":{"id":"u"},"status":"dnd"}),
        );
        assert_eq!(st.presences["u"], PresenceStatus::Dnd);
        assert_eq!(st.users["u"].username, "User");
        handle_dispatch(
            &mut st,
            "GUILD_MEMBER_UPDATE",
            &json!({"guild_id":"g","user":{"id":"u"},"nick":null,"roles":["low"]}),
        );
        let m = parse_msg(&message(), &st);
        assert_eq!(m.author, "User");
        assert_eq!(m.author_color, Some([0, 0, 255]));
        handle_dispatch(
            &mut st,
            "CHANNEL_UPDATE",
            &json!({"guild_id":"g","id":"c","name":"renamed","parent_id":null}),
        );
        assert_eq!(
            st.guilds[0].sections[0].channels.last().unwrap().name,
            "renamed"
        );
        handle_dispatch(
            &mut st,
            "CHANNEL_CREATE",
            &json!({"guild_id":"g","id":"new","type":0,"parent_id":"cat"}),
        );
        handle_dispatch(&mut st, "CHANNEL_DELETE", &json!({"id":"cat"}));
        assert!(st.channel_name("new").is_some());
        handle_dispatch(&mut st, "CHANNEL_DELETE", &json!({"id":"new"}));
        assert!(st.channel_name("new").is_none());
        handle_dispatch(
            &mut st,
            "GUILD_DELETE",
            &json!({"id":"g","unavailable":true}),
        );
        assert_eq!(st.guilds.len(), 1);
        handle_dispatch(&mut st, "GUILD_DELETE", &json!({"id":"g"}));
        assert!(st.guilds.is_empty());
        handle_dispatch(&mut st, "GUILD_CREATE", &json!({"id":"g","name":"Back"}));
        assert_eq!(st.guilds[0].name, "Back");
    }

    #[test]
    fn gateway_session_identify_resume() {
        let mut s = Session::default();
        assert_eq!(s.authentication("token")["op"], 2);
        s.dispatch(&json!({"t":"READY","s":42,"d":{"session_id":"session","resume_gateway_url":"wss://resume.discord.gg"}}));
        assert_eq!(
            s.authentication("token"),
            json!({"op":6,"d":{"token":"token","session_id":"session","seq":42}})
        );
        assert_eq!(s.url(), "wss://resume.discord.gg/?v=9&encoding=json");
        s.dispatch(&json!({"t":"MESSAGE_CREATE","s":43}));
        assert_eq!(s.seq, Some(43));
    }

    #[test]
    fn gateway_voice_signaling() {
        let mut st = ready();
        // Other user joins voice channel "v"
        handle_dispatch(
            &mut st,
            "VOICE_STATE_UPDATE",
            &json!({"guild_id":"g","channel_id":"v","user_id":"u","session_id":"s1","self_mute":true,"self_deaf":false}),
        );
        assert_eq!(st.voice.members["v"].len(), 1);
        assert!(st.voice.members["v"][0].self_mute);
        assert!(st.voice.pending_connect.is_none());

        // Self initiates join (UI sets signaling state), then VOICE_SERVER_UPDATE arrives before VOICE_STATE_UPDATE
        st.voice.connected_guild_id = Some("g".into());
        st.voice.connected_channel_id = Some("v".into());
        st.voice.status = VoiceConnectionStatus::Signaling;
        handle_dispatch(
            &mut st,
            "VOICE_SERVER_UPDATE",
            &json!({"guild_id":"g","token":"vtok","endpoint":"us-east.discord.media:443"}),
        );
        assert!(st.voice.pending_connect.is_none());
        handle_dispatch(
            &mut st,
            "VOICE_STATE_UPDATE",
            &json!({"guild_id":"g","channel_id":"v","user_id":"me","session_id":"my_sess","self_mute":false,"self_deaf":false}),
        );
        let info = st.voice.pending_connect.take().expect("voice connect info");
        assert_eq!(info.guild_id, "g");
        assert_eq!(info.channel_id, "v");
        assert_eq!(info.session_id, "my_sess");
        assert_eq!(info.token, "vtok");
        assert_eq!(info.endpoint, "us-east.discord.media:443");
        assert_eq!(st.voice.members["v"].len(), 2);

        // Self toggles mute while connected -> must NOT trigger reconnect
        st.voice.status = VoiceConnectionStatus::Connected;
        handle_dispatch(
            &mut st,
            "VOICE_STATE_UPDATE",
            &json!({"guild_id":"g","channel_id":"v","user_id":"me","session_id":"my_sess","self_mute":true,"self_deaf":false}),
        );
        assert!(st.voice.pending_connect.is_none());
        assert!(st.voice.self_mute);

        // Self disconnects
        handle_dispatch(
            &mut st,
            "VOICE_STATE_UPDATE",
            &json!({"guild_id":"g","channel_id":null,"user_id":"me","session_id":"my_sess"}),
        );
        assert!(st.voice.pending_disconnect);
        assert!(st.voice.connected_channel_id.is_none());
        assert_eq!(st.voice.members["v"].len(), 1);
    }

    #[test]
    fn gateway_screenshare_go_live_signaling() {
        let mut st = ready();
        st.voice.connected_guild_id = Some("g".into());
        st.voice.connected_channel_id = Some("v".into());
        st.voice.pending_session_id = Some("my_sess".into());

        // Remote user starts streaming -> tracked via self_stream
        handle_dispatch(
            &mut st,
            "VOICE_STATE_UPDATE",
            &json!({"guild_id":"g","channel_id":"v","user_id":"u","session_id":"s1","self_stream":true}),
        );
        assert!(st.voice.members["v"][0].self_stream);

        // Self starts Go Live: STREAM_CREATE + STREAM_SERVER_UPDATE
        handle_dispatch(
            &mut st,
            "STREAM_CREATE",
            &json!({"stream_key":"guild:g:v:me","rtc_server_id":"rtc99","viewer_ids":["u"]}),
        );
        assert!(st.screenshare.pending_connect.is_none());
        handle_dispatch(
            &mut st,
            "STREAM_SERVER_UPDATE",
            &json!({"stream_key":"guild:g:v:me","token":"stok","endpoint":"stream.discord.media:443"}),
        );
        let info = st
            .screenshare
            .pending_connect
            .take()
            .expect("stream connect info");
        assert_eq!(info.stream_key, "guild:g:v:me");
        assert_eq!(info.rtc_server_id, "rtc99");
        assert_eq!(info.token, "stok");
        assert_eq!(info.endpoint, "stream.discord.media:443");
        assert_eq!(st.screenshare.viewer_ids, vec!["u"]);

        // STREAM_UPDATE changes viewers and pause state
        handle_dispatch(
            &mut st,
            "STREAM_UPDATE",
            &json!({"stream_key":"guild:g:v:me","viewer_ids":["u","u2"],"paused":true}),
        );
        assert_eq!(st.screenshare.viewer_ids.len(), 2);
        assert!(st.screenshare.paused);

        // STREAM_DELETE stops stream
        handle_dispatch(
            &mut st,
            "STREAM_DELETE",
            &json!({"stream_key":"guild:g:v:me","reason":"user_requested"}),
        );
        assert!(st.screenshare.pending_stop);
    }
}
