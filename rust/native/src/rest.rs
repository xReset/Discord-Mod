//! Discord REST v9 worker, multipart uploads, image loader/cache, GIF/frecency sync,
//! and OS clipboard/browser helpers.

use crate::frecency;
use crate::gateway::parse_msg;
use crate::logger;
use crate::model::{
    guild_icon_url, Cmd, GifSearchItem, ImgState, Msg, PendingUpload, State, API_BASE, MAX_MSGS,
};
use eframe::egui;
use reqwest::{multipart, Client, Method, RequestBuilder};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};

const IMAGE_CACHE_LIMIT: usize = 1500;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

fn build_http_client() -> Client {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| Client::new())
}

fn request(http: &Client, token: &str, method: Method, path: &str) -> RequestBuilder {
    http.request(method, format!("{API_BASE}{path}"))
        .header("Authorization", token)
}

fn send_request(
    http: &Client,
    token: &str,
    channel: &str,
    content: String,
    reply_to: Option<String>,
    uploads: Vec<PendingUpload>,
) -> Result<RequestBuilder, String> {
    let mut payload = json!({"content": content});
    if let Some(id) = reply_to {
        payload["message_reference"] = json!({"message_id": id, "channel_id": channel});
    }
    let req = request(
        http,
        token,
        Method::POST,
        &format!("/channels/{channel}/messages"),
    );
    if uploads.is_empty() {
        return Ok(req.json(&payload));
    }
    payload["attachments"] = Value::Array(
        uploads
            .iter()
            .enumerate()
            .map(|(i, upload)| json!({"id": i, "filename": upload.filename}))
            .collect(),
    );
    let mut form = multipart::Form::new().text("payload_json", payload.to_string());
    for (i, upload) in uploads.into_iter().enumerate() {
        let part = multipart::Part::bytes(upload.bytes)
            .file_name(upload.filename)
            .mime_str(&upload.mime)
            .map_err(|e| e.to_string())?;
        form = form.part(format!("files[{i}]"), part);
    }
    Ok(req.multipart(form))
}

/// Merge REST snapshots without discarding gateway-only messages or snipe metadata.
fn merge_messages(existing: &mut Vec<Msg>, incoming: Vec<Msg>, older: bool) {
    for mut msg in incoming {
        if let Some(old) = existing.iter_mut().find(|m| m.id == msg.id) {
            if old.deleted {
                continue;
            }
            msg.edit_history = old.edit_history.clone();
            msg.edited |= old.edited;
            msg.ghost_ping |= old.ghost_ping;
            *old = msg;
        } else {
            existing.push(msg);
        }
    }
    // Snowflakes are numeric; length-first sorting also handles shorter test IDs.
    existing.sort_by(|a, b| a.id.len().cmp(&b.id.len()).then(a.id.cmp(&b.id)));
    if existing.len() > MAX_MSGS {
        if older {
            existing.truncate(MAX_MSGS);
        } else {
            existing.drain(..existing.len() - MAX_MSGS);
        }
    }
}

fn decode_image(bytes: &[u8], downscale: bool) -> Result<egui::ColorImage, String> {
    let mut image = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    if downscale && (image.width() > 1280 || image.height() > 1280) {
        image = image.thumbnail(1280, 1280);
    }
    let rgba = image.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        &rgba,
    ))
}

const MAX_ANIM_FRAMES: usize = 200;
const MAX_ANIM_SIDE: u32 = 320;
/// Decoded bytes allowed per animation; longer GIFs drop every other frame until they fit.
const MAX_ANIM_BYTES: usize = 24 << 20;

