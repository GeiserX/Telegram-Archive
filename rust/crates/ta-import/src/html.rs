//! Translate ordered Desktop HTML pages into the same records as a JSON export.
//! The caller owns control-file discovery and all filesystem access.

use std::sync::LazyLock;

use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde_json::{Value, json};

// Compile each fixed selector once, outside the per-message work.
macro_rules! selector {
    ($css:literal) => {{
        static SELECTOR: LazyLock<Selector> =
            LazyLock::new(|| Selector::parse($css).expect("valid Desktop selector"));
        &*SELECTOR
    }};
}

pub(crate) fn parse(pages: &[String]) -> crate::Result<(String, Vec<Value>)> {
    let mut title = String::from("Unknown");
    let mut messages = Vec::new();
    let mut sender = String::new();
    for page in pages {
        let doc = Html::parse_document(page);
        if title == "Unknown"
            && let Some(header) = doc
                .select(selector!(".page_header .text.bold"))
                .next()
                .or_else(|| doc.select(selector!(".page_header .content .text")).next())
        {
            title = stripped(header);
        }

        for block in doc.select(selector!("div.message")) {
            let Some(suffix) = block.attr("id").filter(|id| id.starts_with("message")) else {
                continue;
            };
            // A block the parser cannot read is still a message. Pass it on
            // without a date, so the importer counts it as rejected and the
            // sync cursor cannot move past it. A null ID holds the cursor
            // entirely. Telegram IDs are positive: day separators have
            // negative IDs and are never messages, with or without a body.
            let Some(id) = message_id(suffix) else {
                messages.push(json!({"id": null}));
                continue;
            };
            if id <= 0 {
                continue;
            }
            let Some(body) = block.select(selector!(".body")).next() else {
                messages.push(json!({"id": id}));
                continue;
            };
            let service = has_class(block, "service");
            let mut date = body.select(selector!(".date")).next();
            if service && date.is_none() {
                date = block.select(selector!(".date")).next();
            }
            let date = date.and_then(|el| html_date(el.attr("title")?));
            if service {
                messages.push(json!({
                    "id": id, "type": "service", "date": date,
                    "text": text_content(body, Some(" ")), "action": "custom_action",
                }));
                continue;
            }

            // Both joined and ordinary messages inherit across pages and service rows.
            if let Some(name) = direct_div(body, "from_name") {
                sender = stripped(name);
                if let Some(pos) = sender.find(" via @").filter(|&pos| pos > 0) {
                    sender.truncate(sender[..pos].trim_end().len());
                }
            }
            let text = direct_div(body, "text")
                .map(|el| text_content(el, None))
                .unwrap_or_default();
            let reply = body
                .select(selector!(".reply_to"))
                .next()
                .and_then(reply_id);
            let forwarded = body
                .select(selector!(".forwarded"))
                .next()
                .and_then(|el| el.select(selector!(".from_name")).next())
                .map(stripped);
            let mut message = json!({
                "id": id, "type": "message", "date": date, "from": sender, "text": text,
                "reply_to_message_id": reply, "forwarded_from": forwarded,
            });
            add_media(body, &mut message);
            messages.push(message);
        }
    }
    Ok((title, messages))
}

fn message_id(id: &str) -> Option<i64> {
    let suffix = id.strip_prefix("message")?.trim();
    if !suffix.contains('_') {
        return suffix.parse().ok();
    }
    // Python int() permits single underscores between decimal digits.
    static INTEGER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[+-]?[0-9]+(?:_[0-9]+)+$").unwrap());
    if !INTEGER.is_match(suffix) {
        return None;
    }
    suffix.replace('_', "").parse().ok()
}

fn has_class(el: ElementRef<'_>, class: &str) -> bool {
    el.value().classes().any(|name| name == class)
}

fn direct_div<'a>(body: ElementRef<'a>, class: &str) -> Option<ElementRef<'a>> {
    body.child_elements()
        .find(|el| el.value().name() == "div" && has_class(*el, class))
}

fn stripped(el: ElementRef<'_>) -> String {
    text_content(el, Some(""))
}

