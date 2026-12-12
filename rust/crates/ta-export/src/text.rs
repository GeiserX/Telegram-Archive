use crate::{Value, array, string};
use regex::Regex;
use std::{cmp::Reverse, sync::LazyLock};

pub(crate) fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub fn safe_href(url: &str, allow_tg: bool) -> Option<&str> {
    let (scheme, _) = url.split_once("://")?;
    (scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || allow_tg && scheme.eq_ignore_ascii_case("tg"))
    .then_some(url)
}
fn anchor(url: &str) -> String {
    format!(
        r#"<a href="{}" target="_blank" rel="noopener noreferrer">"#,
        esc(url)
    )
}
pub(crate) fn link(url: &str, label: &str) -> String {
    format!("{}{}</a>", anchor(url), esc(label))
}
fn leaf(out: &mut String, s: &str, plain: bool) {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://\S+").unwrap());
    let mut start = 0;
    if !plain {
        for m in URL.find_iter(s) {
            out.push_str(&esc(&s[start..m.start()]));
            out.push_str(&link(m.as_str(), m.as_str()));
            start = m.end();
        }
    }
    out.push_str(&esc(&s[start..]));
}
fn tags(entity: &Value, raw: &str) -> (String, &'static str) {
    static EMAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[^\s@]+@[^\s@]+\.[^\s@]+$").unwrap());
    let (open, close) = match string(&entity["type"]) {
        "bold" => ("<strong>", "</strong>"),
        "italic" => ("<em>", "</em>"),
        "underline" => ("<u>", "</u>"),
        "strikethrough" => ("<s>", "</s>"),
        "code" => (r#"<code class="tg-code">"#, "</code>"),
        "pre" => (r#"<pre class="tg-pre"><code>"#, "</code></pre>"),
        "blockquote" => (r#"<blockquote class="tg-blockquote">"#, "</blockquote>"),
        "spoiler" => (r#"<span class="tg-spoiler" tabindex="0">"#, "</span>"),
        "mention" | "mention_name" => (r#"<span class="tg-mention">"#, "</span>"),
        "email" if EMAIL.is_match(raw) => {
            return (format!(r#"<a href="mailto:{}">"#, esc(raw)), "</a>");
        }
        "text_url" | "url" => {
            let href = if entity["type"] == "url" {
                safe_href(raw, false)
            } else {
                safe_href(string(&entity["url"]), true)
            };
            return href.map_or_else(Default::default, |s| (anchor(s), "</a>"));
        }
        _ => ("", ""),
    };
    (open.into(), close)
}

/// Offsets count UTF-16 units. Map both halves of a surrogate pair to
/// the same UTF-8 boundary. Close crossing spans at their parent's end.
pub fn render_text(raw: &str, entities: &Value) -> String {
    let mut out = String::new();
    if array(entities).is_empty() {
        leaf(&mut out, raw, false);
        return out;
    }
    let mut bytes = Vec::new();
    for (i, c) in raw.char_indices() {
        bytes.extend(std::iter::repeat_n(i, c.len_utf16()));
    }
    let len = bytes.len();
    bytes.push(raw.len());
    let slice = |a: usize, b: usize| &raw[bytes[a]..bytes[b]];
    let mut spans: Vec<_> = array(entities)
        .iter()
        .filter_map(|e| {
            let start = usize::try_from(e["offset"].as_u64()?).ok()?;
            let size = usize::try_from(e["length"].as_u64()?).ok()?;
            (start < len && size > 0).then_some((
                start,
                Reverse(start.saturating_add(size).min(len)),
                e,
            ))
        })
        .collect();
    spans.sort_by_key(|&(a, b, _)| (a, b));
    let mut stack = vec![(len, "", false)];
    let mut cursor = 0;
    for (start, Reverse(end), e) in spans {
        while stack.last().unwrap().0 <= start {
            let (stop, close, plain) = stack.pop().unwrap();
            leaf(&mut out, slice(cursor, stop), plain);
            out.push_str(close);
            cursor = stop;
        }
        let &(parent, _, plain) = stack.last().unwrap();
        let end = end.min(parent);
        leaf(&mut out, slice(cursor, start), plain);
        let (open, close) = tags(e, slice(start, end));
        out.push_str(&open);
        let plain = plain
            || matches!(
                string(&e["type"]),
                "code" | "pre" | "url" | "text_url" | "email"
            );
        stack.push((end, close, plain));
        cursor = start;
    }
    for (stop, close, plain) in stack.into_iter().rev() {
        leaf(&mut out, slice(cursor, stop), plain);
        out.push_str(close);
        cursor = stop;
    }
    out
}
