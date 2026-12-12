use crate::{items, kind, nonempty};
use serde_json::{Value, json};
use url::Url;

pub const METADATA_ONLY_MEDIA_TYPES: &[&str] = &[
    "contact",
    "dice",
    "game",
    "geo",
    "geo_live",
    "giveaway",
    "giveaway_results",
    "invoice",
    "poll",
    "story",
    "unsupported",
    "venue",
];
pub const MEDIA_PAYLOAD_KEYS: &[&str] = METADATA_ONLY_MEDIA_TYPES;
pub const PAYLOAD_BACKFILL_TYPES: &[&str] = &["contact", "geo", "geo_live", "poll", "venue"];

pub fn classify_extended_media(media: &Value) -> Option<&'static str> {
    Some(match kind(media) {
        "MessageMediaVenue" => "venue",
        "MessageMediaDice" => "dice",
        "MessageMediaInvoice" => "invoice",
        "MessageMediaStory" => "story",
        "MessageMediaGiveaway" => "giveaway",
        "MessageMediaGiveawayResults" => "giveaway_results",
        "MessageMediaGeoLive" => "geo_live",
        "MessageMediaGame" => "game",
        "MessageMediaUnsupported" => "unsupported",
        _ => return None,
    })
}

pub fn classify_media_type(media: &Value) -> Option<&'static str> {
    match kind(media) {
        "MessageMediaPhoto" => Some("photo"),
        "MessageMediaContact" => Some("contact"),
        "MessageMediaGeo" => Some("geo"),
        "MessageMediaPoll" => Some("poll"),
        "MessageMediaDocument" => {
            let attrs = media["document"]["attributes"].as_array()?;
            // A video sticker can carry Video before Sticker. HasStickers
            // means an ordinary file decorated with stickers.
            if attrs.iter().any(|a| kind(a) == "DocumentAttributeSticker") {
                return Some("sticker");
            }
            let animated = attrs.iter().any(|a| kind(a) == "DocumentAttributeAnimated");
            for attr in attrs {
                let name = kind(attr);
                if name.contains("Video") {
                    return Some(if attr["round_message"] == true {
                        "video_note"
                    } else if animated {
                        "animation"
                    } else {
                        "video"
                    });
                }
                if name.contains("Audio") {
                    return Some(if attr["voice"] == true {
                        "voice"
                    } else {
                        "audio"
                    });
                }
            }
            Some(if animated { "animation" } else { "document" })
        }
        "MessageMediaWebPage" => {
            let page = webpage(media)?;
            (!page["photo"].is_null() || !page["document"].is_null()).then_some("webpage")
        }
        _ => classify_extended_media(media),
    }
}

fn webpage(media: &Value) -> Option<&Value> {
    (kind(media) == "MessageMediaWebPage" && kind(&media["webpage"]) == "WebPage")
        .then_some(&media["webpage"])
}

pub fn extract_webpage_preview(media: &Value) -> Option<Value> {
    let page = webpage(media)?;
    let mut preview = json!({});
    for key in ["url", "display_url", "site_name", "title", "description"] {
        if let Some(s) = nonempty(&page[key]) {
            preview[key] = s.into();
        }
    }
    (!preview.as_object()?.is_empty()).then_some(preview)
}

