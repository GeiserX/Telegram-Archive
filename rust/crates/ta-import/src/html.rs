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

/// Reads Desktop pages one at a time, in page order. Only the chat title
/// and what the next message inherits carry from one page to the next.
#[derive(Default)]
pub(crate) struct Parser {
    /// The first page header's title. None until a page names the chat.
    pub title: Option<String>,
    // Desktop writes a sender (and a forward origin) only when it changes,
    // so a joined message inherits them from the message before it.
    sender: String,
    origin: Option<String>,
}

impl Parser {
    /// A missing or unreadable page, or a block the parser cannot read,
    /// may change the sender or the forward origin. Forget both.
    pub fn gap(&mut self) {
        self.sender.clear();
        self.origin = None;
    }

    /// The records of one page, and the targets of its pagination links.
    /// None for a page Desktop did not write: one with neither its header
    /// nor a message block.
    pub fn page(&mut self, page: &str) -> Option<(Vec<Value>, Vec<String>)> {
        let doc = Html::parse_document(page);
        if doc.select(selector!(".page_header")).next().is_none()
            && doc.select(selector!("div.message")).next().is_none()
        {
            return None;
        }
        if self.title.is_none()
            && let Some(header) = doc
                .select(selector!(".page_header .text.bold"))
                .next()
                .or_else(|| doc.select(selector!(".page_header .content .text")).next())
        {
            // 9.x keeps looking past a header that reads "Unknown".
            self.title = Some(stripped(header)).filter(|title| title != "Unknown");
        }
        let links = doc
            .select(selector!("a.pagination[href]"))
            .filter_map(|link| link.attr("href").map(str::to_owned))
            .collect();
        let mut messages = Vec::new();
        for block in doc.select(selector!("div.message")) {
            if let Some(message) = self.block(block) {
                messages.push(message);
            }
        }
        Some((messages, links))
    }

    fn block(&mut self, block: ElementRef<'_>) -> Option<Value> {
        let service = has_class(block, "service");
        // A block the parser cannot read is still a message. Pass it on
        // without a date, so the importer counts it as rejected and the
        // sync cursor cannot move past it. A null ID holds the cursor
        // entirely. Telegram IDs are positive: day separators have
        // negative IDs (or, in old exports, none) and are never messages.
        let Some(suffix) = block.attr("id").filter(|id| id.starts_with("message")) else {
            if has_class(block, "default") && !service {
                self.gap();
                return Some(json!({"id": null}));
            }
            return None;
        };
        let Some(id) = message_id(suffix) else {
            self.gap();
            return Some(json!({"id": null}));
        };
        if id <= 0 {
            return None;
        }
        let Some(body) = block.select(selector!(".body")).next() else {
            self.gap();
            return Some(json!({"id": id}));
        };
        // A regular message's date is a direct child of .body. A forward's
        // own date sits deeper, in its origin line, and is not this date.
        let date = if service {
            body.select(selector!(".date"))
                .next()
                .or_else(|| block.select(selector!(".date")).next())
        } else {
            direct_div(body, "date")
        };
        let date = date.and_then(|el| html_date(el.attr("title")?));
        if service {
            return Some(json!({
                "id": id, "type": "service", "date": date,
                "text": text_content(body, Some(" ")), "action": "custom_action",
            }));
        }

        // Both joined and ordinary messages inherit across pages and service rows.
        if let Some(name) = direct_div(body, "from_name") {
            self.sender = name_line(name);
        }
        // Desktop puts a forward's origin, reply, media and text inside
        // .forwarded.body, after a separate .forwarded.userpic_wrap.
        let inner = body.child_elements().find(|el| {
            el.value().name() == "div" && has_class(*el, "forwarded") && has_class(*el, "body")
        });
        let text = direct_div(body, "text")
            .or_else(|| inner.and_then(|el| direct_div(el, "text")))
            .map(|el| text_content(el, None))
            .unwrap_or_default();
        let reply = body
            .select(selector!(".reply_to"))
            .next()
            .and_then(reply_id);
        // A joined forward from the same origin repeats no name line.
        self.origin = inner.and_then(|el| match direct_div(el, "from_name") {
            Some(name) => Some(name_line(name)),
            None => self.origin.take(),
        });
        let mut message = json!({
            "id": id, "type": "message", "date": date, "from": self.sender, "text": text,
            "reply_to_message_id": reply, "forwarded_from": self.origin,
        });
        add_media(body, &mut message);
        Some(message)
    }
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

/// A sender or forward origin line, without the forward's nested date
/// and without Desktop's " via @bot" suffix.
fn name_line(el: ElementRef<'_>) -> String {
    let mut name = String::new();
    for node in el.descendants() {
        let Some(text) = node.value().as_text() else {
            continue;
        };
        let hidden = node
            .ancestors()
            .map_while(ElementRef::wrap)
            .take_while(|parent| parent.id() != el.id())
            .any(|parent| {
                has_class(parent, "date")
                    || matches!(parent.value().name(), "script" | "style" | "template")
            });
        if hidden {
            continue;
        }
        // Desktop appends " via @bot" right after the name.
        match text.find(" via @") {
            Some(pos) if pos > 0 || !name.is_empty() => {
                name.push_str(text[..pos].trim());
                break;
            }
            _ => name.push_str(text.trim()),
        }
    }
    name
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
        Some("animations") => "animation",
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
    if let Some(poll) = wrap.select(selector!(".media_poll")).next() {
        message["poll"] = poll_fields(poll);
        return;
    }
    let media = wrap.select(selector!(".media")).next();
    if media.is_some_and(|el| add_card(el, message)) {
        return;
    }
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
    // A preview layout has no .media element. Its link's class names the
    // kind: pushAnimatedMedia, pushVideoFileMedia and pushStickerMedia.
    let preview = media.is_none().then(|| {
        wrap.select(selector!(
            "a.animated_wrap, a.video_file_wrap, a.sticker_wrap"
        ))
        .next()
    });
    // Desktop's generic fallback reuses the photo and video classes for
    // stickers, round videos and animations. The title or folder tells.
    let title = media
        .and_then(|el| el.select(selector!(".title")).next())
        .map(stripped);
    let titled = |name: &str| title.as_deref() == Some(name);
    let kind = match preview.flatten() {
        Some(link) if has_class(link, "animated_wrap") => Some("animation"),
        Some(link) if has_class(link, "sticker_wrap") => Some("sticker"),
        Some(_) => Some("video_file"),
        None => match media.and_then(media_type) {
            Some("video_file") if inferred == "video_message" || titled("Video message") => {
                Some("video_message")
            }
            Some("video_file") if titled("Animation") => Some("animation"),
            Some("photo") if inferred == "sticker" || titled("Sticker") => Some("sticker"),
            kind => kind,
        },
    };
    // A generic .media under photos/ remains a file. Only a bare link
    // can select the photo field from the folder alone.
    if kind == Some("photo") || (media.is_none() && kind.is_none() && inferred == "photo") {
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
    // Desktop 5 writes the duration in the status line, or on a video
    // preview in .video_duration. Older layouts use the description,
    // which Desktop 5 uses for the performer instead.
    let seconds = match media {
        Some(el) => [selector!(".status.details"), selector!(".description")]
            .into_iter()
            .find_map(|css| duration(&stripped(el.select(css).next()?))),
        None => preview
            .flatten()
            .and_then(|link| link.select(selector!(".video_duration")).next())
            .and_then(|el| duration(&stripped(el))),
    };
    if let Some(seconds) = seconds {
        message["duration_seconds"] = seconds.into();
    }
}

/// Desktop's cards without an attachment, in the JSON export's fields.
/// A contact's vCard is not an attachment there either.
fn add_card(media: ElementRef<'_>, message: &mut Value) -> bool {
    let field = |css: &Selector| media.select(css).next().map(stripped).unwrap_or_default();
    if has_class(media, "media_contact") {
        let phone = field(selector!(".status"));
        let phone = phone.strip_suffix(" - vCard").unwrap_or(&phone);
        // Desktop joins the first and last name with a space.
        message["contact_information"] = json!({
            "first_name": field(selector!(".title")), "last_name": "", "phone_number": phone,
        });
    } else if has_class(media, "media_location") || has_class(media, "media_live_location") {
        message["location_information"] = coordinates(&field(selector!(".status")));
    } else if has_class(media, "media_venue") {
        message["place_name"] = field(selector!(".title")).into();
        message["address"] = field(selector!(".description")).into();
        let query = media
            .attr("href")
            .and_then(|href| href.split_once("?q="))
            .map(|(_, rest)| rest.split('&').next().unwrap_or_default());
        message["location_information"] = coordinates(query.unwrap_or_default());
    } else if has_class(media, "media_call") {
        // The JSON export writes a call as a service message.
        message["type"] = "service".into();
        message["action"] = "phone_call".into();
    } else {
        return false;
    }
    true
}

fn coordinates(text: &str) -> Value {
    let mut parts = text.split(',').map(|part| part.trim().parse::<f64>());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(latitude)), Some(Ok(longitude)), None)
            if latitude.is_finite() && longitude.is_finite() =>
        {
            json!({"latitude": latitude, "longitude": longitude})
        }
        _ => json!({}),
    }
}