/// Decode every frame of an animated GIF/WebP. Returns None for still images.
fn decode_animation(bytes: &[u8]) -> Option<Vec<(egui::ColorImage, u32)>> {
    use image::AnimationDecoder;
    let cursor = std::io::Cursor::new(bytes);
    let frames: Vec<image::Frame> = match image::guess_format(bytes).ok()? {
        image::ImageFormat::Gif => image::codecs::gif::GifDecoder::new(cursor)
            .ok()?
            .into_frames()
            .take(MAX_ANIM_FRAMES)
            .collect::<Result<_, _>>()
            .ok()?,
        image::ImageFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(cursor).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            decoder
                .into_frames()
                .take(MAX_ANIM_FRAMES)
                .collect::<Result<_, _>>()
                .ok()?
        }
        _ => return None,
    };
    if frames.len() < 2 {
        return None;
    }
    let mut out: Vec<(egui::ColorImage, u32)> = frames
        .into_iter()
        .map(|frame| {
            let (num, den) = frame.delay().numer_denom_ms();
            // Browsers clamp tiny GIF delays to 100 ms; match that.
            let ms = if den == 0 { 100 } else { num / den };
            let ms = if ms < 20 { 100 } else { ms };
            let mut buf = image::DynamicImage::ImageRgba8(frame.into_buffer());
            if buf.width() > MAX_ANIM_SIDE || buf.height() > MAX_ANIM_SIDE {
                buf = buf.thumbnail(MAX_ANIM_SIDE, MAX_ANIM_SIDE);
            }
            let rgba = buf.to_rgba8();
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                &rgba,
            );
            (img, ms)
        })
        .collect();
    let total = |f: &[(egui::ColorImage, u32)]| {
        f.iter()
            .map(|(i, _)| i.size[0] * i.size[1] * 4)
            .sum::<usize>()
    };
    while out.len() > 2 && total(&out) > MAX_ANIM_BYTES {
        // Merge frame pairs: keep the first, add the second's delay so timing is preserved.
        let mut merged = Vec::with_capacity(out.len() / 2 + 1);
        let mut it = out.into_iter();
        while let Some((img, d)) = it.next() {
            let extra = it.next().map_or(0, |(_, d2)| d2);
            merged.push((img, d + extra));
        }
        out = merged;
    }
    Some(out)
}

/// Decode to an animated state when possible, otherwise a still image.
fn decode_state(bytes: &[u8]) -> Result<ImgState, String> {
    if let Some(frames) = decode_animation(bytes) {
        return Ok(ImgState::Animated(Arc::new(frames)));
    }
    decode_image(bytes, true).map(ImgState::Ready)
}

fn is_pinned_icon_url(url: &str) -> bool {
    url.contains("cdn.discordapp.com/icons/")
}

fn cache_image(state: &mut State, url: String, image: ImgState) {
    if !state.images.contains_key(&url) {
        while state.images.len() >= IMAGE_CACHE_LIMIT {
            let candidate = state
                .images
                .keys()
                .find(|k| !is_pinned_icon_url(k))
                .or_else(|| state.images.keys().next())
                .cloned();
            let Some(key) = candidate else {
                break;
            };
            state.images.remove(&key);
        }
    }
    state.images.insert(url, image);
}

async fn download(http: &Client, url: &str) -> Result<Vec<u8>, String> {
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        match http.get(url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return resp
                        .bytes()
                        .await
                        .map(|b| b.to_vec())
                        .map_err(|e| e.to_string());
                }
                last_err = format!("HTTP {} for {url}", status.as_u16());
                let retryable = status.as_u16() == 429 || status.is_server_error();
                if !retryable || attempt == 2 {
                    return Err(last_err);
                }
            }
            Err(e) => {
                last_err = e.to_string();
                if attempt == 2 {
                    return Err(last_err);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1))).await;
    }
    Err(last_err)
}

fn image_fallback_urls(url: &str) -> Vec<String> {
    let mut out = Vec::new();
    // Discord's external-media proxy rejects stale signed links (HTTP 401); go to the origin first.
    if let Some(rest) = url
        .strip_prefix("https://images-ext-")
        .and_then(|r| r.split_once("/external/"))
        .and_then(|(_, r)| r.split_once('/'))
        .map(|(_, r)| r)
    {
        if let Some((scheme, tail)) = rest.split_once('/') {
            if scheme == "https" || scheme == "http" {
                out.push(format!("{scheme}://{tail}"));
            }
        }
    }
    out.push(url.to_string());
    if url.contains("cdn.discordapp.com/") {
        if url.contains(".png") {
            out.push(url.replacen(".png", ".webp", 1));
            if url.contains("/a_") {
                out.push(url.replacen(".png", ".gif", 1));
            }
        } else if url.contains(".webp") {
            out.push(url.replacen(".webp", ".png", 1));
        }
    }
    out
}

