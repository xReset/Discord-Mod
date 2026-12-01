//! Discord markdown, mention, custom emoji, spoiler, code block, and timestamp parser + renderer.

use crate::model::ResolveCtx;
use chrono::{DateTime, Local, TimeZone};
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
    Link {
        label: String,
        url: String,
    },
    Mention {
        label: String,
        color: Option<[u8; 3]>,
        is_me: bool,
    },
    Timestamp(String),
    CustomEmoji {
        name: String,
        id: String,
        animated: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdBlock {
    Paragraph(Vec<MdSpan>),
    CodeBlock { lang: String, code: String },
    BlockQuote(Vec<MdSpan>),
    Heading { level: u8, spans: Vec<MdSpan> },
}

/// Parse Discord message markdown into structured blocks and spans.
pub fn parse_markdown(content: &str, ctx: &ResolveCtx<'_>) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut paragraph = String::new();
    let mut lines = content.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(fence) = line.strip_prefix("```") {
            flush_paragraph(&mut blocks, &mut paragraph, ctx);
            if let Some((code, _)) = fence.split_once("```") {
                blocks.push(MdBlock::CodeBlock {
                    lang: String::new(),
                    code: code.into(),
                });
                continue;
            }
            let mut code = Vec::new();
            for line in lines.by_ref() {
                if line.trim() == "```" {
                    break;
                }
                code.push(line);
            }
            blocks.push(MdBlock::CodeBlock {
                lang: fence.trim().into(),
                code: code.join("\n"),
            });
        } else if let Some(quote) = line
            .strip_prefix("> ")
            .or_else(|| (line == ">").then_some(""))
        {
            flush_paragraph(&mut blocks, &mut paragraph, ctx);
            blocks.push(MdBlock::BlockQuote(parse_spans(quote, ctx)));
        } else if let Some((level, text)) = [(3, "### "), (2, "## "), (1, "# ")]
            .into_iter()
            .find_map(|(level, prefix)| line.strip_prefix(prefix).map(|text| (level, text)))
        {
            flush_paragraph(&mut blocks, &mut paragraph, ctx);
            blocks.push(MdBlock::Heading {
                level,
                spans: parse_spans(text, ctx),
            });
        } else if line.is_empty() {
            flush_paragraph(&mut blocks, &mut paragraph, ctx);
        } else {
            if !paragraph.is_empty() {
                paragraph.push('\n');
            }
            paragraph.push_str(line);
        }
    }
    flush_paragraph(&mut blocks, &mut paragraph, ctx);
    blocks
}

fn flush_paragraph(blocks: &mut Vec<MdBlock>, text: &mut String, ctx: &ResolveCtx<'_>) {
    if !text.is_empty() {
        blocks.push(MdBlock::Paragraph(parse_spans(text, ctx)));
        text.clear();
    }
}

