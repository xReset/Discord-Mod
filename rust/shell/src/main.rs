#![windows_subsystem = "windows"]
//! O1: Discord web client in a Rust (tao + wry/WebView2) shell with the DiscordMod renderer injected.

use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

const RENDERER: &str = include_str!("../../../src/renderer/renderer.js");

fn main() -> wry::Result<()> {
    let event_loop = EventLoop::new();
    let window = WindowBuilder::new()
        .with_title("Discord (DCMod shell)")
        .with_inner_size(LogicalSize::new(1280.0, 800.0))
        .with_min_inner_size(LogicalSize::new(200.0, 150.0))
        .build(&event_loop)
        .expect("window");

    // Profile dir beside the exe keeps the login separate from Electron Discord.
    let data_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("webview-data")))
        .unwrap_or_else(|| "webview-data".into());
    let mut ctx = wry::WebContext::new(Some(data_dir));

    let _webview = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_url("https://discord.com/app")
        // Runs at document start in the main world, before Discord's webpack boots.
        .with_initialization_script(RENDERER)
        .build(&window)?;

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        if let Event::WindowEvent { event: WindowEvent::CloseRequested, .. } = event {
            *flow = ControlFlow::Exit;
        }
    });
}