/// Persistent image cache at `%LOCALAPPDATA%\dcmod-native\img`, so GIFs and avatars load instantly next time.
fn disk_cache_path(url: &str) -> Option<std::path::PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(
        std::path::PathBuf::from(base)
            .join("dcmod-native")
            .join("img")
            .join(format!("{:016x}", h.finish())),
    )
}

async fn decode_off_thread(bytes: Vec<u8>) -> (Vec<u8>, Result<ImgState, String>) {
    tokio::task::spawn_blocking(move || {
        let r = decode_state(&bytes);
        (bytes, r)
    })
    .await
    .unwrap_or_else(|e| (Vec::new(), Err(e.to_string())))
}

async fn download_and_decode_image(http: &Client, url: &str) -> Result<ImgState, String> {
    let cache = disk_cache_path(url);
    if let Some(path) = &cache {
        if let Ok(bytes) = tokio::fs::read(path).await {
            if let (_, Ok(img)) = decode_off_thread(bytes).await {
                return Ok(img);
            }
        }
    }
    let mut last_err = String::new();
    for candidate in image_fallback_urls(url) {
        let bytes = match download(http, &candidate).await {
            Ok(b) => b,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        match decode_off_thread(bytes).await {
            (bytes, Ok(img)) => {
                if let Some(path) = &cache {
                    if bytes.len() <= 8 << 20 {
                        if let Some(dir) = path.parent() {
                            let _ = tokio::fs::create_dir_all(dir).await;
                        }
                        let _ = tokio::fs::write(path, &bytes).await;
                    }
                }
                return Ok(img);
            }
            (_, Err(e)) => last_err = e,
        }
    }
    Err(last_err)
}

fn parse_gif_items(values: &[Value]) -> Vec<GifSearchItem> {
    values
        .iter()
        .filter_map(|v| {
            let url = v["url"].as_str()?.to_string();
            let preview_url = v["gif_src"]
                .as_str()
                .or_else(|| v["preview"].as_str())
                .or_else(|| v["src"].as_str())
                .unwrap_or(&url)
                .to_string();
            let width = v["width"].as_u64().unwrap_or(200) as u32;
            let height = v["height"].as_u64().unwrap_or(150) as u32;
            let title = v["id"]
                .as_str()
                .or_else(|| v["title"].as_str())
                .unwrap_or("")
                .to_string();
            Some(GifSearchItem {
                url,
                preview_url,
                width,
                height,
                title,
            })
        })
        .collect()
}

/// Run the background REST + image download + GIF/frecency + clipboard worker loop.
pub async fn run_rest(
    token: String,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
) {
    let http = build_http_client();
    let img_sem = Arc::new(Semaphore::new(10));
    while let Some(cmd) = cmds.recv().await {
        match cmd {
            Cmd::Image(_) | Cmd::RetryImage(_) => {
                let (url, force_retry) = match cmd {
                    Cmd::RetryImage(u) => (u, true),
                    Cmd::Image(u) => (u, false),
                    _ => unreachable!(),
                };
                {
                    let mut guard = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if force_retry {
                        guard.images.remove(&url);
                    } else if guard.images.contains_key(&url) {
                        continue;
                    }
                }
                let http = http.clone();
                let st = st.clone();
                let ctx = ctx.clone();
                let sem = img_sem.clone();
                tokio::spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    let result = download_and_decode_image(&http, &url).await;
                    let image = match result {
                        Ok(image) => image,
                        Err(e) => {
                            logger::warn("media", format!("image load failed: {url} -> {e}"));
                            ImgState::Failed
                        }
                    };
                    cache_image(&mut st.lock().unwrap_or_else(std::sync::PoisonError::into_inner), url, image);
                    ctx.request_repaint();
                });
                continue;
            }
            Cmd::Send {
                channel_id,
                content,
                reply_to,
                uploads,
            } => {
                // Own task: a send must never wait behind slow queued REST work.
                let (http, token, st, ctx) = (http.clone(), token.clone(), st.clone(), ctx.clone());
                tokio::spawn(async move {
                    let result = async {
                        let resp =
                            send_request(&http, &token, &channel_id, content, reply_to, uploads)?
                                .send()
                                .await
                                .map_err(|e| e.to_string())?;
                        let status = resp.status();
                        if !status.is_success() {
                            let body = resp.text().await.unwrap_or_default();
                            return Err(format!(
                                "send HTTP {status}: {}",
                                body.chars().take(300).collect::<String>()
                            ));
                        }
                        // Show our message now; the gateway echo is deduplicated by id.
                        if let Ok(msg) = resp.json::<Value>().await {
                            crate::gateway::handle_dispatch(
                                &mut st.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                                "MESSAGE_CREATE",
                                &msg,
                            );
                        }
                        Ok(())
                    }
                    .await;
                    match result {
                        Ok(()) => logger::info("rest", format!("sent message to {channel_id}")),
                        Err(e) => {
                            logger::warn("rest", &e);
                            st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status = format!("Send failed: {e}");
                        }
                    }
                    ctx.request_repaint();
                });
                continue;
            }
            Cmd::CopyImageUrl { url, label } => {
                let http = http.clone();
                let st = st.clone();
                let ctx = ctx.clone();
                let sem = img_sem.clone();
                tokio::spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    let result = async {
                        let bytes = download(&http, &url).await?;
                        let image = image::load_from_memory(&bytes)
                            .map_err(|e| e.to_string())?
                            .to_rgba8();
                        copy_rgba_image(image.width() as usize, image.height() as usize, &image)
                    }
                    .await;
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).set_toast(match &result {
                        Ok(()) => format!("Copied {label}"),
                        Err(e) => {
                            logger::warn("clipboard", format!("copy image failed ({url}): {e}"));
                            format!("Could not copy {label}: {e}")
                        }
                    });
                    ctx.request_repaint();
                });
                continue;
            }
            cmd => {
                let result: Result<(), String> = async {
            match cmd {
                Cmd::Load(_) | Cmd::LoadBefore(_, _) | Cmd::LoadPins(_) => {
                    let (channel, before, pins) = match cmd {
                        Cmd::Load(ch) => (ch, None, false),
                        Cmd::LoadBefore(ch, id) => (ch, Some(id), false),
                        Cmd::LoadPins(ch) => (ch, None, true),
                        _ => unreachable!(),
                    };
                    if before.is_some() {
                        st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).loading_older.insert(channel.clone());
                        ctx.request_repaint();
                    }
                    let path = if pins {
                        format!("/channels/{channel}/pins")
                    } else {
                        let mut path = format!("/channels/{channel}/messages?limit=50");
                        if let Some(id) = &before {
                            path.push_str(&format!("&before={}", urlencoding::encode(id)));
                        }
                        path
                    };
                    let fetched = async {
                        request(&http, &token, Method::GET, &path)
                            .send()
                            .await?
                            .error_for_status()?
                            .json::<Vec<Value>>()
                            .await
                    }
                    .await;
                    let mut state = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if before.is_some() {
                        state.loading_older.remove(&channel);
                    }
                    let values = fetched.map_err(|e| e.to_string())?;
                    let messages = values.iter().map(|v| parse_msg(v, &state)).collect();
                    if pins {
                        state.pins.insert(channel, messages);
                    } else {
                        if values.len() < 50 {
                            state.no_more_history.insert(channel.clone());
                        } else if before.is_none() {
                            state.no_more_history.remove(&channel);
                        }
                        merge_messages(
                            state.messages.entry(channel).or_default(),
                            messages,
                            before.is_some(),
                        );
                    }
                }
                Cmd::Edit {
                    channel_id,
                    message_id,
                    content,
                } => {
                    request(
                        &http,
                        &token,
                        Method::PATCH,
                        &format!("/channels/{channel_id}/messages/{message_id}"),
                    )
                    .json(&json!({"content": content}))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                }
                Cmd::Delete {
                    channel_id,
                    message_id,
                } => {
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).own_deletes.insert(message_id.clone());
                    let result = request(
                        &http,
                        &token,
                        Method::DELETE,
                        &format!("/channels/{channel_id}/messages/{message_id}"),
                    )
                    .send()
                    .await
                    .and_then(|r| r.error_for_status());
                    if result.is_err() {
                        st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).own_deletes.remove(&message_id);
                    }
                    result.map_err(|e| e.to_string())?;
                }
                Cmd::SaveGuildFolders(folders) => {
                    let body: Value = request(&http, &token, Method::GET, "/users/@me/settings-proto/1")
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    let original = body["settings"].as_str().ok_or("no settings in response")?;
                    let encoded = frecency::encode_guild_folders(&folders, original)?;
                    request(&http, &token, Method::PATCH, "/users/@me/settings-proto/1")
                        .json(&json!({"settings": encoded}))
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?;
                    logger::info("guilds", format!("synced {} rail entries to Discord", folders.len()));
                }
                Cmd::FetchProfile { user_id, guild_id } => {
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).profiles.entry(user_id.clone()).or_default().loading = true;
                    let mut path = format!("/users/{user_id}/profile?with_mutual_guilds=false&with_mutual_friends=false");
                    if let Some(g) = &guild_id {
                        path.push_str(&format!("&guild_id={g}"));
                    }
                    let fetched = async {
                        request(&http, &token, Method::GET, &path)
                            .send()
                            .await?
                            .error_for_status()?
                            .json::<Value>()
                            .await
                    }
                    .await;
                    let mut state = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let v = match fetched {
                        Ok(v) => v,
                        Err(e) => {
                            state.profiles.entry(user_id).or_default().loading = false;
                            return Err(format!("profile: {e}"));
                        }
                    };
                    crate::gateway::apply_profile(&mut state, &user_id, guild_id.as_deref(), &v);
                }
                Cmd::LoadForum(forum_id) => {
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).forums.entry(forum_id.clone()).or_default().loading = true;
                    let path = format!(
                        "/channels/{forum_id}/threads/search?archived=false&sort_by=last_message_time&sort_order=desc&limit=25"
                    );
                    let fetched = async {
                        request(&http, &token, Method::GET, &path)
                            .send()
                            .await?
                            .error_for_status()?
                            .json::<Value>()
                            .await
                    }
                    .await;
                    let mut state = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    match fetched {
                        Ok(v) => {
                            let gid = state
                                .guilds
                                .iter()
                                .find(|g| g.sections.iter().any(|s| s.channels.iter().any(|c| c.id == forum_id)))
                                .map(|g| g.id.clone());
                            let posts: Vec<_> = v["threads"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|t| crate::gateway::channel(t, gid.as_deref(), &mut state))
                                .collect();
                            let previews = v["first_messages"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|m| {
                                    Some((m["channel_id"].as_str()?.to_owned(), m["content"].as_str()?.to_owned()))
                                })
                                .collect();
                            let f = state.forums.entry(forum_id).or_default();
                            f.loading = false;
                            f.error = None;
                            f.posts = posts;
                            f.previews = previews;
                        }
                        Err(e) => {
                            let f = state.forums.entry(forum_id).or_default();
                            f.loading = false;
                            f.error = Some(e.to_string());
                        }
                    }
                }
                Cmd::CloseDm(channel) => {
                    request(
                        &http,
                        &token,
                        Method::DELETE,
                        &format!("/channels/{channel}"),
                    )
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).dms.retain(|dm| dm.id != channel);
                }
                Cmd::FetchReactors {
                    channel_id,
                    message_id,
                    emoji,
                    key,
                } => {
                    let users: serde_json::Value = request(
                        &http,
                        &token,
                        Method::GET,
                        &format!(
                            "/channels/{channel_id}/messages/{message_id}/reactions/{}?limit=100",
                            urlencoding::encode(&emoji)
                        ),
                    )
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?
                    .json()
                    .await
                    .map_err(|e| e.to_string())?;
                    let names: Vec<String> = users
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|u| {
                            u["global_name"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .or_else(|| u["username"].as_str())
                                .map(str::to_owned)
                        })
                        .collect();
                    st.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .reactors
                        .insert(key, Some(names));
                }
                Cmd::ToggleReaction {
                    channel_id,
                    message_id,
                    emoji,
                    add,
                } => {
                    request(
                        &http,
                        &token,
                        if add { Method::PUT } else { Method::DELETE },
                        &format!(
                            "/channels/{channel_id}/messages/{message_id}/reactions/{}/@me",
                            urlencoding::encode(&emoji)
                        ),
                    )
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                }
                Cmd::Ack {
                    channel_id,
                    message_id,
                } => {
                    request(
                        &http,
                        &token,
                        Method::POST,
                        &format!("/channels/{channel_id}/messages/{message_id}/ack"),
                    )
                    .json(&json!({"token": null}))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                }
                Cmd::TriggerTyping(channel) => {
                    request(
                        &http,
                        &token,
                        Method::POST,
                        &format!("/channels/{channel}/typing"),
                    )
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                }
                Cmd::MuteGuilds(ids) => {
                    let guilds: serde_json::Map<String, Value> = ids
                        .iter()
                        .map(|id| (id.clone(), serde_json::json!({"muted": true, "mute_config": null})))
                        .collect();
                    request(&http, &token, Method::PATCH, "/users/@me/guilds/settings")
                        .json(&serde_json::json!({ "guilds": guilds }))
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?;
                    logger::info("guilds", format!("auto-muted {} servers", ids.len()));
                }
                Cmd::FetchFrecency => {
                    let body: Value = request(&http, &token, Method::GET, "/users/@me/settings-proto/2")
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(b64) = body["settings"].as_str() {
                        let (gifs, raw) = frecency::decode_favorite_gifs(b64)?;
                        logger::info("gifs", format!("loaded {} favorited GIFs from Discord", gifs.len()));
                        let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        s.favorite_gifs = gifs;
                        s.frecency_proto_raw = Some(raw);
                        s.frecency_loaded = true;
                    } else {
                        st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).frecency_loaded = true;
                    }
                }
                Cmd::SaveFrecency {
                    favorites,
                    raw_proto,
                } => {
                    let encoded = frecency::encode_favorite_gifs(&favorites, raw_proto.as_deref());
                    let resp: Value = request(&http, &token, Method::PATCH, "/users/@me/settings-proto/2")
                        .json(&json!({"settings": encoded}))
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(b64) = resp["settings"].as_str() {
                        if let Ok((gifs, raw)) = frecency::decode_favorite_gifs(b64) {
                            let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            s.favorite_gifs = gifs;
                            s.frecency_proto_raw = Some(raw);
                        }
                    }
                    logger::info("gifs", format!("synced {} favorited GIFs to Discord", favorites.len()));
                }
                Cmd::SearchGifs(query) => {
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).gif_loading = true;
                    ctx.request_repaint();
                    let path = format!(
                        "/gifs/search?q={}&media_format=gif&provider=tenor&locale=en-US&limit=24",
                        urlencoding::encode(query.trim())
                    );
                    let res = request(&http, &token, Method::GET, &path)
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?
                        .json::<Vec<Value>>()
                        .await
                        .map_err(|e| e.to_string());
                    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    s.gif_loading = false;
                    match res {
                        Ok(vals) => s.gif_results = parse_gif_items(&vals),
                        Err(e) => {
                            logger::warn("gifs", format!("GIF search failed: {e}"));
                            return Err(e);
                        }
                    }
                }
                Cmd::TrendingGifs => {
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).gif_loading = true;
                    ctx.request_repaint();
                    let path = "/gifs/trending-gifs?media_format=gif&provider=tenor&locale=en-US&limit=24";
                    let res = request(&http, &token, Method::GET, path)
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?
                        .json::<Vec<Value>>()
                        .await
                        .map_err(|e| e.to_string());
                    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    s.gif_loading = false;
                    match res {
                        Ok(vals) => s.gif_results = parse_gif_items(&vals),
                        Err(e) => {
                            logger::warn("gifs", format!("Trending GIFs failed: {e}"));
                            return Err(e);
                        }
                    }
                }
                Cmd::BackfillGuildIcons => {
                    let guilds: Vec<Value> = request(&http, &token, Method::GET, "/users/@me/guilds")
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut updated = 0usize;
                    let mut total_with_icon = 0usize;
                    let mut s = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    for gv in &guilds {
                        let Some(id) = gv["id"].as_str() else {
                            continue;
                        };
                        let icon_hash = gv["icon"].as_str();
                        if icon_hash.is_some() {
                            total_with_icon += 1;
                        }
                        if let Some(g) = s.guilds.iter_mut().find(|g| g.id == id) {
                            let rest_url = guild_icon_url(id, icon_hash, 64);
                            if rest_url.is_some() && g.icon != rest_url {
                                g.icon = rest_url;
                                updated += 1;
                            }
                        }
                    }
                    logger::info(
                        "icons",
                        format!(
                            "guild icon backfill: {} guilds ({} with icon, {} updated from REST)",
                            guilds.len(),
                            total_with_icon,
                            updated
                        ),
                    );
                }
                Cmd::Image(_) | Cmd::RetryImage(_) | Cmd::CopyImageUrl { .. } | Cmd::Send { .. } => unreachable!(),
            }
            Ok(())
        }
        .await;
                if let Err(error) = result {
                    logger::warn("rest", &error);
                    st.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status = format!("REST: {error}");
                }
                ctx.request_repaint();
            }
        }
    }
}

