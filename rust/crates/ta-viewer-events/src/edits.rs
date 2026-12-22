//! Match one notification to one observed edit, regardless of which arrives
//! first. Neither source can assume that the other is running.
use chrono::{DateTime, NaiveDateTime};
use serde_json::Value;
use std::{
    collections::VecDeque,
    hash::{DefaultHasher, Hash, Hasher},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Source {
    Poll,
    Notification,
}

#[derive(Default)]
pub(super) struct PendingEdits(VecDeque<Edit>);

struct Edit {
    source: Source,
    message: i64,
    date: Option<NaiveDateTime>,
    observed: Instant,
    text: u64,
    shortened: Option<u64>,
    entities: Option<u64>,
    media_url: Option<u64>,
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

impl Edit {
    fn from_frame(source: Source, frame: &Value) -> Option<Self> {
        let date = match &frame["edit_date"] {
            Value::Null => None,
            Value::String(s) => Some(
                s.parse::<NaiveDateTime>()
                    .or_else(|_| DateTime::parse_from_rfc3339(s).map(|v| v.naive_utc()))
                    .or_else(|_| NaiveDateTime::parse_from_str(s, "%F %T%.f"))
                    .ok()?,
            ),
            _ => return None,
        };
        let text = frame["new_text"].as_str().unwrap_or_default();
        // ta-notify caps text at 500 characters and may omit entities and
        // media. Keep only fingerprints, never a second copy of the payload.
        let shortened = if source == Source::Poll {
            text.char_indices()
                .nth(500)
                .map(|(end, _)| fingerprint(format!("{}…", &text[..end])))
        } else {
            None
        };
        Some(Self {
            source,
            message: frame["message_id"].as_i64()?,
            date,
            observed: Instant::now(),
            text: fingerprint(text),
            shortened,
            // A replacement's public URL includes its revision, but it is
            // absent until the file is available. Only compare known URLs.
            media_url: frame["media"]["url"].as_str().map(fingerprint),
            entities: frame
                .get("entities")
                .map(|v| fingerprint(v.as_array().filter(|a| !a.is_empty()))),
        })
    }

    fn matches(&self, other: &Self) -> bool {
        self.source != other.source
            && self.message == other.message
            && self.date == other.date
            && (self.date.is_some() || self.observed.elapsed() < Duration::from_secs(30))
            && (self.text == other.text
                || self.shortened == Some(other.text)
                || other.shortened == Some(self.text))
            && !matches!((self.media_url, other.media_url), (Some(a), Some(b)) if a != b)
            && !matches!((self.entities, other.entities), (Some(a), Some(b)) if a != b)
    }
}

impl PendingEdits {
    pub(super) fn should_send(&mut self, source: Source, frame: &Value) -> bool {
        // A late sender name repeats the edit fields but is no edit.
        if frame["type"] != "edit" || !frame["sender_name"].is_null() {
            return true;
        }
        let Some(edit) = Edit::from_frame(source, frame) else {
            return true;
        };
        if let Some(index) = self.0.iter().position(|prior| prior.matches(&edit)) {
            self.0.remove(index);
            return false;
        }
        // Bound unmatched edits even on polling-only installations.
        if self.0.len() == 256 {
            self.0.pop_front();
        }
        self.0.push_back(edit);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PendingEdits,
        Source::{Notification, Poll},
    };
    use serde_json::json;

    #[test]
    fn pair_once_even_with_interleaved_same_second_edits() {
        let mut pending = PendingEdits::default();
        let first = json!({"type":"edit","message_id":5,"edit_date":"2024-01-03T12:00:00",
            "new_text":"a","entities":[{"type":"bold"}]});
        let mut second = first.clone();
        second["entities"] = json!([]);
        let mut third = second.clone();
        third["new_text"] = json!("b");

        assert!(pending.should_send(Poll, &first));
        assert!(pending.should_send(Notification, &second));
        assert!(pending.should_send(Poll, &third));
        assert!(!pending.should_send(Notification, &first));
        second["entities"] = json!(null);
        assert!(!pending.should_send(Poll, &second));
        assert!(!pending.should_send(Notification, &third));
        // A revert is a real edit even in the same second.
        assert!(pending.should_send(Poll, &first));
        assert!(pending.should_send(Poll, &first));
    }

    #[test]
    fn distinct_attachments_and_undated_edits() {
        let mut pending = PendingEdits::default();
        let mut edit = json!({"type":"edit","message_id":5,"new_text":"",
            "media":{"url":"/media/one/5_photo?v=1"}});
        assert!(pending.should_send(Notification, &edit));
        edit["media"]["url"] = json!("/media/one/5_photo?v=2");
        assert!(pending.should_send(Poll, &edit));
        assert!(!pending.should_send(Notification, &edit));
        edit["media"]["url"] = json!(null);
        assert!(!pending.should_send(Poll, &edit));
    }

    #[test]
    fn a_name_is_no_edit_to_pair() {
        let mut pending = PendingEdits::default();
        let edit =
            json!({"type":"edit","message_id":5,"new_text":"a","edit_date":"2024-01-03T12:00:00"});
        let mut name = edit.clone();
        name["sender_name"] = json!("Test User");
        assert!(pending.should_send(Poll, &edit));
        assert!(pending.should_send(Notification, &name));
        // The edit's own notification still finds its pair.
        assert!(!pending.should_send(Notification, &edit));
    }

    #[test]
    fn match_truncated_notifications_without_conflating_different_revisions() {
        let mut pending = PendingEdits::default();
        let prefix = "λ".repeat(500);
        let full = json!({"type":"edit","message_id":5,"new_text":format!("{prefix}abc"),
            "edit_date":"2024-01-03T12:00:00","entities":[1]});
        let mut short = json!({"type":"edit","message_id":5,"new_text":format!("{prefix}…"),
            "edit_date":"2024-01-03T12:00:00.000000Z"});
        assert!(pending.should_send(Notification, &short));
        short["edit_date"] = json!("2024-01-03T12:00:01");
        assert!(pending.should_send(Notification, &short));
        assert!(!pending.should_send(Poll, &full));
        assert!(pending.should_send(Poll, &full));
    }
}