/// BeautifulSoup strips each text node separately for labels and service text.
/// Only regular message text replaces breaks and retains surrounding whitespace.
fn text_content(el: ElementRef<'_>, separator: Option<&str>) -> String {
    let mut result = String::new();
    // Carry whitespace mode down the tree without recursion or repeated
    // ancestor scans for deeply nested inline formatting.
    let mut stack = vec![(el.children(), false)];
    while let Some((children, preserve)) = stack.last_mut() {
        let Some(node) = children.next() else {
            stack.pop();
            continue;
        };
        let preserve = *preserve;
        if let Some(tag) = node.value().as_element() {
            match tag.name() {
                "script" | "style" | "template" => {}
                "br" if separator.is_none() => result.push('\n'),
                "pre" | "textarea" => stack.push((node.children(), true)),
                _ => stack.push((node.children(), preserve)),
            }
            continue;
        }
        let Some(text) = node.value().as_text() else {
            continue;
        };
        if let Some(join) = separator {
            let part = text.trim();
            if !part.is_empty() {
                if !result.is_empty() {
                    result.push_str(join);
                }
                result.push_str(part);
            }
        } else if !preserve && text.bytes().all(|b| b.is_ascii_whitespace()) {
            // html.parser collapses whitespace-only runs between tags.
            result.push(if text.contains('\n') { '\n' } else { ' ' });
        } else {
            result.push_str(text);
        }
    }
    result
}

fn html_date(title: &str) -> Option<String> {
    static OFFSET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^UTC[+-](?:(?:0\d|1[0-3]):[0-5]\d|14:00)$").unwrap());
    let mut fields = title.split_whitespace();
    let mut date = fields.next()?.split('.');
    let (day, month, year) = (date.next()?, date.next()?, date.next()?);
    if date.next().is_some() {
        return None;
    }
    let time = fields.next()?;
    let offset = fields
        .next()
        .filter(|s| OFFSET.is_match(s))
        .and_then(|s| s.strip_prefix("UTC"))
        .unwrap_or_default();
    Some(format!("{year}-{month}-{day}T{time}{offset}"))
}

fn reply_id(reply: ElementRef<'_>) -> Option<i64> {
    static REPLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"go_to_message(\d+)").unwrap());
    let link = reply.select(selector!("a[href]")).next()?;
    REPLY.captures(link.attr("href")?)?[1].parse().ok()
}

fn duration(description: &str) -> Option<u64> {
    static DURATION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\d+):(\d{2})(?::(\d{2}))?").unwrap());
    let parts = DURATION.captures(description)?;
    let mut total = parts[1].parse::<u64>().ok()?;
    for field in parts.iter().skip(2).flatten() {
        total = total
            .checked_mul(60)?
            .checked_add(field.as_str().parse().ok()?)?;
    }
    Some(total)
}

fn media_href(link: ElementRef<'_>) -> Option<&str> {
    let href = link.value().attr("href")?;
    (!href.is_empty() && !href.starts_with('#') && !href.starts_with("http")).then_some(href)
}

fn folder_type(href: &str) -> &'static str {
    match href.split_once('/').map(|(folder, _)| folder) {
        Some("photos" | "images") => "photo",
        Some("video_files") => "video_file",
        Some("voice_messages") => "voice_message",
        Some("round_video_messages") => "video_message",
        Some("stickers") => "sticker",
        _ => "",
    }
}