/// Copy plain UTF-8 text to the system clipboard.
pub fn copy_text(text: &str) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut c| c.set_text(text))
        .map_err(|e| e.to_string())
}

/// Copy an RGBA image to the system clipboard.
pub fn copy_rgba_image(width: usize, height: usize, rgba: &[u8]) -> Result<(), String> {
    if width == 0
        || height == 0
        || width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(rgba.len())
    {
        return Err("Invalid RGBA image dimensions".into());
    }
    arboard::Clipboard::new()
        .and_then(|mut c| {
            c.set_image(arboard::ImageData {
                width,
                height,
                bytes: Cow::Borrowed(rgba),
            })
        })
        .map_err(|e| e.to_string())
}

/// Files copied in Explorer (CF_HDROP), for Ctrl+V file upload.
pub fn read_clipboard_files() -> Vec<std::path::PathBuf> {
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut c| c.get().file_list().ok())
        .unwrap_or_default()
}

/// Read an image currently on the system clipboard (for Ctrl+V image upload) as PNG bytes + preview.
pub fn read_clipboard_image() -> Option<PendingUpload> {
    let image = arboard::Clipboard::new().ok()?.get_image().ok()?;
    let width = u32::try_from(image.width).ok()?;
    let height = u32::try_from(image.height).ok()?;
    let rgba = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())?;
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut png, image::ImageFormat::Png)
        .ok()?;
    let bytes = png.into_inner();
    let preview = decode_image(&bytes, true).ok()?;
    Some(PendingUpload {
        filename: "clipboard.png".into(),
        bytes,
        mime: "image/png".into(),
        preview: Some(preview),
    })
}

