use crate::{
    Value, array, flag,
    media::display_filename,
    nonempty, parse_utc_timestamp, render_text, safe_href, string,
    text::{esc, link},
};
use jiff::{
    ZonedDateTime,
    tz::{Offset, TimeZone},
};
use std::collections::HashMap;

pub(crate) fn local(date: &Value, tz: &TimeZone) -> Option<ZonedDateTime> {
    let dt = parse_utc_timestamp(date.as_str()?).ok()?;
    Some(
        Offset::UTC
            .to_timestamp(dt)
            .ok()?
            .to_zoned_datetime(tz.clone()),
    )
}
fn date_label(date: &Value, tz: &TimeZone) -> String {
    local(date, tz)
        .map(|z| z.strftime("%d.%m.%Y %H:%M").to_string())
        .unwrap_or_default()
}
fn title(z: &ZonedDateTime) -> String {
    z.strftime("%d.%m.%Y %H:%M:%S UTC%:z").to_string()
}
fn field(v: &Value) -> String {
    esc(string(v))
}

fn poll(p: &Value, snapshots: &[Value]) -> String {
    let results = snapshots
        .iter()
        .rev()
        .find(|s| s["kind"] == "poll")
        .map(|s| &s["payload"]["results"])
        .filter(|r| r.is_object())
        .unwrap_or(&p["results"]);
    let votes = results["total_voters"]
        .as_i64()
        .map(|n| format!(" · {n} votes"))
        .unwrap_or_default();
    let counts: HashMap<_, _> = array(&results["results"])
        .iter()
        .filter_map(|r| Some((&r["option"], r["voters"].as_i64()?)))
        .collect();
    let mut rows = String::new();
    for a in array(&p["answers"]).iter().filter(|a| a.is_object()) {
        let count = counts
            .get(&a["option"])
            .map(|n| format!(r#" <span class="details">{n}</span>"#))
            .unwrap_or_default();
        rows.push_str(&format!("<li>{}{count}</li>", field(&a["text"])));
    }
    format!(
        r#"<div class="media_poll"><div class="question bold">{}</div><div class="details">Poll{votes}</div><ul class="answers">{rows}</ul></div>"#,
        field(&p["question"])
    )
}
fn lines(p: &Value, fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .filter_map(|&(key, class)| {
            Some(format!(
                r#"<div class="{class}">{}</div>"#,
                esc(nonempty(&p[key])?)
            ))
        })
        .collect()
}
fn payload(kind: &str, p: &Value, snapshots: &[Value]) -> String {
    let card = match kind {
        "poll" => poll(p, snapshots),
        "geo" | "geo_live" | "venue" => {
            let place = if kind == "venue" {
                lines(p, &[("title", "bold"), ("address", "details")])
            } else {
                String::new()
            };
            let label = if kind == "geo_live" {
                "Live location"
            } else {
                "Location"
            };
            let location = if let (Some(lat), Some(lon)) = (p["lat"].as_f64(), p["long"].as_f64()) {
                let coords = format!("{lat:.6}, {lon:.6}");
                let url = format!("https://www.openstreetmap.org/?mlat={lat:.6}&mlon={lon:.6}");
                format!("{label}: {}", link(&url, &coords))
            } else {
                format!("{label} unavailable")
            };
            format!(
                r#"<div class="media_location">{place}<div class="details">{location}</div></div>"#
            )
        }
        "contact" => {
            let name = format!("{} {}", field(&p["first_name"]), field(&p["last_name"]));
            let name = if name.trim().is_empty() {
                "Contact"
            } else {
                name.trim()
            };
            format!(
                r#"<div class="media_contact"><div class="bold">{name}</div><div class="details">{}</div></div>"#,
                field(&p["phone_number"])
            )
        }
        _ => {
            let label = match kind {
                "invoice" => "Invoice",
                "story" => "Story",
                "giveaway" => "Giveaway",
                "giveaway_results" => "Giveaway results",
                "game" => "Game",
                "unsupported" => "A message this version of Telegram could not show",
                "dice" => "Dice",
                _ => kind,
            };
            let text = match kind {
                "invoice" | "game" if nonempty(&p["title"]).is_some() => {
                    format!("{label}: {}", string(&p["title"]))
                }
                "dice" if p["value"].is_i64() => format!(
                    "{} {}",
                    nonempty(&p["emoticon"]).unwrap_or("Dice"),
                    p["value"]
                ),
                _ => label.to_owned(),
            };
            format!(r#"<div class="media_other details">{}</div>"#, esc(&text))
        }
    };
    format!(r#"<div class="media_wrap">{card}</div>"#)
}

fn webpage(p: &Value) -> String {
    let mut body = lines(
        p,
        &[
            ("site_name", "site_name details"),
            ("title", "bold"),
            ("description", "description_text"),
        ],
    );
    if let Some(url) = safe_href(string(&p["url"]), false) {
        body.push_str(&format!(
            r#"<div class="details">{}</div>"#,
            link(url, nonempty(&p["display_url"]).unwrap_or(url))
        ));
    }
    if body.is_empty() {
        body
    } else {
        format!(r#"<div class="webpage">{body}</div>"#)
    }
}
fn reactions(items: &Value) -> String {
    let mut chips = String::new();
    for item in array(items) {
        if let Some(n) = item["count"].as_i64().filter(|n| *n > 0) {
            let emoji = string(&item["emoji"]);
            let (shown, attr) = if emoji.starts_with("custom_") {
                ("★", r#" title="Custom emoji""#)
            } else {
                (emoji, "")
            };
            chips.push_str(&format!(
                r#"<span class="reaction"{attr}>{} {n}</span>"#,
                esc(shown)
            ));
        }
    }
    if chips.is_empty() {
        chips
    } else {
        format!(r#"<div class="reactions">{chips}</div>"#)
    }
}
fn versions(rows: &Value, tz: &TimeZone) -> String {
    if array(rows).is_empty() {
        return String::new();
    }
    let mut body = String::new();
    let mut n = 0;
    for row in array(rows).iter().filter(|r| r.is_object()) {
        n += 1;
        let date = date_label(&row["date"], tz);
        body.push_str(&format!(
            r#"<div class="version"><div class="version_date details">{date}</div>"#
        ));
        if let Some(text) = row["text"].as_str() {
            body.push_str(&format!(
                r#"<div class="version_text">{}</div>"#,
                render_text(text, &row["entities"])
            ));
        }
        let names: Vec<_> = array(&row["media"])
            .iter()
            .filter_map(|m| nonempty(&m["file_name"]).map(display_filename))
            .collect();
        if !names.is_empty() {
            body.push_str(&format!(
                r#"<div class="version_media details">Media: {}</div>"#,
                esc(&names.join(", "))
            ));
        }
        body.push_str("</div>");
    }
    format!(
        r#"<details class="versions"><summary>Earlier versions ({n})</summary>{body}</details>"#
    )
}

fn marks(msg: &Value, tz: &TimeZone) -> String {
    let mut marks = Vec::new();
    if let Some(author) = nonempty(&msg["raw"]["post_author"]) {
        marks.push(format!(r#"<span class="signature">{}</span>"#, esc(author)));
    }
    if flag(&msg["is_pinned"]) {
        marks.push(r#"<span class="pinned">Pinned</span>"#.into());
    }
    if msg["edit_hide"] != 1
        && msg["edit_hide"] != true
        && let Some(when) = local(&msg["edit_date"], tz)
    {
        marks.push(format!(
            r#"<span class="edited" title="{}">edited</span>"#,
            title(&when)
        ));
    }
    let mut body = String::new();
    if !marks.is_empty() {
        body.push_str(&format!(
            r#"<div class="marks details">{}</div>"#,
            marks.join(" ")
        ));
    }
    if flag(&msg["is_deleted"]) {
        let date = date_label(&msg["deleted_at"], tz);
        let suffix = if date.is_empty() {
            date
        } else {
            format!(" on {date}")
        };
        body.push_str(&format!(
            r#"<div class="deleted_note details">Deleted from Telegram{suffix}</div>"#
        ));
    }
    body
}

pub(crate) fn render(
    msg: &Value,
    id: i64,
    tz: &TimeZone,
    when: Option<&ZonedDateTime>,
    reply: Option<String>,
    media: &str,
) -> String {
    let raw = &msg["raw"];
    let date = when.map(title).unwrap_or_default();
    let short = when
        .map(|w| w.strftime("%H:%M").to_string())
        .unwrap_or_default();
    let text = string(&msg["text"]);
    if raw["service_type"] == "service" {
        let wording = if !text.trim().is_empty() {
            text.trim().to_owned()
        } else if let Some(action) = nonempty(&raw["action_type"]) {
            let action = action.replace('_', " ");
            let mut c = action.chars();
            format!(
                "{}{}",
                c.next().unwrap().to_uppercase(),
                c.as_str().to_lowercase()
            )
        } else {
            "Service message".into()
        };
        return format!(
            r#"<div class="message service" id="message{id}"><a id="go_to_message{id}"></a><div class="body details" title="{date}"><span class="date" title="{date}"></span>{}</div></div>
"#,
            esc(&wording)
        );
    }
    let sender = nonempty(&msg["sender"]["name"]).unwrap_or("Unknown");
    let mut initials: String = sender
        .split_whitespace()
        .take(2)
        .filter_map(|s| s.chars().next())
        .flat_map(char::to_uppercase)
        .collect();
    if initials.is_empty() {
        initials.push('?');
    }
    let color = sender.chars().map(|c| c as u64).sum::<u64>() % 8 + 1;
    let mut classes = String::from("message default clearfix");
    if flag(&msg["is_outgoing"]) {
        classes.push_str(" outgoing");
    }
    if flag(&msg["is_deleted"]) {
        classes.push_str(" deleted");
    }
    let mut body = format!(
        concat!(
            r#"<div class="{}" id="message{}"><a id="go_to_message{}"></a>"#,
            r#"<div class="pull_left userpic_wrap"><div class="userpic userpic{}">{}</div></div>"#,
            r#"<div class="body"><div class="pull_right date details" title="{}">{}</div>"#,
            r#"<div class="from_name">{}</div>"#
        ),
        classes,
        id,
        id,
        color,
        esc(&initials),
        date,
        short,
        esc(sender)
    );
    let forward = nonempty(&raw["forward_from_name"]);
    if forward.is_some()
        || raw["forward_origin"].is_object()
        || nonempty(&raw["forward_origin"]).is_some()
        || flag(&raw["forward_origin"])
    {
        body.push_str(&format!(r#"<div class="forwarded body"><div class="details">Forwarded from</div><div class="from_name">{}</div></div>"#,esc(forward.unwrap_or("another chat"))));
    }
    if let Some(target) = msg["reply_to"].as_i64() {
        let (href, label) = match reply {
            Some(h) => (h, "this message"),
            None => (
                format!("#go_to_message{target}"),
                "a message outside this export",
            ),
        };
        let quote = nonempty(&msg["reply_to_text"])
            .map(|s| format!(r#" <span class="reply_quote">{}</span>"#, esc(s)))
            .unwrap_or_default();
        body.push_str(&format!(
            r#"<div class="reply_to details">In reply to <a href="{href}">{label}</a>{quote}</div>"#
        ));
    }
    body.push_str(media);
    if !text.is_empty() {
        body.push_str(&format!(
            r#"<div class="text">{}</div>"#,
            render_text(text, &raw["entities"])
        ));
    }
    if let Some(payloads) = msg["media_payload"].as_object() {
        for (kind, p) in payloads {
            body.push_str(&payload(kind, p, array(&msg["snapshots"])));
        }
    }
    body.push_str(&webpage(&raw["webpage"]));
    body.push_str(&reactions(&msg["reactions"]));
    body.push_str(&marks(msg, tz));
    body.push_str(&versions(&msg["versions"], tz));
    body.push_str("</div></div>\n");
    body
}