fn media_type(media: ElementRef<'_>) -> Option<&'static str> {
    // Priority follows Desktop's class map, regardless of attribute order.
    [
        ("media_photo", "photo"),
        ("media_video", "video_file"),
        ("media_voice_message", "voice_message"),
        ("media_audio_file", "audio_file"),
        ("media_video_message", "video_message"),
        ("media_animation", "animation"),
        ("media_sticker", "sticker"),
    ]
    .into_iter()
    .find_map(|(class, kind)| has_class(media, class).then_some(kind))
}

fn add_media(body: ElementRef<'_>, message: &mut Value) {
    if let Some(href) = body
        .select(selector!("a.photo_wrap"))
        .next()
        .and_then(media_href)
    {
        message["photo"] = href.into();
        return;
    }
    let Some(wrap) = body.select(selector!(".media_wrap")).next() else {
        return;
    };
    let media = wrap.select(selector!(".media")).next();
    // Desktop 5 puts the link on the .media element itself. Older layouts
    // nest it, and a bare wrap holds only the link.
    let Some(href) = media.and_then(media_href).or_else(|| {
        media
            .unwrap_or(wrap)
            .select(selector!("a[href]"))
            .next()
            .and_then(media_href)
    }) else {
        return;
    };

    let inferred = folder_type(href);
    // Desktop marks a round video, and an animation it could not preview,
    // with the generic video class. The folder or the title tells them apart.
    let animation = || {
        media
            .and_then(|el| el.select(selector!(".title")).next())
            .is_some_and(|title| stripped(title) == "Animation")
    };
    let kind = match media.and_then(media_type) {
        Some("video_file") if inferred == "video_message" => Some("video_message"),
        Some("video_file") if animation() => Some("animation"),
        kind => kind,
    };
    // A generic .media under photos/ remains a file. Only a bare link
    // can select the photo field from the folder alone.
    if kind == Some("photo") || (media.is_none() && inferred == "photo") {
        message["photo"] = href.into();
    } else {
        message["file"] = href.into();
        message["file_name"] = href
            .rsplit('/')
            .find(|p| !p.is_empty() && *p != ".")
            .unwrap_or_default()
            .into();
        message["media_type"] = kind.unwrap_or(inferred).into();
    }
    // Desktop 5 writes the duration in the status line. Older layouts use
    // the description, which Desktop 5 uses for the performer instead.
    if let Some(seconds) = media.and_then(|el| {
        [selector!(".status.details"), selector!(".description")]
            .into_iter()
            .find_map(|css| duration(&stripped(el.select(css).next()?)))
    }) {
        message["duration_seconds"] = seconds.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(body: &str) -> Value {
        let page = format!(
            r#"<div class="message default" id="message1"><div class="body">{body}</div></div>"#
        );
        let (_, mut rows) = parse(&[page]).unwrap();
        assert_eq!(rows.len(), 1);
        rows.remove(0)
    }

    #[test]
    fn page_order_direct_children_and_service_boundaries() {
        let first = r#"
            <div class="page_header"><b class="text bold">Unknown</b></div>
            <div class="message service"><div class="body">Day</div></div>
            <div class="message" id="message1x"><div class="body"></div></div>
            <div class="message" id="message1"></div>
            <div class="message service" id="message2"></div>
            <div class="message" id="message8"><div class="body">
                <span class="from_name">Ignore</span>
                <div class="forwarded body"><div class="from_name">Source</div>
                    <div class="text">Quoted</div></div>
            </div></div>
            <div class="message" id="message9"><div class="body">
                <div class="from_name"> Ada  via @Example </div>
            </div></div>
            <div class="message service" id="message-3"><div class="body">Separator</div></div>
            <div class="message service" id="message3">
                <span class="date" title="31.01.2024 19:00:00 UTC-05:00"></span>
                <div class="body details"><b class="from_name"> Ben </b> joined<br> today
                    <a class="photo_wrap" href="photos/ignored.jpg"></a></div>
            </div>"#;
        let second = r#"
            <div class="page_header"><div class="content"><span class="text">fallback</span></div>
                <div class="text bold"> A <span>&amp;</span> B </div></div>
            <div class="message default joined" id="message+4"><div class="body">
                <div class="pull_right date details" title="01.02.2024 01:00:00 UTC+05:30">01:00</div>
                <div class="forwarded body"><div class="from_name"> Original <b>Channel</b> </div>
                    <div class="text">Nested</div></div>
                <div class="reply_to"><a href="messages.html#go_to_message9-more">reply</a></div>
                <div class="text">  A &amp; <b>B<br/>C</b><br><br> D  </div>
            </div></div>
            <div class="message" id="message5"><div class="body"></div></div>"#;
        let (title, rows) = parse(&[first.into(), second.into()]).unwrap();
        assert_eq!(title, "A&B");
        // Unreadable blocks come through without a date, so the importer
        // rejects them. The block without any ID is not a message.
        let (rejected, rows) = rows.split_at(3);
        assert_eq!(
            rejected,
            [json!({"id": null}), json!({"id": 1}), json!({"id": 2})]
        );
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows[0],
            json!({
                "id": 8, "type": "message", "date": null, "from": "", "text": "",
                "reply_to_message_id": null, "forwarded_from": "Source",
            })
        );
        assert_eq!(rows[1]["id"], 9);
        assert_eq!(rows[1]["from"], "Ada");
        assert_eq!(
            rows[2],
            json!({
                "id": 3, "type": "service", "date": "2024-01-31T19:00:00-05:00",
                "text": "Ben joined today", "action": "custom_action",
            })
        );
        assert_eq!(
            rows[3],
            json!({
                "id": 4, "type": "message", "date": "2024-02-01T01:00:00+05:30",
                "from": "Ada", "text": "  A & B\nC\n\n D  ",
                "reply_to_message_id": 9, "forwarded_from": "OriginalChannel",
            })
        );
        assert_eq!(rows[4]["from"], "Ada");
        let converted = crate::convert_message(&rows[3], None).unwrap();
        assert_eq!(converted.date.to_string(), "2024-01-31T19:30:00");
        assert_eq!(converted.raw_data["forward_from_name"], "OriginalChannel");
        assert_eq!(converted.reply_to_msg_id, Some(9));
    }

    #[test]
    fn empty_header_is_final_and_missing_header_retries() {
        let empty = r#"<div class="page_header"><div class="text bold"> </div></div>"#;
        let fallback = r#"<div class="page_header"><div class="content"><i class="text"> Room </i></div></div>"#;
        let (title, rows) = parse(&[]).unwrap();
        assert_eq!(title, "Unknown");
        assert!(rows.is_empty());
        assert_eq!(parse(&[empty.into(), fallback.into()]).unwrap().0, "");
        assert_eq!(parse(&[String::new(), fallback.into()]).unwrap().0, "Room");
    }

    #[test]
    fn node_whitespace_and_first_link_only() {
        let row = one(r##"
            <div class="text"><i>a</i>   <b>b</b>
              <span>c</span><pre>   </pre><!--ignore--><script>skip</script>&nbsp;</div>
            <div class="reply_to"><a href="#other">first</a><a href="#go_to_message7">second</a></div>
            <div class="forwarded"></div><div class="forwarded"><i class="from_name">later</i></div>"##);
        assert_eq!(row["text"], "a b\nc   \u{a0}");
        assert_eq!(row["reply_to_message_id"], Value::Null);
        assert_eq!(row["forwarded_from"], Value::Null);
    }

    #[test]
    fn service_body_date_and_visible_time_take_priority() {
        let page = r#"<div class="message service" id="message7">
            <span class="date" title="01.01.2024 10:00:00"></span>
            <div class="body"><span class="date" title="01.01.2024 12:00:00">12:00</span>
              <b>Pat</b> left</div></div>"#;
        let (_, rows) = parse(&[page.into()]).unwrap();
        assert_eq!(rows[0]["date"], "2024-01-01T12:00:00");
        let converted = crate::convert_message(&rows[0], None).unwrap();
        assert_eq!(converted.text, "12:00 Pat left");
        assert!(converted.sender_name.is_none());
    }

    #[test]
    fn offset_bounds_and_malformed_dates() {
        for (token, expected) in [
            ("UTC+14:00", "+14:00"),
            ("UTC-14:00", "-14:00"),
            ("UTC+13:59 later", "+13:59"),
            ("UTC-00:30", "-00:30"),
            ("UTC+14:01", ""),
            ("UTC+02:60", ""),
            ("UTC+24:00", ""),
            ("UTC+2:00", ""),
            ("CEST UTC+02:00", ""),
            ("", ""),
        ] {
            assert_eq!(
                html_date(&format!(" 15.01.2024  10:30:00 {token} ")),
                Some(format!("2024-01-15T10:30:00{expected}"))
            );
        }
        for title in ["", "missing time", "15.01.2024", "1.2.3.4 00:00"] {
            assert_eq!(html_date(title), None);
        }
        assert_eq!(html_date("99.99.2024 bad").unwrap(), "2024-99-99Tbad");
    }

    #[test]
    fn photo_precedence_and_generic_photo_folder() {
        let bare = r#"<div class="media_wrap"><a href="images/a.jpg">photo</a></div>"#;
        let row = one(bare);
        assert_eq!(row["photo"], "images/a.jpg");
        assert!(row.get("file").is_none());
        let row = one(&format!(
            r#"{bare}<a class="photo_wrap" href="photos/b.jpg">
            <img style="width: 120px; height: 90px"></a>"#
        ));
        assert_eq!(row["photo"], "photos/b.jpg");
        assert!(row.get("width").is_none() && row.get("height").is_none());
        let row = one(r#"<div class="media_wrap"><div class="media media_file">
            <a href="photos/a%20b.jpg">preview</a></div></div>"#);
        assert_eq!(row["file"], "photos/a%20b.jpg");
        assert_eq!(row["file_name"], "a%20b.jpg");
        assert_eq!(row["media_type"], "photo");
        assert!(row.get("photo").is_none());
    }

    #[test]
    fn css_priority_and_duration_prefixes() {
        for (classes, kind) in [
            ("media_video media_photo", "photo"),
            // The folder names a round video; the generic class does not.
            ("media_voice_message media_video", "video_message"),
            ("media_voice_message", "voice_message"),
            ("media_audio_file", "audio_file"),
            ("media_video_message", "video_message"),
            ("media_animation", "animation"),
            ("media_sticker", "sticker"),
            ("media_document", "video_message"),
            ("other", "video_message"),
        ] {
            let row = one(&format!(
                r##"<a class="photo_wrap" href="#disabled"></a>
                <div class="media_wrap"><div class="media {classes}">
                    <a href="round_video_messages/a.mp4">clip</a>
                    <span class="description"> 1:<b>02</b>:03, 4 MB </span></div></div>"##
            ));
            assert_eq!(row["duration_seconds"], 3723);
            if kind == "photo" {
                assert_eq!(row["photo"], "round_video_messages/a.mp4");
                assert!(row.get("file").is_none());
            } else {
                assert_eq!(row["media_type"], kind);
                assert_eq!(row["file_name"], "a.mp4");
            }
        }
        assert_eq!(duration("00:00"), Some(0));
        assert_eq!(duration("2:99:3"), Some(219));
        assert_eq!(duration("2:03 extra"), Some(123));
        assert_eq!(duration("1:2"), None);
        assert_eq!(duration("clip 0:01"), None);
        assert_eq!(duration("18446744073709551615:00"), None);
    }

    #[test]
    fn status_line_duration_and_round_video_folder() {
        let row = one(
            r#"<div class="media_wrap"><div class="media media_voice_message">
            <a href="voice_messages/a.ogg"></a><div class="description">Performer</div>
            <div class="status details">00:07, 12.3 KB</div></div></div>"#,
        );
        assert_eq!(row["duration_seconds"], 7);
        // The older description line still works when the status has none.
        let row = one(
            r#"<div class="media_wrap"><div class="media media_audio_file">
            <a href="files/a.mp3"></a><div class="status details">4.1 MB</div>
            <span class="description">01:02</span></div></div>"#,
        );
        assert_eq!(row["duration_seconds"], 62);
        let row = one(r#"<div class="media_wrap"><div class="media media_video">
            <a href="round_video_messages/v.mp4"></a></div></div>"#);
        assert_eq!(row["media_type"], "video_message");
        let row = one(r#"<div class="media_wrap"><div class="media media_video">
            <a href="video_files/v.mp4"></a></div></div>"#);
        assert_eq!(row["media_type"], "video_file");
    }

    #[test]
    fn animation_without_a_preview_keeps_its_type() {
        // Telegram Desktop's pushAnimated falls back to pushGenericMedia
        // with the generic video class and the title "Animation".
        let generic = |title: &str, href: &str| {
            one(&format!(
                r#"<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_video" href="{href}">
                <div class="fill pull_left"></div><div class="body"><div class="title bold">{title}</div>
                <div class="status details">1.2 MB</div></div></a></div>"#
            ))
        };
        assert_eq!(
            generic("Animation", "video_files/a.mp4")["media_type"],
            "animation"
        );
        assert_eq!(
            generic("Video file", "video_files/v.mp4")["media_type"],
            "video_file"
        );
    }

    #[test]
    fn bare_links_and_rejected_first_matches() {
        for (path, kind) in [
            ("video_files/v", "video_file"),
            ("voice_messages/v", "voice_message"),
            ("stickers/s", "sticker"),
            ("files/a", ""),
            ("../unchanged", ""),
        ] {
            let row = one(&format!(
                r#"<div class="media_wrap"><a href="{path}">file</a>
                <span class="description">02:03</span></div>"#
            ));
            assert_eq!(row["file"], path);
            assert_eq!(row["media_type"], kind);
            assert!(row.get("duration_seconds").is_none());
        }
        for links in [
            r##"<a href="#anchor"></a><a href="photos/later"></a>"##,
            r#"<a href=""></a>"#,
            r#"<div class="media"><a href="https:external"></a></div>"#,
            r#"<a href="files/outside"></a><div class="media"></div>"#,
        ] {
            let row = one(&format!(
                r#"<div class="media_wrap">{links}</div>
                <div class="media_wrap"><a href="files/later"></a></div>"#
            ));
            assert!(row.get("file").is_none() && row.get("photo").is_none());
        }
    }
}