/// Open an external URL in the user's default browser without flashing a console window.
pub fn open_url(url: &str) {
    // Only web URLs belong in a browser, and cmd metacharacters must never be interpreted.
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return;
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || url.chars().any(|c| matches!(c, '"' | '\r' | '\n' | '\0'))
    {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .env("DCMOD_BROWSER_URL", url)
            .raw_arg("/D /V:OFF /C start \"\" \"%DCMOD_BROWSER_URL%\"")
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener).arg(url).spawn();
    }
}

/// Open a local file (e.g. diagnostic log) with the default viewer without flashing a console.
pub fn open_local_path(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("notepad")
            .arg(path)
            .creation_flags(0x08000000)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let _ = std::process::Command::new(opener).arg(path).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EditRevision;

    fn msg(id: &str, content: &str) -> Msg {
        parse_msg(&json!({"id": id, "content": content}), &State::default())
    }

    #[test]
    fn rest_merge_preserves_snipes_and_history() {
        let mut deleted = msg("9", "sniped");
        deleted.deleted = true;
        deleted.ghost_ping = true;
        let mut edited = msg("10", "old");
        edited.edit_history.push(EditRevision {
            timestamp: "then".into(),
            content: "original".into(),
        });
        let mut messages = vec![deleted, edited, msg("12", "gateway")];
        merge_messages(
            &mut messages,
            vec![msg("9", "stale"), msg("10", "updated"), msg("11", "new")],
            false,
        );
        assert_eq!(
            messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["9", "10", "11", "12"]
        );
        assert!(messages[0].deleted && messages[0].ghost_ping);
        assert_eq!(messages[0].content, "sniped");
        assert_eq!(messages[1].content, "updated");
        assert_eq!(messages[1].edit_history[0].content, "original");
    }

    #[test]
    fn rest_merge_bounds_both_pagination_directions() {
        let messages: Vec<_> = (1..=MAX_MSGS + 1)
            .map(|i| msg(&i.to_string(), ""))
            .collect();
        let mut newest = messages.clone();
        merge_messages(&mut newest, vec![], false);
        assert_eq!(newest.len(), MAX_MSGS);
        assert_eq!(newest[0].id, "2");
        let mut oldest = messages;
        merge_messages(&mut oldest, vec![], true);
        assert_eq!(oldest.len(), MAX_MSGS);
        assert_eq!(oldest[0].id, "1");
    }

    #[test]
    fn rest_image_decode_resizes_and_rejects_invalid_data() {
        let image = image::DynamicImage::new_rgba8(3200, 100);
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        assert_eq!(
            decode_image(bytes.get_ref(), true).unwrap().size,
            [1280, 40]
        );
        assert_eq!(
            decode_image(bytes.get_ref(), false).unwrap().size,
            [3200, 100]
        );
        assert!(decode_image(b"not an image", true).is_err());
        let mut gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif);
            for v in [0u8, 255] {
                let buf = image::RgbaImage::from_pixel(4, 4, image::Rgba([v, v, v, 255]));
                enc.encode_frame(image::Frame::from_parts(
                    buf,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(50, 1),
                ))
                .unwrap();
            }
        }
        let frames = decode_animation(&gif).expect("animated gif");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].1, 50);
        assert!(matches!(decode_state(&gif), Ok(ImgState::Animated(_))));
    }

    #[test]
    fn rest_cache_bounds_failures_and_replacements() {
        let mut state = State::default();
        let icon_url = "https://cdn.discordapp.com/icons/12345/abcde.png?size=64".to_string();
        cache_image(&mut state, icon_url.clone(), ImgState::Failed);
        for i in 0..(IMAGE_CACHE_LIMIT + 50) {
            cache_image(&mut state, i.to_string(), ImgState::Failed);
        }
        assert_eq!(state.images.len(), IMAGE_CACHE_LIMIT);
        assert!(state.images.contains_key(&icon_url));
        let key = state.images.keys().next().unwrap().clone();
        cache_image(&mut state, key.clone(), ImgState::Failed);
        assert_eq!(state.images.len(), IMAGE_CACHE_LIMIT);
        assert!(state.images.contains_key(&key));
    }

    #[test]
    fn rest_send_json_reply_and_multipart() {
        let client = Client::new();
        let req = send_request(
            &client,
            "token",
            "123",
            "hello".into(),
            Some("456".into()),
            vec![],
        )
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(req.method(), Method::POST);
        assert_eq!(req.headers()["Authorization"], "token");
        let payload: Value =
            serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(payload["content"], "hello");
        assert_eq!(payload["message_reference"]["message_id"], "456");
        let upload = PendingUpload {
            filename: "test.png".into(),
            mime: "image/png".into(),
            bytes: vec![1, 2],
            preview: None,
        };
        let req = send_request(&client, "token", "123", "".into(), None, vec![upload])
            .unwrap()
            .build()
            .unwrap();
        assert!(req.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data; boundary="));
    }

    #[test]
    fn rest_clipboard_rejects_invalid_rgba_without_touching_os() {
        assert!(copy_rgba_image(0, 0, &[]).is_err());
        assert!(copy_rgba_image(1, 1, &[0; 3]).is_err());
        assert!(copy_rgba_image(usize::MAX, 2, &[]).is_err());
    }
}
