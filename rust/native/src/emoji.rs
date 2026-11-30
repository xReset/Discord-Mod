//! Standard (Unicode) emoji support: Twemoji image URLs, text segmentation, and `:shortcode:` expansion.

/// One piece of message text: plain text or a single standard emoji.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seg<'a> {
    Text(&'a str),
    Emoji(&'a str),
}

/// Twemoji PNG URL (Discord renders standard emoji with Twemoji).
pub fn twemoji_url(emoji: &str) -> String {
    let keep_fe0f = emoji.contains('\u{200D}');
    let code: Vec<String> = emoji
        .chars()
        .filter(|&c| keep_fe0f || c != '\u{FE0F}')
        .map(|c| format!("{:x}", c as u32))
        .collect();
    format!(
        "https://cdn.jsdelivr.net/gh/jdecked/twemoji@latest/assets/72x72/{}.png",
        code.join("-")
    )
}

/// Longest standard emoji at the start of `s`, in bytes.
fn emoji_prefix(s: &str) -> Option<usize> {
    let first = s.chars().next()?;
    // Plain ASCII and text-style symbols (©, ®, ™, digits) stay text unless part of a sequence.
    if (first.is_ascii() || matches!(first, '©' | '®' | '™'))
        && !s[first.len_utf8()..].starts_with('\u{FE0F}')
        && !s[first.len_utf8()..].starts_with('\u{20E3}')
    {
        return None;
    }
    let ends: Vec<usize> = s
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take(12)
        .collect();
    for &end in ends.iter().rev() {
        let cand = &s[..end];
        if emojis::get(cand).is_some() {
            // Absorb a trailing variation selector.
            let extra = if s[end..].starts_with('\u{FE0F}') {
                3
            } else {
                0
            };
            return Some(end + extra);
        }
    }
    None
}

/// Split text into plain runs and standard emoji.
pub fn segments(text: &str) -> Vec<Seg<'_>> {
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i < text.len() {
        if let Some(len) = emoji_prefix(&text[i..]) {
            if start < i {
                out.push(Seg::Text(&text[start..i]));
            }
            out.push(Seg::Emoji(&text[i..i + len]));
            i += len;
            start = i;
        } else {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    if start < text.len() {
        out.push(Seg::Text(&text[start..]));
    }
    out
}

/// True if `text` contains a standard emoji.
pub fn has_emoji(text: &str) -> bool {
    segments(text).iter().any(|s| matches!(s, Seg::Emoji(_)))
}

/// Replace `:shortcode:` with the Unicode emoji, leaving custom emoji tags (`<:name:id>`) alone.
pub fn expand_shortcodes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(':') {
        let after = &rest[open + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || "_+-".contains(c)))
            .unwrap_or(after.len());
        let in_tag = rest[..open].ends_with('<') || rest[..open].ends_with("<a");
        if name_len > 0 && after[name_len..].starts_with(':') && !in_tag {
            if let Some(e) = emojis::get_by_shortcode(&after[..name_len]) {
                out.push_str(&rest[..open]);
                out.push_str(e.as_str());
                rest = &after[name_len + 1..];
                continue;
            }
        }
        out.push_str(&rest[..open + 1]);
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Picker groups in Discord's order.
pub fn groups() -> impl Iterator<Item = (&'static str, emojis::Group)> {
    use emojis::Group::*;
    [
        ("PEOPLE", SmileysAndEmotion),
        ("PEOPLE & BODY", PeopleAndBody),
        ("NATURE", AnimalsAndNature),
        ("FOOD", FoodAndDrink),
        ("ACTIVITIES", Activities),
        ("TRAVEL", TravelAndPlaces),
        ("OBJECTS", Objects),
        ("SYMBOLS", Symbols),
        ("FLAGS", Flags),
    ]
    .into_iter()
}

/// Every standard emoji matching `query` by shortcode or name.
pub fn search(query: &str) -> Vec<&'static emojis::Emoji> {
    let q = query.trim().trim_matches(':').to_ascii_lowercase();
    emojis::iter()
        .filter(|e| q.is_empty() || e.name().contains(&q) || e.shortcodes().any(|s| s.contains(&q)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_text_and_emoji() {
        assert_eq!(
            segments("hi 👍🏽 ok ❤️"),
            vec![
                Seg::Text("hi "),
                Seg::Emoji("👍🏽"),
                Seg::Text(" ok "),
                Seg::Emoji("❤️")
            ]
        );
        assert_eq!(segments("a1 #© b"), vec![Seg::Text("a1 #© b")]);
        assert_eq!(segments("👨‍👩‍👧"), vec![Seg::Emoji("👨‍👩‍👧")]);
    }

    #[test]
    fn twemoji_codepoints() {
        assert!(twemoji_url("❤️").ends_with("/2764.png"));
        assert!(twemoji_url("👍🏽").ends_with("/1f44d-1f3fd.png"));
    }

    #[test]
    fn expands_shortcodes_but_not_custom_tags() {
        assert_eq!(
            expand_shortcodes("hi :smile: <:smile:123> a:b"),
            "hi 😄 <:smile:123> a:b"
        );
        assert_eq!(expand_shortcodes(":nope_x: :+1:"), ":nope_x: 👍");
    }
}
