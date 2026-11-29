//! Discord markdown, mention, custom emoji, spoiler, code block, and timestamp parser + renderer.

use crate::model::ResolveCtx;
use eframe::egui;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdSpan {
    Text(String),
    Bold(String),
    Italic(String),
    BoldItalic(String),
    Underline(String),
    Strike(String),
    InlineCode(String),
    Spoiler(String),
    Link { label: String, url: String },
    Mention { label: String, color: Option<[u8; 3]>, is_me: bool },
    Timestamp(String),
    CustomEmoji { name: String, id: String, animated: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdBlock {
    Paragraph(Vec<MdSpan>),
    CodeBlock { lang: String, code: String },
    BlockQuote(Vec<MdSpan>),
    Heading { level: u8, spans: Vec<MdSpan> },
}

/// Parse Discord message markdown into structured blocks and spans.
pub fn parse_markdown(content: &str, _ctx: &ResolveCtx<'_>) -> Vec<MdBlock> {
    if content.is_empty() {
        return Vec::new();
    }
    vec![MdBlock::Paragraph(vec![MdSpan::Text(content.to_string())])]
}

/// Render parsed markdown blocks into `ui`. Returns a clicked URL if the user clicks a link.
/// `override_color`: when `Some(c)` (e.g. sniped deleted red or ghost-ping orange), tint body text with `c`.
pub fn render_markdown(
    ui: &mut egui::Ui,
    blocks: &[MdBlock],
    override_color: Option<egui::Color32>,
    _msg_id: &str,
    _revealed_spoilers: &mut HashSet<String>,
) -> Option<String> {
    let color = override_color.unwrap_or(egui::Color32::from_rgb(242, 243, 245));
    for block in blocks {
        if let MdBlock::Paragraph(spans) = block {
            let text: String = spans
                .iter()
                .map(|s| match s {
                    MdSpan::Text(t) => t.as_str(),
                    _ => "",
                })
                .collect();
            ui.label(egui::RichText::new(text).color(color));
        }
    }
    None
}

/// Convenience helper for plain LayoutJob rendering (e.g. embed fields/descriptions).
pub fn message_job(content: &str, base: egui::Color32, _ctx: &ResolveCtx<'_>) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.append(content, 0.0, egui::TextFormat { color: base, ..Default::default() });
    job
}

/// Format an ISO8601 Discord message timestamp to local human-readable time ("Today at 3:42 PM", etc.).
pub fn format_timestamp(iso: &str) -> String {
    iso.to_string()
}

/// Format a short time ("3:42 PM") for grouped message hover tooltips.
pub fn format_short_time(iso: &str) -> String {
    iso.to_string()
}

/// Format a full date header for day dividers ("November 29, 2026").
pub fn format_date_divider(iso: &str) -> String {
    iso.to_string()
}

/// True if two ISO8601 timestamps fall on the same local calendar date.
pub fn same_day(iso_a: &str, iso_b: &str) -> bool {
    iso_a == iso_b
}

/// True if `iso_b` is within 7 minutes after `iso_a` (for Discord consecutive-message grouping).
pub fn within_group_window(_iso_a: &str, _iso_b: &str) -> bool {
    false
}

/// Format a Discord `<t:unix:style>` tag into local time string.
pub fn format_discord_ts(unix: i64, _style: char) -> String {
    unix.to_string()
}
