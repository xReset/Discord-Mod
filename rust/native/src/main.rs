#![windows_subsystem = "windows"]
//! O2: native Rust Discord client (egui). Text chat only: guilds, channels, DMs,
//! history, send, and deleted-message retention (snipe). Sends no telemetry.
//!
//! Token: env DCMOD_TOKEN, else Windows Credential Manager (service "dcmod", user "token").
//! Set it with rust\set-token.ps1. Never committed, never logged.

use eframe::egui;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMsg;

const API: &str = "https://discord.com/api/v9";
const GATEWAY: &str = "wss://gateway.discord.gg/?v=9&encoding=json";
const MAX_MSGS: usize = 500;

struct Msg {
    id: String,
    author: String,
    avatar: Option<String>, // CDN url
    content: String,
    deleted: bool,
    edited: bool,
}

struct Chan {
    id: String,
    name: String,
    icon: Option<String>, // DM recipient avatar url
}

struct Section {
    name: Option<String>, // None = uncategorized channels shown above categories
    channels: Vec<Chan>,
}

struct Guild {
    id: String,
    name: String,
    icon: Option<String>, // CDN url
    sections: Vec<Section>,
}

enum Img {
    Ready(egui::ColorImage),
    Failed,
}

#[derive(Default)]
struct State {
    status: String,
    guilds: Vec<Guild>,
    dms: Vec<Chan>,
    messages: HashMap<String, Vec<Msg>>, // channel id -> oldest..newest
    own_deletes: HashSet<String>,
    images: HashMap<String, Img>, // url -> decoded image
}

enum Cmd {
    Load(String),
    Send(String, String),
    Image(String),
}