fn parse_spans(text: &str, ctx: &ResolveCtx<'_>) -> Vec<MdSpan> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let ch = rest.chars().next().unwrap();
        if ch == '\\' {
            if let Some(next) = rest[1..]
                .chars()
                .next()
                .filter(|c| c.is_ascii_punctuation())
            {
                plain.push(next);
                pos += 1 + next.len_utf8();
                continue;
            }
        }
        let mut found = None;
        // Code and spoilers are opaque: never parse mentions or formatting within them.
        for marker in ["`", "||", "***", "___", "**", "__", "~~", "*", "_"] {
            if let Some(after) = rest.strip_prefix(marker) {
                // Discord does not italicize underscores inside words.
                if marker == "_"
                    && pos > 0
                    && text[..pos]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_alphanumeric)
                {
                    continue;
                }
                if let Some(end) = after.find(marker).filter(|end| *end > 0) {
                    let value = after[..end].to_string();
                    let span = match marker {
                        "`" => MdSpan::InlineCode(value),
                        "||" => MdSpan::Spoiler(value),
                        "***" | "___" => MdSpan::BoldItalic(value),
                        "**" => MdSpan::Bold(value),
                        "__" => MdSpan::Underline(value),
                        "~~" => MdSpan::Strike(value),
                        _ => MdSpan::Italic(value),
                    };
                    found = Some((span, marker.len() * 2 + end));
                    break;
                }
            }
        }
        if found.is_none() && ch == '<' {
            if let Some(end) = rest.find('>') {
                let tag = &rest[1..end];
                found = parse_tag(tag, ctx).map(|span| (span, end + 1));
                if found.is_none() && tag.starts_with("https://") {
                    found = Some((
                        MdSpan::Link {
                            label: tag.into(),
                            url: tag.into(),
                        },
                        end + 1,
                    ));
                }
            }
        }
        if found.is_none() && rest.starts_with("https://") {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let url = rest[..end].trim_end_matches(['.', ',', '!', '?', ';', ':', '>', '"']);
            let mut end = url.len();
            // Keep balanced parentheses in URLs, but not surrounding prose punctuation.
            while rest[..end].ends_with(')')
                && rest[..end].matches(')').count() > rest[..end].matches('(').count()
            {
                end -= 1;
            }
            found = Some((
                MdSpan::Link {
                    label: rest[..end].into(),
                    url: rest[..end].into(),
                },
                end,
            ));
        }
        if found.is_none() {
            for mention in ["@everyone", "@here"] {
                if rest.starts_with(mention)
                    && (pos == 0
                        || !text[..pos]
                            .chars()
                            .next_back()
                            .is_some_and(|c| c.is_alphanumeric() || c == '_'))
                    && !rest[mention.len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_')
                {
                    found = Some((
                        MdSpan::Mention {
                            label: mention.into(),
                            color: None,
                            is_me: true,
                        },
                        mention.len(),
                    ));
                    break;
                }
            }
        }
        if let Some((span, consumed)) = found {
            if !plain.is_empty() {
                spans.push(MdSpan::Text(std::mem::take(&mut plain)));
            }
            spans.push(span);
            pos += consumed;
        } else {
            plain.push(ch);
            pos += ch.len_utf8();
        }
    }
    if !plain.is_empty() {
        spans.push(MdSpan::Text(plain));
    }
    spans
}

fn parse_tag(tag: &str, ctx: &ResolveCtx<'_>) -> Option<MdSpan> {
    fn valid_id(id: &str) -> bool {
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
    }
    if let Some(id) = tag.strip_prefix("@&").filter(|id| valid_id(id)) {
        let role = ctx.roles.get(id);
        return Some(MdSpan::Mention {
            label: format!("@{}", role.map_or(id, |r| r.0.as_str())),
            color: role.and_then(|r| r.1),
            is_me: false,
        });
    }
    if let Some(id) = tag
        .strip_prefix('@')
        .map(|id| id.strip_prefix('!').unwrap_or(id))
        .filter(|id| valid_id(id))
    {
        return Some(MdSpan::Mention {
            label: format!("@{}", ctx.users.get(id).map_or(id, String::as_str)),
            color: None,
            is_me: ctx.me_id == Some(id),
        });
    }
    if let Some(id) = tag.strip_prefix('#').filter(|id| valid_id(id)) {
        return Some(MdSpan::Mention {
            label: format!("#{}", ctx.channels.get(id).map_or(id, String::as_str)),
            color: None,
            is_me: false,
        });
    }
    if let Some(emoji) = tag.strip_prefix("a:").or_else(|| tag.strip_prefix(':')) {
        let (name, id) = emoji.split_once(':')?;
        if !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && valid_id(id)
        {
            return Some(MdSpan::CustomEmoji {
                name: name.into(),
                id: id.into(),
                animated: tag.starts_with("a:"),
            });
        }
    }
    if let Some(ts) = tag.strip_prefix("t:") {
        let (unix, style) = ts.split_once(':').unwrap_or((ts, "f"));
        if style.len() == 1 && "tTdDfFR".contains(style) {
            let unix = unix.parse().ok()?;
            Local.timestamp_opt(unix, 0).single()?;
            return Some(MdSpan::Timestamp(format_discord_ts(
                unix,
                style.chars().next()?,
            )));
        }
    }
    None
}

fn span_text(span: &MdSpan) -> String {
    match span {
        MdSpan::Text(s)
        | MdSpan::Bold(s)
        | MdSpan::Italic(s)
        | MdSpan::BoldItalic(s)
        | MdSpan::Underline(s)
        | MdSpan::Strike(s)
        | MdSpan::InlineCode(s)
        | MdSpan::Spoiler(s)
        | MdSpan::Timestamp(s) => s.clone(),
        MdSpan::Link { label, .. } | MdSpan::Mention { label, .. } => label.clone(),
        MdSpan::CustomEmoji { name, .. } => format!(":{name}:"),
    }
}

