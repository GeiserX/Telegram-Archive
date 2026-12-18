// SPDX-License-Identifier: GPL-3.0-or-later
use super::{e, t};
use serde_json::{Value, json};
use std::{fs, io::Read, path::Path};
use ta_media::{integrity::missing_under_root, layout::resolve_stored_media_path};

pub(super) fn geo(media: &e::MessageMedia) -> Option<&t::GeoPoint> {
    let point = match media {
        e::MessageMedia::Geo(v) => &v.geo,
        e::MessageMedia::Venue(v) => &v.geo,
        e::MessageMedia::GeoLive(v) => &v.geo,
        _ => return None,
    };
    match point {
        e::GeoPoint::Point(p) if p.lat.is_finite() && p.long.is_finite() => Some(p),
        _ => None,
    }
}

fn label(e::TextWithEntities::Entities(t): &e::TextWithEntities) -> &str {
    &t.text
}

pub(super) fn extract(m: &t::Message) -> Option<(&'static str, Value)> {
    let media = m.media.as_ref()?;
    let point =
        geo(media).map(|p| json!({"lat":p.lat,"long":p.long,"accuracy_radius":p.accuracy_radius}));
    let raw = match media {
        e::MessageMedia::Geo(_) => json!({"_":"MessageMediaGeo","geo":point}),
        e::MessageMedia::GeoLive(v) => {
            json!({"_":"MessageMediaGeoLive","geo":point,"period":v.period,"heading":v.heading})
        }
        e::MessageMedia::Venue(v) => {
            json!({"_":"MessageMediaVenue","geo":point,"title":v.title,"address":v.address,
            "provider":v.provider,"venue_id":v.venue_id,"venue_type":v.venue_type})
        }
        e::MessageMedia::Contact(v) => {
            json!({"_":"MessageMediaContact","user_id":v.user_id,"first_name":v.first_name,
            "last_name":v.last_name,"phone_number":v.phone_number,"vcard":v.vcard})
        }
        e::MessageMedia::Poll(v) => {
            let e::Poll::Poll(p) = &v.poll;
            let e::PollResults::Results(r) = &v.results;
            let answers = p
                .answers
                .iter()
                .filter_map(|a| match a {
                    e::PollAnswer::Answer(a) => {
                        Some(json!({"text":label(&a.text),"option":a.option}))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            let results=r.results.iter().flatten().map(|e::PollAnswerVoters::Voters(a)|
                json!({"option":a.option,"voters":a.voters,"correct":a.correct})).collect::<Vec<_>>();
            json!({"_":"MessageMediaPoll","poll":{"id":p.id,"answers":answers,"question":label(&p.question),
                "closed":p.closed,"public_voters":p.public_voters,"multiple_choice":p.multiple_choice,"quiz":p.quiz},
                "results":{"total_voters":r.total_voters,"results":results}})
        }
        _ => return None,
    };
    let seen =
        chrono::DateTime::from_timestamp(i64::from(m.edit_date.unwrap_or(m.date)), 0)?.to_rfc3339();
    ta_messages::extract_media_payload(&raw, Some(&seen))
}

pub(super) enum Leftover {
    Clear,
    Recover(Value),
}

// None means preserve the link. Require a visible root and never read a
// vCard outside it, even if an archived absolute path or symlink points there.
pub(super) fn leftover(
    root: Option<&Path>,
    stored: &str,
    kind: &str,
    present: bool,
) -> Option<Leftover> {
    let root = root?;
    let path = resolve_stored_media_path(root, Path::new(stored))?;
    if present || missing_under_root(&path, root) {
        return Some(Leftover::Clear);
    }
    let real = path.canonicalize().ok()?;
    if !real.starts_with(root) {
        return None;
    }
    let meta = real.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() == 0 {
        return Some(Leftover::Clear);
    }
    let limit = ta_messages::VCARD_MAX_BYTES as u64;
    if kind != "contact" || meta.len() > limit {
        return None;
    }
    let mut data = Vec::new();
    fs::File::open(real)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut data)
        .ok()?;
    ta_messages::contact_payload_from_vcard(&data).map(Leftover::Recover)
}