/// pushPoll: the question, "Final results" for a closed poll, one
/// ".answer" line per option ("- text" and an optional vote count) and
/// the total.
fn poll_fields(poll: ElementRef<'_>) -> Value {
    static VOTES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+) votes?").unwrap());
    let votes = |text: &str| -> u64 {
        VOTES
            .captures(text)
            .and_then(|parts| parts[1].parse().ok())
            .unwrap_or(0)
    };
    let question = poll
        .select(selector!(".question"))
        .next()
        .map(stripped)
        .unwrap_or_default();
    let closed = direct_div(poll, "details").is_some_and(|el| stripped(el) == "Final results");
    let answers = poll
        .select(selector!(".answer"))
        .map(|answer| {
            let mut text = String::new();
            let mut detail = String::new();
            for child in answer.children() {
                if let Some(el) = ElementRef::wrap(child) {
                    if has_class(el, "details") {
                        detail = stripped(el);
                        continue;
                    }
                    text.push_str(&text_content(el, None));
                } else if let Some(part) = child.value().as_text() {
                    text.push_str(part);
                }
            }
            let text = text.trim();
            json!({
                "text": text.strip_prefix("- ").unwrap_or(text).trim(),
                "voters": votes(&detail),
                "chosen": detail.ends_with(", chosen vote"),
            })
        })
        .collect::<Vec<_>>();
    let total = poll
        .select(selector!(".total"))
        .next()
        .map_or(0, |el| votes(&stripped(el)));
    json!({"question": question, "closed": closed, "total_voters": total, "answers": answers})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pages: &[String]) -> crate::Result<(String, Vec<Value>)> {
        let mut parser = Parser::default();
        let mut rows = Vec::new();
        for page in pages {
            if let Some((records, _)) = parser.page(page) {
                rows.extend(records);
            }
        }
        Ok((parser.title.unwrap_or_else(|| "Unknown".into()), rows))
    }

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
                "id": 8, "type": "message", "date": null, "from": "", "text": "Quoted",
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