fn span_format(span: &MdSpan, base: egui::Color32, size: f32) -> egui::TextFormat {
    let mut format = egui::TextFormat {
        font_id: egui::FontId::proportional(size),
        color: base,
        ..Default::default()
    };
    match span {
        MdSpan::Italic(_) | MdSpan::BoldItalic(_) => format.italics = true,
        MdSpan::Underline(_) => format.underline = egui::Stroke::new(1.0, base),
        MdSpan::Strike(_) => format.strikethrough = egui::Stroke::new(1.0, base),
        MdSpan::InlineCode(_) => {
            format.font_id = egui::FontId::monospace(size);
            format.background = egui::Color32::from_rgb(30, 31, 34);
        }
        MdSpan::Mention { color, is_me, .. } => {
            // Discord: blurple pill for users/channels; role mentions use the role color.
            let _ = is_me;
            match *color {
                Some([r, g, b]) => {
                    format.color = egui::Color32::from_rgb(r, g, b);
                    format.background = egui::Color32::from_rgba_unmultiplied(r, g, b, 38);
                }
                None => {
                    format.color = crate::theme::MENTION_TEXT;
                    format.background = crate::theme::MENTION_PILL_BG;
                }
            }
        }
        MdSpan::Link { .. } => {
            format.color = egui::Color32::from_rgb(0, 168, 252);
            format.underline = egui::Stroke::new(1.0, format.color);
        }
        MdSpan::Timestamp(_) => format.background = egui::Color32::from_rgb(65, 66, 72),
        _ => {}
    }
    format
}

fn append_span(job: &mut egui::text::LayoutJob, span: &MdSpan, base: egui::Color32, size: f32) {
    let format = span_format(span, base, size);
    let text = span_text(span);
    job.append(&text, 0.0, format);
    // LayoutJob has no font weight; distinguish emphasis with letter spacing.
    if matches!(span, MdSpan::Bold(_) | MdSpan::BoldItalic(_)) {
        if let Some(section) = job.sections.last_mut() {
            section.format.extra_letter_spacing = 0.3;
        }
    }
}

/// Render parsed markdown blocks into `ui`. Returns a clicked URL if the user clicks a link.
/// `override_color`: when `Some(c)` (e.g. sniped deleted red or ghost-ping orange), tint body text with `c`.
pub fn render_markdown(
    ui: &mut egui::Ui,
    blocks: &[MdBlock],
    override_color: Option<egui::Color32>,
    msg_id: &str,
    revealed_spoilers: &mut HashSet<String>,
    tex: &mut dyn FnMut(&str) -> Option<egui::TextureId>,
) -> Option<String> {
    let color = override_color.unwrap_or(egui::Color32::from_rgb(242, 243, 245));
    let mut clicked = None;
    let mut spoiler_idx = 0;
    for block in blocks {
        let (spans, size) = match block {
            MdBlock::CodeBlock { lang, code } => {
                egui::Frame::new()
                    .fill(crate::theme::BG_CODE)
                    .inner_margin(8.0)
                    .show(ui, |ui| {
                        if !lang.is_empty() {
                            ui.label(egui::RichText::new(lang).small().color(color));
                        }
                        ui.label(egui::RichText::new(code).monospace().color(color));
                    });
                continue;
            }
            MdBlock::Heading { level, spans } => (
                spans,
                match level {
                    1 => 24.0,
                    2 => 20.0,
                    _ => 17.0,
                },
            ),
            MdBlock::Paragraph(spans) | MdBlock::BlockQuote(spans) => (spans, 14.0),
        };
        // Discord "jumbo" emoji: a message of only emoji (up to 30) renders them at 48px.
        let jumbo = blocks.len() == 1 && {
            let mut count = 0;
            let only = spans.iter().all(|sp| match sp {
                MdSpan::CustomEmoji { .. } => {
                    count += 1;
                    true
                }
                MdSpan::Text(t) => crate::emoji::segments(t).iter().all(|seg| match seg {
                    crate::emoji::Seg::Emoji(_) => {
                        count += 1;
                        true
                    }
                    crate::emoji::Seg::Text(t) => t.trim().is_empty(),
                }),
                _ => false,
            });
            only && (1..=30).contains(&count)
        };
        let emoji_size = if jumbo {
            48.0
        } else {
            (size * 1.45_f32).max(20.0)
        };
        ui.horizontal_wrapped(|ui| {
            // No gaps between spans or wrapped lines, so a drag anywhere on the text selects it.
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            if matches!(block, MdBlock::BlockQuote(_)) {
                ui.label(egui::RichText::new("▎ ").color(color));
            }
            for span in spans {
                if let MdSpan::CustomEmoji { name, id, animated } = span {
                    let ext = if *animated { "gif" } else { "png" };
                    let url = format!("https://cdn.discordapp.com/emojis/{id}.{ext}?size=96");
                    draw_emoji(ui, &url, &format!(":{name}:"), emoji_size, color, tex);
                    continue;
                }
                let splittable = matches!(
                    span,
                    MdSpan::Text(_)
                        | MdSpan::Bold(_)
                        | MdSpan::Italic(_)
                        | MdSpan::BoldItalic(_)
                        | MdSpan::Underline(_)
                        | MdSpan::Strike(_)
                );
                if splittable && crate::emoji::has_emoji(&span_text(span)) {
                    let text = span_text(span);
                    for seg in crate::emoji::segments(&text) {
                        match seg {
                            crate::emoji::Seg::Emoji(e) => draw_emoji(
                                ui,
                                &crate::emoji::twemoji_url(e),
                                e,
                                emoji_size,
                                color,
                                tex,
                            ),
                            crate::emoji::Seg::Text(t) => {
                                render_text_span(ui, &with_text(span, t), color, size, &mut clicked)
                            }
                        }
                    }
                    continue;
                }
                if let MdSpan::Spoiler(text) = span {
                    let key = format!("{msg_id}:{spoiler_idx}");
                    spoiler_idx += 1;
                    let revealed = revealed_spoilers.contains(&key);
                    let mut job = egui::text::LayoutJob::default();
                    let mut format = span_format(span, color, size);
                    format.background = crate::theme::BG_CODE;
                    if !revealed {
                        format.color = format.background;
                    }
                    job.append(text, 0.0, format);
                    if ui
                        .add(egui::Label::new(job).sense(egui::Sense::click()))
                        .clicked()
                    {
                        if revealed {
                            revealed_spoilers.remove(&key);
                        } else {
                            revealed_spoilers.insert(key);
                        }
                    }
                } else {
                    render_text_span(ui, span, color, size, &mut clicked);
                }
            }
        });
    }
    clicked
}

