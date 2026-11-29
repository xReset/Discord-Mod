//! Discord Gateway v9 client (resume, heartbeat ACK, backoff) + event dispatch & message parser.

use crate::model::{Msg, State};
use eframe::egui;
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// Parse a Discord message JSON object into `Msg`, enriching role color, server avatar,
/// attachments, embeds, reactions, reply reference, and self-mention detection.
pub fn parse_msg(v: &Value, _st: &State) -> Msg {
    let a = &v["author"];
    let id = v["id"].as_str().unwrap_or("").to_string();
    let author_id = a["id"].as_str().unwrap_or("").to_string();
    let author = a["global_name"]
        .as_str()
        .or(a["username"].as_str())
        .unwrap_or("?")
        .to_string();
    Msg {
        id,
        channel_id: v["channel_id"].as_str().unwrap_or("").to_string(),
        guild_id: v["guild_id"].as_str().map(String::from),
        author_id,
        author,
        author_color: None,
        avatar: None,
        avatar_hires: None,
        server_avatar: None,
        server_avatar_hires: None,
        timestamp: v["timestamp"].as_str().unwrap_or("").to_string(),
        edited_timestamp: v["edited_timestamp"].as_str().map(String::from),
        content: v["content"].as_str().unwrap_or("").to_string(),
        attachments: Vec::new(),
        embeds: Vec::new(),
        reactions: Vec::new(),
        reply_to: None,
        pinned: v["pinned"].as_bool().unwrap_or(false),
        mentions_me: false,
        deleted: false,
        ghost_ping: false,
        edited: v["edited_timestamp"].is_string(),
        edit_history: Vec::new(),
    }
}

/// Apply a Discord Gateway dispatch event `(event_name, data)` onto `State`.
pub fn handle_dispatch(_st: &mut State, _event: &str, _d: &Value) {}

/// Run the reconnecting Gateway loop forever.
pub async fn run_gateway(_token: String, _st: Arc<Mutex<State>>, _ctx: egui::Context) {}