fn token() -> Option<String> {
    if let Ok(t) = std::env::var("DCMOD_TOKEN") {
        return Some(t);
    }
    keyring::Entry::new("dcmod", "token").ok()?.get_password().ok()
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn avatar_url(id: &str, hash: Option<&str>) -> Option<String> {
    hash.map(|h| format!("https://cdn.discordapp.com/avatars/{id}/{h}.png?size=64"))
}

fn parse_msg(v: &Value) -> Msg {
    let a = &v["author"];
    let author = a["global_name"].as_str().or(a["username"].as_str()).unwrap_or("?").to_string();
    let avatar = avatar_url(a["id"].as_str().unwrap_or(""), a["avatar"].as_str());
    let mut content = s(&v["content"]);
    for x in v["attachments"].as_array().into_iter().flatten() {
        content.push_str(&format!(" [{}]", x["filename"].as_str().unwrap_or("file")));
    }
    if content.is_empty() && v["embeds"].as_array().is_some_and(|e| !e.is_empty()) {
        content = "[embed]".into();
    }
    Msg { id: s(&v["id"]), author, avatar, content, deleted: false, edited: false }
}

fn add_guild(st: &mut State, g: &Value) {
    let id = s(&g["id"]);
    let name = g["properties"]["name"].as_str().or(g["name"].as_str()).unwrap_or("?").to_string();
    let icon_hash = g["properties"]["icon"].as_str().or(g["icon"].as_str());
    let icon = icon_hash.map(|h| format!("https://cdn.discordapp.com/icons/{id}/{h}.png?size=64"));

    // Categories (type 4): id -> (name, position).
    let mut cats: Vec<(String, String, i64)> = g["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["type"].as_i64() == Some(4))
        .map(|c| (s(&c["id"]), s(&c["name"]).to_uppercase(), c["position"].as_i64().unwrap_or(0)))
        .collect();
    cats.sort_by(|a, b| a.2.cmp(&b.2).then(a.0.cmp(&b.0)));

    // Text/announcement channels (type 0/5): (parent_id, position, Chan).
    let mut chans: Vec<(String, i64, Chan)> = g["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| matches!(c["type"].as_i64(), Some(0) | Some(5)))
        .map(|c| {
            let ch = Chan { id: s(&c["id"]), name: format!("# {}", s(&c["name"])), icon: None };
            (s(&c["parent_id"]), c["position"].as_i64().unwrap_or(0), ch)
        })
        .collect();
    chans.sort_by_key(|c| c.1);

    let take = |chans: &mut Vec<(String, i64, Chan)>, parent: &str| -> Vec<Chan> {
        let mut out = Vec::new();
        chans.retain(|(p, _, c)| {
            if p == parent {
                out.push(Chan { id: c.id.clone(), name: c.name.clone(), icon: None });
                false
            } else {
                true
            }
        });
        out
    };

    let mut sections = Vec::new();
    let loose = take(&mut chans, ""); // channels with no category
    if !loose.is_empty() {
        sections.push(Section { name: None, channels: loose });
    }
    for (cid, cname, _) in &cats {
        let ch = take(&mut chans, cid);
        if !ch.is_empty() {
            sections.push(Section { name: Some(cname.clone()), channels: ch });
        }
    }

    st.guilds.retain(|x| x.id != id);
    st.guilds.push(Guild { id, name, icon, sections });
}

fn handle_dispatch(st: &mut State, t: &str, d: &Value) {
    match t {
        "READY" => {
            st.status = format!("Connected as {}", s(&d["user"]["username"]));
            eprintln!(
                "READY: user={} guilds={} dms={}",
                s(&d["user"]["username"]),
                d["guilds"].as_array().map_or(0, |a| a.len()),
                d["private_channels"].as_array().map_or(0, |a| a.len())
            );
            st.guilds.clear();
            st.dms.clear();
            for g in d["guilds"].as_array().into_iter().flatten() {
                add_guild(st, g);
            }
            for c in d["private_channels"].as_array().into_iter().flatten() {
                let recips = c["recipients"].as_array();
                let name = c["name"].as_str().map(String::from).unwrap_or_else(|| {
                    recips
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r["global_name"].as_str().or(r["username"].as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                });
                let icon = recips
                    .and_then(|r| r.first())
                    .and_then(|r| avatar_url(r["id"].as_str().unwrap_or(""), r["avatar"].as_str()));
                st.dms.push(Chan { id: s(&c["id"]), name, icon });
            }
        }
        "GUILD_CREATE" => add_guild(st, d),
        "MESSAGE_CREATE" => {
            if let Some(list) = st.messages.get_mut(d["channel_id"].as_str().unwrap_or("")) {
                list.push(parse_msg(d));
                if list.len() > MAX_MSGS {
                    list.remove(0);
                }
            }
        }
        "MESSAGE_UPDATE" => {
            let id = d["id"].as_str().unwrap_or("");
            if let (Some(list), Some(c)) =
                (st.messages.get_mut(d["channel_id"].as_str().unwrap_or("")), d["content"].as_str())
            {
                if let Some(m) = list.iter_mut().find(|m| m.id == id) {
                    m.content = c.into();
                    m.edited = true;
                }
            }
        }
        // Snipe: keep messages others delete and paint them red; our own deletes vanish.
        "MESSAGE_DELETE" | "MESSAGE_DELETE_BULK" => {
            let ids: Vec<String> = match d["ids"].as_array() {
                Some(a) => a.iter().map(s).collect(),
                None => vec![s(&d["id"])],
            };
            let own: Vec<bool> = ids.iter().map(|i| st.own_deletes.remove(i)).collect();
            if let Some(list) = st.messages.get_mut(d["channel_id"].as_str().unwrap_or("")) {
                for (id, own) in ids.iter().zip(own) {
                    if own {
                        list.retain(|m| &m.id != id);
                    } else if let Some(m) = list.iter_mut().find(|m| &m.id == id) {
                        m.deleted = true;
                    }
                }
            }
        }
        _ => {}
    }
}

async fn gateway(token: String, st: Arc<Mutex<State>>, ctx: egui::Context) {
    loop {
        if let Err(e) = gateway_once(&token, &st, &ctx).await {
            st.lock().unwrap().status = format!("Gateway: {e}; reconnecting");
            ctx.request_repaint();
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn gateway_once(token: &str, st: &Arc<Mutex<State>>, ctx: &egui::Context) -> Result<(), String> {
    let (ws, _) = tokio_tungstenite::connect_async(GATEWAY).await.map_err(|e| e.to_string())?;
    let (mut tx, mut rx) = ws.split();
    let mut seq = Value::Null;
    let mut beat = tokio::time::interval(Duration::from_secs(40));
    loop {
        tokio::select! {
            _ = beat.tick() => {
                tx.send(WsMsg::text(json!({"op": 1, "d": seq}).to_string())).await.map_err(|e| e.to_string())?;
            }
            m = rx.next() => {
                let m = m.ok_or("closed")?.map_err(|e| e.to_string())?;
                let txt = match m {
                    WsMsg::Text(t) => t,
                    WsMsg::Close(f) => return Err(format!("closed {f:?}")),
                    _ => continue,
                };
                let v: Value = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
                if !v["s"].is_null() {
                    seq = v["s"].clone();
                }
                match v["op"].as_i64() {
                    Some(10) => {
                        let ms = v["d"]["heartbeat_interval"].as_u64().unwrap_or(41250);
                        beat = tokio::time::interval(Duration::from_millis(ms));
                        let identify = json!({"op": 2, "d": {
                            "token": token,
                            "capabilities": 0,
                            "properties": {"os": "Windows", "browser": "Chrome", "device": ""},
                            "compress": false
                        }});
                        tx.send(WsMsg::text(identify.to_string())).await.map_err(|e| e.to_string())?;
                    }
                    Some(0) => {
                        handle_dispatch(&mut st.lock().unwrap(), v["t"].as_str().unwrap_or(""), &v["d"]);
                        ctx.request_repaint();
                    }
                    Some(7) | Some(9) => return Err("server asked to reconnect".into()),
                    _ => {}
                }
            }
        }
    }
}

async fn rest(token: String, st: Arc<Mutex<State>>, ctx: egui::Context, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
    let http = reqwest::Client::new();
    while let Some(cmd) = cmds.recv().await {
        let res: Result<(), reqwest::Error> = async {
            match cmd {
                Cmd::Load(ch) => {
                    let v: Value = http
                        .get(format!("{API}/channels/{ch}/messages?limit=50"))
                        .header("Authorization", &token)
                        .send().await?.error_for_status()?.json().await?;
                    let mut list: Vec<Msg> = v.as_array().into_iter().flatten().map(parse_msg).collect();
                    list.reverse();
                    st.lock().unwrap().messages.insert(ch, list);
                }
                Cmd::Send(ch, text) => {
                    http.post(format!("{API}/channels/{ch}/messages"))
                        .header("Authorization", &token)
                        .json(&json!({"content": text}))
                        .send().await?.error_for_status()?;
                }
                Cmd::Image(url) => {
                    let bytes = http.get(&url).send().await?.error_for_status()?.bytes().await?;
                    let img = match image::load_from_memory(&bytes) {
                        Ok(i) => {
                            let rgba = i.to_rgba8();
                            let size = [rgba.width() as usize, rgba.height() as usize];
                            Img::Ready(egui::ColorImage::from_rgba_unmultiplied(size, &rgba))
                        }
                        Err(_) => Img::Failed,
                    };
                    st.lock().unwrap().images.insert(url, img);
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            st.lock().unwrap().status = format!("REST: {e}");
        }
        ctx.request_repaint();
    }
}

struct App {
    st: Arc<Mutex<State>>,
    cmds: mpsc::UnboundedSender<Cmd>,
    tex: HashMap<String, egui::TextureHandle>, // url -> uploaded texture
    requested: HashSet<String>,                // urls already asked to download
    guild: Option<String>,                     // None = DMs
    channel: Option<String>,
    input: String,
}

/// Draw a small rounded image for `url`, requesting a download the first time.
/// Reserves the square either way so rows stay aligned.
#[allow(clippy::too_many_arguments)]
fn icon(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    tex: &mut HashMap<String, egui::TextureHandle>,
    requested: &mut HashSet<String>,
    cmds: &mpsc::UnboundedSender<Cmd>,
    images: &HashMap<String, Img>,
    url: Option<&str>,
    size: f32,
) {
    let fallback = egui::Color32::from_gray(80);
    let Some(url) = url else {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), size / 2.0, fallback);
        return;
    };
    if let Some(t) = tex.get(url) {
        ui.add(egui::Image::new((t.id(), egui::vec2(size, size))).corner_radius(size / 2.0));
        return;
    }
    if let Some(Img::Ready(ci)) = images.get(url) {
        let handle = ctx.load_texture(url, ci.clone(), egui::TextureOptions::LINEAR);
        ui.add(egui::Image::new((handle.id(), egui::vec2(size, size))).corner_radius(size / 2.0));
        tex.insert(url.to_string(), handle);
        return;
    }
    if requested.insert(url.to_string()) {
        let _ = cmds.send(Cmd::Image(url.to_string()));
    }
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), size / 2.0, fallback);
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let App { st, cmds, tex, requested, guild, channel, input } = self;
        let st = st.lock().unwrap();

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| ui.label(&st.status));

        egui::SidePanel::left("guilds").exact_width(190.0).show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                if ui.selectable_label(guild.is_none(), "  Direct Messages").clicked() {
                    *guild = None;
                }
                ui.separator();
                for g in &st.guilds {
                    let sel = guild.as_deref() == Some(&g.id);
                    let resp = ui.horizontal(|ui| {
                        icon(ui, ctx, tex, requested, cmds, &st.images, g.icon.as_deref(), 22.0);
                        ui.add(egui::SelectableLabel::new(sel, &g.name))
                    });
                    if resp.inner.clicked() {
                        *guild = Some(g.id.clone());
                    }
                }
            });
        });

        let chan_title = match guild {
            None => "Direct Messages".to_string(),
            Some(id) => st.guilds.iter().find(|g| &g.id == id).map(|g| g.name.clone()).unwrap_or_default(),
        };
        let mut pick = None;
        egui::SidePanel::left("channels").exact_width(210.0).show(ctx, |ui| {
            ui.add_space(6.0);
            ui.label(egui::RichText::new(&chan_title).strong().size(15.0));
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                let mut row = |ui: &mut egui::Ui, c: &Chan, dm: bool| {
                    let sel = channel.as_deref() == Some(&c.id);
                    let resp = ui.horizontal(|ui| {
                        if dm {
                            icon(ui, ctx, tex, requested, cmds, &st.images, c.icon.as_deref(), 20.0);
                        }
                        ui.add_sized([ui.available_width(), 22.0], egui::SelectableLabel::new(sel, &c.name))
                    });
                    if resp.inner.clicked() {
                        pick = Some(c.id.clone());
                    }
                };
                match guild {
                    None => {
                        for c in &st.dms {
                            row(ui, c, true);
                        }
                    }
                    Some(id) => {
                        if let Some(g) = st.guilds.iter().find(|g| &g.id == id) {
                            for sec in &g.sections {
                                if let Some(name) = &sec.name {
                                    ui.add_space(6.0);
                                    ui.label(egui::RichText::new(name).weak().small().strong());
                                }
                                for c in &sec.channels {
                                    row(ui, c, false);
                                }
                            }
                        }
                    }
                }
            });
        });

        let mut send = None;
        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(ch) = channel.clone() else {
                ui.centered_and_justified(|ui| {
                    ui.label(egui::RichText::new("Pick a channel to start.").weak().size(16.0));
                });
                return;
            };
            egui::TopBottomPanel::bottom("input").show_inside(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(input)
                            .hint_text("Message…")
                            .desired_width(ui.available_width() - 64.0),
                    );
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let btn = ui.button("Send").clicked();
                    if (enter || btn) && !input.trim().is_empty() {
                        send = Some((ch.clone(), std::mem::take(input)));
                        r.request_focus();
                    }
                });
                ui.add_space(6.0);
            });
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
                ui.add_space(4.0);
                for m in st.messages.get(&ch).into_iter().flatten() {
                    ui.horizontal(|ui| {
                        icon(ui, ctx, tex, requested, cmds, &st.images, m.avatar.as_deref(), 28.0);
                        ui.vertical(|ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let blue = egui::Color32::from_rgb(120, 170, 255);
                                ui.label(egui::RichText::new(&m.author).strong().color(blue));
                                if m.edited {
                                    ui.label(egui::RichText::new("(edited)").weak().small());
                                }
                                if m.deleted {
                                    ui.label(
                                        egui::RichText::new("(deleted)").small().color(egui::Color32::from_rgb(240, 71, 71)),
                                    );
                                }
                            });
                            let body = if m.deleted {
                                egui::RichText::new(&m.content).color(egui::Color32::from_rgb(240, 71, 71))
                            } else {
                                egui::RichText::new(&m.content)
                            };
                            ui.label(body);
                        });
                    });
                    ui.add_space(5.0);
                }
            });
        });

        drop(st);
        if let Some(id) = pick {
            *channel = Some(id.clone());
            let _ = cmds.send(Cmd::Load(id));
        }
        if let Some((ch, text)) = send {
            let _ = cmds.send(Cmd::Send(ch, text));
        }
    }
}

fn main() -> eframe::Result {
    let st = Arc::new(Mutex::new(State { status: "Connecting...".into(), ..Default::default() }));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let tok = token();
    let st2 = st.clone();
    eframe::run_native(
        "Discord (DCMod native)",
        eframe::NativeOptions::default(),
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            ctx.set_visuals(egui::Visuals::dark());
            ctx.set_pixels_per_point(1.2);
            match tok {
                None => {
                    st2.lock().unwrap().status = "No token. Set DCMOD_TOKEN or run rust\\set-token.ps1".into()
                }
                Some(t) => {
                    std::thread::spawn(move || {
                        let rt = tokio::runtime::Runtime::new().expect("tokio");
                        rt.block_on(async move {
                            tokio::spawn(rest(t.clone(), st2.clone(), ctx.clone(), cmd_rx));
                            gateway(t, st2, ctx).await;
                        });
                    });
                }
            }
            Ok(Box::new(App {
                st,
                cmds: cmd_tx,
                tex: HashMap::new(),
                requested: HashSet::new(),
                guild: None,
                channel: None,
                input: String::new(),
            }))
        }),
    )
}