fn render_text_span(
    ui: &mut egui::Ui,
    span: &MdSpan,
    color: egui::Color32,
    size: f32,
    clicked: &mut Option<String>,
) {
    if matches!(span, MdSpan::Bold(_) | MdSpan::BoldItalic(_)) {
        let mut text = egui::RichText::new(span_text(span))
            .strong()
            .size(size)
            .color(color);
        if matches!(span, MdSpan::BoldItalic(_)) {
            text = text.italics();
        }
        ui.label(text);
    } else {
        let mut job = egui::text::LayoutJob::default();
        append_span(&mut job, span, color, size);
        let is_link = matches!(span, MdSpan::Link { .. });
        let response = ui.add(egui::Label::new(job).sense(if is_link {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        }));
        if let MdSpan::Link { url, .. } = span {
            if response
                .on_hover_text(url)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                *clicked = Some(url.clone());
            }
        }
    }
}

fn with_text(span: &MdSpan, t: &str) -> MdSpan {
    let t = t.to_string();
    match span {
        MdSpan::Bold(_) => MdSpan::Bold(t),
        MdSpan::Italic(_) => MdSpan::Italic(t),
        MdSpan::BoldItalic(_) => MdSpan::BoldItalic(t),
        MdSpan::Underline(_) => MdSpan::Underline(t),
        MdSpan::Strike(_) => MdSpan::Strike(t),
        _ => MdSpan::Text(t),
    }
}

/// Draw one emoji image inline; falls back to its text while the image loads or if it fails.
pub fn draw_emoji(
    ui: &mut egui::Ui,
    url: &str,
    alt: &str,
    size: f32,
    color: egui::Color32,
    tex: &mut dyn FnMut(&str) -> Option<egui::TextureId>,
) {
    match tex(url) {
        Some(id) => {
            ui.add_space(1.0);
            ui.add(egui::Image::new((id, egui::vec2(size, size))))
                .on_hover_text(alt);
            ui.add_space(1.0);
        }
        None => {
            ui.label(egui::RichText::new(alt).size(size * 0.8).color(color));
        }
    }
}

