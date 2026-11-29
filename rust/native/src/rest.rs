//! Discord REST v9 worker, multipart uploads, image loader/cache, and OS clipboard/browser helpers.

use crate::model::{Cmd, PendingUpload, State};
use eframe::egui;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Run the background REST + image download + clipboard image worker loop.
pub async fn run_rest(
    _token: String,
    _st: Arc<Mutex<State>>,
    _ctx: egui::Context,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
) {
    while cmds.recv().await.is_some() {}
}

/// Copy plain UTF-8 text to the system clipboard.
pub fn copy_text(_text: &str) -> Result<(), String> {
    Err("not implemented".into())
}

/// Copy an RGBA image to the system clipboard.
pub fn copy_rgba_image(_width: usize, _height: usize, _rgba: &[u8]) -> Result<(), String> {
    Err("not implemented".into())
}

/// Read an image currently on the system clipboard (for Ctrl+V image upload) as PNG bytes + preview.
pub fn read_clipboard_image() -> Option<PendingUpload> {
    None
}

/// Open an external URL in the user's default browser without flashing a console window.
pub fn open_url(_url: &str) {}
