//! Discord REST v9 worker, multipart uploads, image loader/cache, and OS clipboard/browser helpers.

use crate::gateway::parse_msg;
use crate::model::{Cmd, ImgState, Msg, PendingUpload, State, API_BASE, MAX_MSGS};
use eframe::egui;
use reqwest::{multipart, Client, Method, RequestBuilder};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Semaphore};

const IMAGE_CACHE_LIMIT: usize = 250;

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
    if downscale && (image.width() > 1600 || image.height() > 1600) {
        image = image.thumbnail(1600, 1600);
    }
    let rgba = image.to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        &rgba,
    ))
}

fn cache_image(state: &mut State, url: String, image: ImgState) {
    if !state.images.contains_key(&url) {
        while state.images.len() >= IMAGE_CACHE_LIMIT {
            let Some(key) = state.images.keys().next().cloned() else {
                break;
            };
            state.images.remove(&key);
        }
    }
    state.images.insert(url, image);
}

async fn download(http: &Client, url: &str) -> Result<Vec<u8>, String> {
    http.get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| e.to_string())
}

/// Run the background REST + image download + clipboard image worker loop.
pub async fn run_rest(
    token: String,
    st: Arc<Mutex<State>>,
    ctx: egui::Context,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
) {
    let http = Client::new();
    let img_sem = Arc::new(Semaphore::new(8));
    while let Some(cmd) = cmds.recv().await {
        match cmd {
            Cmd::Image(url) => {
                if st.lock().unwrap().images.contains_key(&url) {
                    continue;
                }
                let http = http.clone();
                let st = st.clone();
                let ctx = ctx.clone();
                let sem = img_sem.clone();
                tokio::spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    let result = download(&http, &url)
                        .await
                        .and_then(|bytes| decode_image(&bytes, true));
                    let image = match &result {
                        Ok(image) => ImgState::Ready(image.clone()),
                        Err(_) => ImgState::Failed,
                    };
                    cache_image(&mut st.lock().unwrap(), url, image);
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
                    st.lock().unwrap().set_toast(match &result {
                        Ok(()) => format!("Copied {label}"),
                        Err(e) => format!("Could not copy {label}: {e}"),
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
                        st.lock().unwrap().loading_older.insert(channel.clone());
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
                    let mut state = st.lock().unwrap();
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
                Cmd::Send {
                    channel_id,
                    content,
                    reply_to,
                    uploads,
                } => {
                    send_request(&http, &token, &channel_id, content, reply_to, uploads)?
                        .send()
                        .await
                        .map_err(|e| e.to_string())?
                        .error_for_status()
                        .map_err(|e| e.to_string())?;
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
                    st.lock().unwrap().own_deletes.insert(message_id.clone());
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
                        st.lock().unwrap().own_deletes.remove(&message_id);
                    }
                    result.map_err(|e| e.to_string())?;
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
                    st.lock().unwrap().dms.retain(|dm| dm.id != channel);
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
                Cmd::Image(_) | Cmd::CopyImageUrl { .. } => unreachable!(),
                _ => {}
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            st.lock().unwrap().status = format!("REST: {error}");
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
            [1600, 50]
        );
        assert_eq!(
            decode_image(bytes.get_ref(), false).unwrap().size,
            [3200, 100]
        );
        assert!(decode_image(b"not an image", true).is_err());
    }

    #[test]
    fn rest_cache_bounds_failures_and_replacements() {
        let mut state = State::default();
        for i in 0..300 {
            cache_image(&mut state, i.to_string(), ImgState::Failed);
        }
        assert_eq!(state.images.len(), IMAGE_CACHE_LIMIT);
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