#[cfg(test)]
/// Convenience helper for plain LayoutJob rendering (e.g. embed fields/descriptions).
pub fn message_job(
    content: &str,
    base: egui::Color32,
    ctx: &ResolveCtx<'_>,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for (idx, block) in parse_markdown(content, ctx).iter().enumerate() {
        if idx > 0 {
            job.append(
                "\n",
                0.0,
                egui::TextFormat {
                    color: base,
                    ..Default::default()
                },
            );
        }
        let spans = match block {
            MdBlock::CodeBlock { code, .. } => {
                append_span(&mut job, &MdSpan::InlineCode(code.clone()), base, 14.0);
                continue;
            }
            MdBlock::Paragraph(spans)
            | MdBlock::BlockQuote(spans)
            | MdBlock::Heading { spans, .. } => spans,
        };
        for span in spans {
            if let MdSpan::Spoiler(text) = span {
                append_span(
                    &mut job,
                    &MdSpan::Text("█".repeat(text.chars().count())),
                    base,
                    14.0,
                );
            } else {
                append_span(&mut job, span, base, 14.0);
            }
        }
    }
    job
}

fn local_timestamp(iso: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|dt| dt.with_timezone(&Local))
}

/// Format an ISO8601 Discord message timestamp to local human-readable time ("Today at 3:42 PM", etc.).
pub fn format_timestamp(iso: &str) -> String {
    let Some(dt) = local_timestamp(iso) else {
        return iso.into();
    };
    let today = Local::now().date_naive();
    let day = if dt.date_naive() == today {
        "Today".into()
    } else if Some(dt.date_naive()) == today.pred_opt() {
        "Yesterday".into()
    } else {
        dt.format("%m/%d/%Y").to_string()
    };
    format!("{day} at {}", dt.format("%-I:%M %p"))
}

/// Format a short time ("3:42 PM") for grouped message hover tooltips.
pub fn format_short_time(iso: &str) -> String {
    local_timestamp(iso).map_or_else(|| iso.into(), |dt| dt.format("%-I:%M %p").to_string())
}

/// Format a full date header for day dividers ("November 29, 2026").
pub fn format_date_divider(iso: &str) -> String {
    local_timestamp(iso).map_or_else(|| iso.into(), |dt| dt.format("%B %-d, %Y").to_string())
}

/// True if two ISO8601 timestamps fall on the same local calendar date.
pub fn same_day(iso_a: &str, iso_b: &str) -> bool {
    match (local_timestamp(iso_a), local_timestamp(iso_b)) {
        (Some(a), Some(b)) => a.date_naive() == b.date_naive(),
        _ => false,
    }
}

/// True if `iso_b` is within 7 minutes after `iso_a` (for Discord consecutive-message grouping).
pub fn within_group_window(iso_a: &str, iso_b: &str) -> bool {
    match (local_timestamp(iso_a), local_timestamp(iso_b)) {
        (Some(a), Some(b)) => b >= a && b.signed_duration_since(a) <= chrono::Duration::minutes(7),
        _ => false,
    }
}