pub fn is_youtube_url(url: &str) -> bool {
    let parsed = if url.starts_with("//") {
        Url::parse(&format!("https:{url}"))
    } else if url.contains("://") {
        Url::parse(url)
    } else {
        Url::parse(&format!("https://{url}"))
    };
    let Ok(url) = parsed else { return false };
    let Some(host) = url.domain() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    [
        "youtube.com",
        "youtu.be",
        "youtube-nocookie.com",
        "youtubekids.com",
    ]
    .iter()
    .any(|suffix| {
        host == *suffix
            || host
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

pub fn is_youtube_preview_video(media: &Value) -> bool {
    webpage(media)
        .is_some_and(|p| !p["document"].is_null() && p["url"].as_str().is_some_and(is_youtube_url))
}

pub fn downloadable_media_payload(media: &Value) -> &Value {
    webpage(media).unwrap_or(media)
}

pub fn media_file_id(media: &Value) -> Option<String> {
    let payload = downloadable_media_payload(media);
    // A preview can carry both a document and its cover photo. Use the
    // document whenever present, as for size and metadata below.
    let file = if payload["document"].is_null() {
        &payload["photo"]
    } else {
        &payload["document"]
    };
    match &file["id"] {
        Value::Number(id) => Some(id.to_string()),
        Value::String(id) => Some(id.clone()),
        _ => None,
    }
}

fn photo_size_bytes(size: &Value) -> i64 {
    size["size"]
        .as_i64()
        .or_else(|| items(&size["sizes"]).iter().filter_map(Value::as_i64).max())
        .unwrap_or(0)
}

fn largest_photo(photo: &Value) -> Option<&Value> {
    // The first rendition wins ties, including stripped thumbnails with no size.
    items(&photo["sizes"])
        .iter()
        .rev()
        .max_by_key(|s| photo_size_bytes(s))
}

pub fn declared_document_size(message: &Value) -> Option<i64> {
    let payload = downloadable_media_payload(&message["media"]);
    let document = &payload["document"];
    let photo = &payload["photo"];
    if !document.is_null() {
        return document["size"].as_i64().filter(|&n| n > 0);
    }
    let videos = &photo["video_sizes"];
    if !videos.is_null() && !videos.as_array().is_some_and(Vec::is_empty) {
        return None;
    }
    largest_photo(photo)
        .map(photo_size_bytes)
        .filter(|&n| n > 0)
}

/// Exactly five nullable columns, including the declared (pre-download) size.
pub fn extract_media_attributes(media: &Value) -> Value {
    let payload = downloadable_media_payload(media);
    let doc = &payload["document"];
    let mut attrs =
        json!({"file_size":null, "mime_type":null, "width":null, "height":null, "duration":null});
    if !doc.is_null() {
        attrs["file_size"] = doc["size"].clone();
        attrs["mime_type"] = doc["mime_type"].clone();
        for attr in items(&doc["attributes"]) {
            if attr.get("w").is_some() && attr.get("h").is_some() {
                attrs["width"] = attr["w"].clone();
                attrs["height"] = attr["h"].clone();
            }
            if let Some(duration) = attr.get("duration") {
                attrs["duration"] = if duration.is_f64() {
                    (duration.as_f64().unwrap().round_ties_even() as i64).into()
                } else {
                    duration.clone()
                };
            }
        }
    } else if let Some(size) = largest_photo(&payload["photo"]) {
        let bytes = photo_size_bytes(size);
        if bytes != 0 {
            attrs["file_size"] = bytes.into();
        }
        attrs["width"] = size["w"].clone();
        attrs["height"] = size["h"].clone();
    }
    attrs
}

fn mime(value: &str) -> &str {
    value.split(';').next().unwrap_or_default().trim()
}

/// Config fields are arrays of archive kinds and MIME strings. Missing or
/// empty lists leave the corresponding filter open.
pub fn media_download_allowed(config: &Value, media: &Value, media_type: Option<&str>) -> bool {
    if media_type.is_some_and(|t| METADATA_ONLY_MEDIA_TYPES.contains(&t)) {
        return true;
    }
    let allowed = items(&config["download_media_types"]);
    if !allowed.is_empty() && !allowed.iter().any(|v| v.as_str() == media_type) {
        return false;
    }
    let types = items(&config["download_document_mime_types"]);
    if media_type != Some("document") || types.is_empty() {
        return true;
    }
    let doc = &downloadable_media_payload(media)["document"];
    let declared = mime(doc["mime_type"].as_str().unwrap_or_default());
    let extension = items(&doc["attributes"])
        .iter()
        .find_map(|a| nonempty(&a["file_name"]))
        .and_then(|s| std::path::Path::new(s).extension())
        .and_then(|s| s.to_str());
    types.iter().filter_map(Value::as_str).map(mime).any(|m| {
        declared.eq_ignore_ascii_case(m)
            || extension.is_some_and(|ext| {
                mime_guess::get_mime_extensions_str(m)
                    .is_some_and(|exts| exts.iter().any(|e| e.eq_ignore_ascii_case(ext)))
            })
    })
}
