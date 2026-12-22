use crate::{classify_extended_media, items, kind, marked_peer_id, parse_utc_timestamp};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::HashSet;

pub const LIVE_LOCATION_FOREVER: i64 = 0x7fff_ffff;
pub const MAP_PREVIEW_TYPES: &[&str] = &["geo", "venue", "geo_live"];
pub const MAP_NOT_SERVED_REASON: &str = "map_not_served";
pub const VCARD_MAX_BYTES: usize = 64 * 1024;

pub fn is_map_preview_name(name: &str) -> bool {
    let Some((hash, "jpg" | "png")) = name.strip_prefix("map_").and_then(|s| s.split_once('.'))
    else {
        return false;
    };
    hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn payload_has_point(payload: &Value) -> bool {
    payload["lat"].is_number() && payload["long"].is_number()
}

pub(crate) fn plain_label(value: &Value) -> &str {
    value
        .as_str()
        .or_else(|| value["text"].as_str())
        .unwrap_or_default()
}

fn option_bytes(option: &Value) -> Option<String> {
    if let Some(encoded) = option.as_str() {
        STANDARD.decode(encoded).ok()?;
        return Some(encoded.to_owned());
    }
    let bytes = option
        .as_array()?
        .iter()
        .map(|v| u8::try_from(v.as_u64()?).ok())
        .collect::<Option<Vec<_>>>()?;
    Some(STANDARD.encode(bytes))
}

/// A hidden tally has an empty array. A malformed tally is unknown.
pub fn extract_poll_results(results: &Value) -> Option<Value> {
    let object = results.as_object()?;
    if !object.contains_key("results") && !object.contains_key("total_voters") {
        return None;
    }
    let total = &results["total_voters"];
    if !total.is_null() && !total.is_u64() {
        return None;
    }
    let mut counts = vec![];
    if !results["results"].is_null() {
        for count in results["results"].as_array()? {
            // Telegram can leave the count out. The rest is still known.
            let voters = count.get("voters")?;
            if !voters.is_null() && !voters.is_u64() {
                return None;
            }
            counts.push(json!({
                "option": option_bytes(&count["option"])?,
                "voters": voters,
                "correct": count["correct"],
            }));
        }
    }
    Some(json!({"total_voters":total, "results":counts}))
}

/// A null poll represents a results-only UpdateMessagePoll.
pub fn extract_poll_state(poll: &Value, results: &Value) -> Option<Value> {
    let results = extract_poll_results(results);
    if poll.is_null() {
        return results.map(|tally| json!({"results":tally}));
    }
    let mut answers = vec![];
    for answer in poll["answers"].as_array()? {
        answers.push(json!({
            "text": plain_label(&answer["text"]),
            "option": option_bytes(&answer["option"])?,
        }));
    }
    Some(json!({
        "id": poll["id"],
        "question": plain_label(&poll["question"]),
        "answers": answers,
        "closed": poll["closed"],
        "public_voters": poll["public_voters"],
        "multiple_choice": poll["multiple_choice"],
        "quiz": poll["quiz"],
        "results": results,
    }))
}

pub fn extract_media_poll(media: &Value) -> Option<Value> {
    if kind(media) != "MessageMediaPoll" {
        return None;
    }
    extract_poll_state(&media["poll"], &media["results"])
}

fn fields(source: &Value, keys: &[&str]) -> Value {
    let mut out = json!({});
    for &key in keys {
        if let Some(field) = source.get(key) {
            out[key] = field.clone();
        }
    }
    out
}

pub fn extract_extended_media_details(media: &Value) -> Option<(&'static str, Value)> {
    let kind = classify_extended_media(media)?;
    let mut details = match kind {
        "dice" => fields(media, &["emoticon", "value"]),
        "venue" => fields(
            media,
            &["title", "address", "provider", "venue_id", "venue_type"],
        ),
        "invoice" => {
            let mut invoice = fields(media, &["title", "description", "currency", "total_amount"]);
            invoice["test"] = (media["test"] == true).into();
            invoice
        }
        "story" => json!({"story_id":media["id"], "peer_id":marked_peer_id(&media["peer"])}),
        "giveaway" => json!({
            "quantity": media["quantity"],
            "months": media["months"],
            "until_date": media["until_date"].as_str(),
            "channel_count": media["channels"].as_array().map(Vec::len),
        }),
        "giveaway_results" => fields(media, &["winners_count", "months"]),
        "geo_live" => fields(media, &["period", "heading"]),
        "game" => fields(&media["game"], &["title", "short_name", "description"]),
        _ => json!({}),
    };
    if matches!(kind, "geo_live" | "venue") {
        for key in ["lat", "long", "accuracy_radius"] {
            details[key] = media["geo"][key].clone();
        }
    }
    details
        .as_object_mut()?
        .retain(|_, v| v.is_string() || v.is_number() || v.is_boolean());
    Some((kind, details))
}

/// Return the raw_data key and the payload, using UTC for live positions.
pub fn extract_media_payload(
    media: &Value,
    seen_at: Option<&str>,
) -> Option<(&'static str, Value)> {
    match kind(media) {
        "MessageMediaPoll" => Some(("poll", extract_media_poll(media)?)),
        "MessageMediaGeo" => {
            let geo = &media["geo"];
            let mut point = json!({});
            if payload_has_point(geo) {
                point = fields(geo, &["lat", "long"]);
                if geo["accuracy_radius"].is_number() {
                    point["accuracy_radius"] = geo["accuracy_radius"].clone();
                }
            }
            Some(("geo", point))
        }
        "MessageMediaContact" => {
            let mut contact = fields(media, &["first_name", "last_name", "phone_number", "vcard"]);
            contact.as_object_mut()?.retain(|_, v| v.is_string());
            if media["user_id"].is_number() {
                contact["user_id"] = media["user_id"].clone();
            }
            Some(("contact", contact))
        }
        _ => {
            let (key, mut payload) = extract_extended_media_details(media)?;
            if key == "geo_live"
                && let Some(at) = seen_at.and_then(parse_utc_timestamp)
            {
                payload["at"] = at.into();
            }
            Some((key, payload))
        }
    }
}

fn position(point: &Value) -> Value {
    fields(point, &["lat", "long", "heading", "accuracy_radius", "at"])
}

fn at(point: &Value) -> &str {
    point["at"].as_str().unwrap_or_default()
}

/// Stopped shares can update the period but never erase the last point.
/// Timestamps in stored payloads are normalized, naive ISO UTC strings.
pub fn merge_geo_live(stored: &Value, incoming: &Value) -> Value {
    if stored.as_object().is_none_or(|o| o.is_empty()) {
        return incoming.clone();
    }
    if incoming.as_object().is_none_or(|o| o.is_empty()) {
        return stored.clone();
    }
    if !payload_has_point(incoming) {
        let mut merged = stored.clone();
        if let Some(period) = incoming.get("period") {
            merged["period"] = period.clone();
        }
        return merged;
    }
    let (newer, older) = if !payload_has_point(stored) {
        (incoming, None)
    } else if at(incoming) >= at(stored) {
        (incoming, Some(stored))
    } else {
        (stored, Some(incoming))
    };
    let mut merged = newer.clone();
    merged.as_object_mut().unwrap().remove("earlier");
    if merged.get("period").is_none()
        && let Some(period) = older.and_then(|o| o.get("period"))
    {
        merged["period"] = period.clone();
    }
    let top = position(&merged);
    let mut earlier = vec![];
    let mut seen = HashSet::new();
    let older_point = older.map(position);
    for p in items(&stored["earlier"])
        .iter()
        .chain(items(&incoming["earlier"]))
        .chain(&older_point)
    {
        if p.is_object() && p != &top && seen.insert(p) {
            earlier.push(p.clone());
        }
    }
    if !earlier.is_empty() {
        earlier.sort_by(|a, b| at(a).cmp(at(b)));
        merged["earlier"] = earlier.into();
    }
    merged
}

/// Decode a legacy Telethon card, whose N field uses first name first.
/// Keep the original text even when a property spans continuation lines.
pub fn contact_payload_from_vcard(data: &[u8]) -> Option<Value> {
    if data.len() > VCARD_MAX_BYTES {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let mut lines: Vec<String> = vec![];
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix([' ', '\t'])
            && let Some(previous) = lines.last_mut()
        {
            previous.push_str(rest);
        } else if !line.is_empty() {
            lines.push(line.to_owned());
        }
    }
    if !lines.first()?.trim().eq_ignore_ascii_case("BEGIN:VCARD") {
        return None;
    }
    let property = |key: &str| {
        lines.iter().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.split(';')
                .next()?
                .trim()
                .eq_ignore_ascii_case(key)
                .then_some(value)
        })
    };
    let (first, last) = if let Some(names) = property("N") {
        let mut parts = names.split(';').map(str::trim);
        (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        )
    } else {
        (property("FN").unwrap_or_default().trim(), "")
    };
    let mut phone = property("TEL").unwrap_or_default().trim();
    if phone
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("tel:"))
    {
        phone = &phone[4..];
    }
    let phone = phone.strip_prefix('+').unwrap_or(phone);
    if first.is_empty() && last.is_empty() && phone.is_empty() {
        return None;
    }
    Some(json!({"first_name":first,"last_name":last,"phone_number":phone,"vcard":text}))
}