/// Format a Discord `<t:unix:style>` tag into local time string.
pub fn format_discord_ts(unix: i64, style: char) -> String {
    let Some(dt) = Local.timestamp_opt(unix, 0).single() else {
        return unix.to_string();
    };
    if style == 'R' {
        let seconds = dt.signed_duration_since(Local::now()).num_seconds();
        let magnitude = seconds.unsigned_abs();
        let (amount, unit) = match magnitude {
            0..=59 => (magnitude, "second"),
            60..=3599 => (magnitude / 60, "minute"),
            3600..=86399 => (magnitude / 3600, "hour"),
            86400..=2591999 => (magnitude / 86400, "day"),
            2592000..=31535999 => (magnitude / 2592000, "month"),
            _ => (magnitude / 31536000, "year"),
        };
        let duration = format!("{amount} {unit}{}", if amount == 1 { "" } else { "s" });
        return if seconds > 0 {
            format!("in {duration}")
        } else {
            format!("{duration} ago")
        };
    }
    dt.format(match style {
        't' => "%-I:%M %p",
        'T' => "%-I:%M:%S %p",
        'd' => "%m/%d/%Y",
        'D' => "%B %-d, %Y",
        'F' => "%A, %B %-d, %Y %-I:%M %p",
        _ => "%B %-d, %Y %-I:%M %p",
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn markdown_inline_styles_and_unicode() {
        let ctx = ResolveCtx::empty();
        assert_eq!(
            parse_spans(
                "é **bold** *ital* _ic_ ***both*** __under__ ~~gone~~ `code` ||secret||",
                &ctx
            ),
            vec![
                MdSpan::Text("é ".into()),
                MdSpan::Bold("bold".into()),
                MdSpan::Text(" ".into()),
                MdSpan::Italic("ital".into()),
                MdSpan::Text(" ".into()),
                MdSpan::Italic("ic".into()),
                MdSpan::Text(" ".into()),
                MdSpan::BoldItalic("both".into()),
                MdSpan::Text(" ".into()),
                MdSpan::Underline("under".into()),
                MdSpan::Text(" ".into()),
                MdSpan::Strike("gone".into()),
                MdSpan::Text(" ".into()),
                MdSpan::InlineCode("code".into()),
                MdSpan::Text(" ".into()),
                MdSpan::Spoiler("secret".into()),
            ]
        );
        assert_eq!(
            parse_spans(r"\*literal\* snake_case_word **open", &ctx),
            vec![MdSpan::Text("*literal* snake_case_word **open".into())]
        );
        assert_eq!(
            parse_spans("`**raw** <@1>`", &ctx),
            vec![MdSpan::InlineCode("**raw** <@1>".into())]
        );
    }

    #[test]
    fn markdown_blocks_and_fences() {
        let blocks = parse_markdown(
            "# One\n## Two\n### Three\n> **quote**\n```rust\nlet a = `x`;\n```\na\nb\n\nc",
            &ResolveCtx::empty(),
        );
        assert_eq!(blocks.len(), 7);
        assert_eq!(
            blocks[0],
            MdBlock::Heading {
                level: 1,
                spans: vec![MdSpan::Text("One".into())]
            }
        );
        assert_eq!(
            blocks[3],
            MdBlock::BlockQuote(vec![MdSpan::Bold("quote".into())])
        );
        assert_eq!(
            blocks[4],
            MdBlock::CodeBlock {
                lang: "rust".into(),
                code: "let a = `x`;".into()
            }
        );
        assert_eq!(
            blocks[5],
            MdBlock::Paragraph(vec![MdSpan::Text("a\nb".into())])
        );
        assert!(parse_markdown("", &ResolveCtx::empty()).is_empty());
        assert_eq!(
            parse_markdown("```\nunclosed", &ResolveCtx::empty()),
            vec![MdBlock::CodeBlock {
                lang: "".into(),
                code: "unclosed".into()
            }]
        );
    }

    #[test]
    fn markdown_mentions_emoji_links_and_timestamps() {
        let users = HashMap::from([("1".into(), "Alice".into())]);
        let channels = HashMap::from([("2".into(), "general".into())]);
        let roles = HashMap::from([("3".into(), ("Mod".into(), Some([1, 2, 3])))]);
        let ctx = ResolveCtx {
            users: &users,
            channels: &channels,
            roles: &roles,
            me_id: Some("1"),
        };
        assert_eq!(
            parse_tag("@!1", &ctx),
            Some(MdSpan::Mention {
                label: "@Alice".into(),
                color: None,
                is_me: true
            })
        );
        assert_eq!(parse_tag("@1", &ctx), parse_tag("@!1", &ctx));
        assert_eq!(
            parse_tag("#2", &ctx),
            Some(MdSpan::Mention {
                label: "#general".into(),
                color: None,
                is_me: false
            })
        );
        assert_eq!(
            parse_tag("@&3", &ctx),
            Some(MdSpan::Mention {
                label: "@Mod".into(),
                color: Some([1, 2, 3]),
                is_me: false
            })
        );
        assert_eq!(
            parse_tag("@99", &ctx),
            Some(MdSpan::Mention {
                label: "@99".into(),
                color: None,
                is_me: false
            })
        );
        assert_eq!(
            parse_tag("a:dance:123", &ctx),
            Some(MdSpan::CustomEmoji {
                name: "dance".into(),
                id: "123".into(),
                animated: true
            })
        );
        assert_eq!(
            parse_tag(":wave:123", &ctx),
            Some(MdSpan::CustomEmoji {
                name: "wave".into(),
                id: "123".into(),
                animated: false
            })
        );
        for style in "tTdDfFR".chars() {
            assert!(matches!(
                parse_tag(&format!("t:1700000000:{style}"), &ctx),
                Some(MdSpan::Timestamp(_))
            ));
        }
        for tag in ["@", "@!bad", "t:999999999999999999:F", "t:1:bad", "a:x:no"] {
            assert_eq!(parse_tag(tag, &ctx), None);
        }
        assert!(matches!(
            &parse_spans("@everyone @here", &ctx)[0],
            MdSpan::Mention { .. }
        ));
        assert_eq!(
            parse_spans("@hereafter", &ctx),
            vec![MdSpan::Text("@hereafter".into())]
        );
        assert_eq!(
            parse_spans("(https://example.com/a(b)).", &ctx),
            vec![
                MdSpan::Text("(".into()),
                MdSpan::Link {
                    label: "https://example.com/a(b)".into(),
                    url: "https://example.com/a(b)".into()
                },
                MdSpan::Text(").".into())
            ]
        );
    }

    #[test]
    fn markdown_time_helpers() {
        let a = "2026-11-29T12:00:00Z";
        assert!(same_day(a, "2026-11-29T13:00:00+01:00"));
        assert!(within_group_window(a, "2026-11-29T12:07:00Z"));
        assert!(!within_group_window(a, "2026-11-29T12:07:00.001Z"));
        assert!(!within_group_window(a, "2026-11-29T11:59:59Z"));
        assert!(!same_day("invalid", "invalid"));
        assert!(!within_group_window(a, "invalid"));
        assert_eq!(format_timestamp("invalid"), "invalid");
        assert_eq!(format_short_time("invalid"), "invalid");
        assert_eq!(format_date_divider("invalid"), "invalid");
        let dt = local_timestamp(a).unwrap();
        assert_eq!(format_short_time(a), dt.format("%-I:%M %p").to_string());
        assert_eq!(format_date_divider(a), dt.format("%B %-d, %Y").to_string());
        assert!(format_timestamp(&Local::now().to_rfc3339()).starts_with("Today at "));
        assert!(format_discord_ts(Local::now().timestamp() + 7200, 'R').starts_with("in "));
        assert!(format_discord_ts(Local::now().timestamp() - 7200, 'R').ends_with(" ago"));
    }

    #[test]
    fn markdown_renderer_interactions() {
        let ctx = egui::Context::default();
        let blocks = parse_markdown("||secret||", &ResolveCtx::empty());
        let mut revealed = HashSet::new();
        let mut target = egui::Pos2::ZERO;
        let mut draw =
            |input: egui::RawInput, blocks: &[MdBlock], revealed: &mut HashSet<String>| {
                let mut clicked = None;
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        target = ui.cursor().min + egui::vec2(5.0, 5.0);
                        clicked = render_markdown(
                            ui,
                            blocks,
                            Some(egui::Color32::RED),
                            "msg",
                            revealed,
                            &mut |_| None,
                        );
                    });
                });
                (clicked, target)
            };
        let (_, pos) = draw(egui::RawInput::default(), &blocks, &mut revealed);
        let pointer = |pressed| egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        draw(pointer(true), &blocks, &mut revealed);
        draw(pointer(false), &blocks, &mut revealed);
        assert!(revealed.contains("msg:0"));
        draw(pointer(true), &blocks, &mut revealed);
        draw(pointer(false), &blocks, &mut revealed);
        assert!(revealed.is_empty());
        let links = parse_markdown("https://example.com", &ResolveCtx::empty());
        draw(egui::RawInput::default(), &links, &mut revealed);
        draw(pointer(true), &links, &mut revealed);
        let (clicked, _) = draw(pointer(false), &links, &mut revealed);
        assert_eq!(clicked.as_deref(), Some("https://example.com"));
        let all = parse_markdown("# Title\n> quote\n```rs\ncode\n```\n**b** ***bi*** _i_ __u__ ~~s~~ `c` <@1> <:x:1> <t:1>", &ResolveCtx::empty());
        draw(egui::RawInput::default(), &all, &mut revealed);
    }

    #[test]
    fn markdown_job_formats_and_hides_spoilers() {
        let base = egui::Color32::RED;
        let job = message_job(
            "**bold** `code` ||secret|| <:wave:12>",
            base,
            &ResolveCtx::empty(),
        );
        assert_eq!(job.text, "bold code ██████ :wave:");
        assert!(job.sections.iter().all(|s| s.format.color == base));
        assert!(job
            .sections
            .iter()
            .any(|s| s.format.font_id.family == egui::FontFamily::Monospace));
    }
}
