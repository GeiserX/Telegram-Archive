//! Dialogue is authored in fixtures/messages.json. Times there are minutes
//! from the run clock (or the most recent 09:00 UTC for calendar events).
//! Reaction moves and snapshot times are offsets from the original message.
use std::collections::BTreeMap;

use chrono::{Duration, NaiveDateTime, Timelike};
use rand_mt::Mt;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::media::Media;

pub const PERSONAL: i64 = 7000001;
pub const WORK: i64 = 7000002;
pub const HIKERS: i64 = -1001900000001;
pub const MAKERS: i64 = -1001900000002;
pub const HARBOR: i64 = -1001900000003;
pub const BOOKS: i64 = -4012345678;
pub const JUNIPER: i64 = 7100001;
pub const ORSON: i64 = 7100002;
pub const KOFI: i64 = 7100003;
pub const MIRELA: i64 = 7100004;
pub const TOBIAS: i64 = 7100005;
const PRIYA: i64 = 7100006;
const ESME: i64 = 7100007;
const HUGO: i64 = 7100008;
const WREN: i64 = 7100009;
const DAX: i64 = 7100010;
const LIOR: i64 = 7100011;
const NOOR: i64 = 7100012;
const GARDEN: i64 = -1001900000004;
const PLATFORM: i64 = -1001900000010;
const RELEASES: i64 = -1001900000011;
const DAY: i64 = 1440;

pub type Users = BTreeMap<i64, (String, String, Option<String>)>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chat {
    pub account: i64,
    pub id: i64,
    pub first_id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub username: Option<String>,
    pub participants_count: Option<i64>,
    pub avatar: Option<String>,
    #[serde(default)]
    pub is_forum: i64,
    #[serde(default)]
    pub is_archived: i64,
}

#[derive(Clone, Deserialize)]
pub struct Snapshot {
    pub kind: String,
    pub after: i64,
    pub payload: Value,
    pub source: String,
}
pub type States = Vec<(i64, i64)>;

#[derive(Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Message {
    pub minutes: i64,
    pub from_nine: bool,
    pub sender: Option<i64>,
    pub text: String,
    pub raw: Value,
    pub media: Option<Media>,
    pub pinned: bool,
    pub topic: Option<i64>,
    pub reply: Option<i64>,
    pub forward: Option<(i64, i64, String)>,
    pub album: bool,
    pub versions: Vec<(String, Option<Value>)>,
    pub edit_source: Option<String>,
    pub edited_after: i64,
    pub reacted_after: Option<i64>,
    pub deleted_after: Option<i64>,
    pub react: Vec<(String, i64)>,
    pub moves: Vec<(String, States)>,
    pub snapshots: Vec<Snapshot>,
}
impl Message {
    pub fn date(&self, now: NaiveDateTime) -> NaiveDateTime {
        let mut base = now;
        if self.from_nine {
            base = now.date().and_hms_opt(9, 0, 0).unwrap();
            if base > now {
                base -= Duration::days(1);
            }
        }
        base + Duration::minutes(self.minutes)
    }

    pub fn edit_date(&self, date: NaiveDateTime) -> Option<NaiveDateTime> {
        let delay = self.reacted_after.or_else(|| {
            (!self.versions.is_empty())
                .then_some(self.edited_after + 2 * self.versions.len() as i64 + 1)
        });
        delay.map(|d| date + Duration::minutes(d))
    }
}

#[derive(Deserialize)]
pub struct Topic {
    pub title: String,
    pub emoji: Option<String>,
    pub color: i64,
    lines: Vec<String>,
    #[serde(skip)]
    pub id: i64,
    #[serde(skip)]
    pub minutes: i64,
}

pub struct Batch {
    pub first: i64,
    pub messages: Vec<Message>,
    pub topics: Vec<Topic>,
}

// Match random.Random(integer), including rejection sampling and the order
// of the two words in getrandbits. Media use independent streams.
pub struct Random(Mt);
impl Random {
    pub fn new(seed: u32) -> Self {
        Self(Mt::new_with_key([seed]))
    }
    pub fn unit(&mut self) -> f64 {
        let a = self.0.next_u32() >> 5;
        let b = self.0.next_u32() >> 6;
        (f64::from(a) * 67108864.0 + f64::from(b)) / 9007199254740992.0
    }
    pub fn between(&mut self, min: i64, max: i64) -> i64 {
        let n = max - min + 1;
        let bits = 64 - n.leading_zeros();
        loop {
            let low = i64::from(self.0.next_u32());
            let x = if bits <= 32 {
                low >> (32 - bits)
            } else {
                low | (i64::from(self.0.next_u32() >> (64 - bits)) << 32)
            };
            if x < n {
                return min + x;
            }
        }
    }
    fn pick<T: Clone>(&mut self, choices: &[T]) -> T {
        choices[self.between(0, choices.len() as i64 - 1) as usize].clone()
    }
}

pub struct Script {
    now: NaiveDateTime,
    rng: Random,
    filler: BTreeMap<String, Vec<String>>,
    dialogue: BTreeMap<String, Vec<Message>>,
}

impl Script {
    pub fn new(now: NaiveDateTime) -> anyhow::Result<Self> {
        Ok(Self {
            now,
            rng: Random::new(42),
            filler: serde_json::from_str(include_str!("../fixtures/filler.json"))?,
            dialogue: serde_json::from_str(include_str!("../fixtures/messages.json"))?,
        })
    }
    fn spread(&mut self, start: i64, end: i64, count: usize) -> Vec<i64> {
        let mut times = Vec::with_capacity(count);
        while times.len() < count {
            let offset = start + (self.rng.unit() * ((end - start) as f64)) as i64;
            if (8..=22).contains(&(self.now + Duration::minutes(offset)).hour()) {
                times.push(offset)
            }
        }
        times.sort_unstable();
        times
    }
    fn chatter(
        &mut self,
        pool: &str,
        members: &[i64],
        start: i64,
        end: i64,
        count: usize,
    ) -> Vec<Message> {
        self.spread(start, end, count)
            .into_iter()
            .map(|minutes| Message {
                minutes,
                sender: Some(self.rng.pick(members)),
                text: self.rng.pick(&self.filler[pool]),
                ..Message::default()
            })
            .collect()
    }
    fn hikers(&mut self) -> Vec<Message> {
        let members = [JUNIPER, ORSON, KOFI, ESME, HUGO, PERSONAL];
        let mut lines = self.dialogue["hikers"].clone().into_iter();
        let mut events = vec![lines.next().unwrap()];
        events.extend(self.chatter("hikers", &members, -43 * DAY, -30 * DAY, 22));
        for (i, cap) in [
            "Lake loop at sunrise",
            "",
            "Top of the pass",
            "",
            "The long way back",
            "Worth the climb",
        ]
        .into_iter()
        .enumerate()
        {
            let mut msg = Message {
                minutes: -(29 - 3 * i as i64) * DAY + self.rng.between(1, 8) * 60,
                sender: Some(self.rng.pick(&members[..5])),
                text: cap.into(),
                media: Some(Media::photo(10 + i as u32)),
                ..Message::default()
            };
            if !cap.is_empty() {
                msg.react.push(("❤️".into(), self.rng.between(1, 5)))
            }
            if i == 0 {
                msg.moves.push(("🔥".into(), vec![(1, 1), (0, DAY + 120)]))
            }
            if i == 3 {
                msg.moves.push(("👍".into(), vec![(1, 1), (0, 60)]))
            }
            events.push(msg);
        }
        events.extend(self.chatter("hikers", &members, -27 * DAY, -3 * DAY, 26));
        let album = self.rng.between(10_i64.pow(15), 10_i64.pow(16));
        for mut msg in lines {
            if msg.album {
                msg.raw["grouped_id"] = json!(album);
            }
            events.push(msg);
        }
        events
    }
    fn forum(&mut self, batch: &mut Batch) -> anyhow::Result<()> {
        batch.topics = serde_json::from_str(include_str!("../fixtures/topics.json"))?;
        for topic in &mut batch.topics {
            topic.minutes = -self.rng.between(20, 40) * DAY;
            topic.id = batch.first + batch.messages.len() as i64;
            let root = (topic.id != 1).then_some(topic.id);
            if root.is_some() {
                batch.messages.push(Message {
                    sender: Some(DAX),
                    minutes: topic.minutes,
                    topic: root,
                    raw: json!({
                        "service_type": "service",
                        "action_type": "topic_create",
                        "new_title": topic.title
                    }),
                    ..Message::default()
                });
            }
            let end = -self.rng.between(2, 70) * 60;
            let times = self.spread(topic.minutes + 60, end, topic.lines.len() + 6);
            let mut lines: Vec<_> = (0..6)
                .map(|_| self.rng.pick(&self.filler["makers"]))
                .collect();
            lines.append(&mut topic.lines);
            for (i, (minutes, text)) in times.into_iter().zip(lines).enumerate() {
                let mut msg = Message {
                    minutes,
                    topic: root,
                    sender: Some(self.rng.pick(&[DAX, WREN, TOBIAS, KOFI, LIOR, PERSONAL])),
                    media: text
                        .starts_with("Printed a new handle")
                        .then(|| Media::photo(40)),
                    text,
                    ..Message::default()
                };
                if i % 4 == 0 {
                    msg.react.push(("👏".into(), self.rng.between(1, 6)))
                }
                batch.messages.push(msg);
            }
        }
        Ok(())
    }
    fn channel(&mut self, harbor: bool) -> Vec<Message> {
        let (name, start, end) = if harbor {
            ("harbor", -45 * DAY, -300)
        } else {
            ("releases", -28 * DAY, -2 * DAY)
        };
        let mut posts = self.dialogue[name].clone();
        let times = self.spread(start, end, posts.len());
        for (msg, time) in posts.iter_mut().zip(times) {
            msg.minutes = time;
            msg.react = if !harbor {
                vec![("🎉".into(), self.rng.between(4, 20))]
            } else if msg.media.is_some() {
                vec![
                    ("👍".into(), self.rng.between(8, 60)),
                    ("❤️".into(), self.rng.between(2, 30)),
                ]
            } else {
                vec![("👍".into(), self.rng.between(3, 25))]
            };
        }
        posts
    }

    pub fn batches(&mut self, chat: &Chat) -> anyhow::Result<Vec<Batch>> {
        let mut batches = Vec::new();
        let mut batch = Batch {
            first: chat.first_id,
            messages: vec![],
            topics: vec![],
        };
        let name = match chat.id {
            HIKERS => {
                batch.messages = self.hikers();
                None
            }
            MAKERS => {
                self.forum(&mut batch)?;
                None
            }
            HARBOR | RELEASES => {
                batch.messages = self.channel(chat.id == HARBOR);
                None
            }
            BOOKS => {
                batches.push(Batch {
                    first: chat.first_id,
                    messages: self.dialogue["shapes"].clone(),
                    topics: vec![],
                });
                batch.first = 300;
                batch.messages = self.chatter(
                    "books",
                    &[NOOR, WREN, MIRELA, LIOR, PERSONAL],
                    -42 * DAY,
                    -DAY,
                    34,
                );
                Some("books")
            }
            PLATFORM => {
                batch.messages =
                    self.chatter("platform", &[PRIYA, DAX, LIOR, WORK], -30 * DAY, -360, 40);
                Some("platform")
            }
            PERSONAL | WORK => Some("pair"),
            GARDEN => Some("garden"),
            id => {
                let (name, start, end, count) = match id {
                    JUNIPER => ("juniper", 40, 2, 30),
                    ORSON => ("orson", 35, 4, 16),
                    KOFI => ("kofi", 31, 1, 14),
                    MIRELA => ("mirela", 50, 20, 14),
                    TOBIAS => ("tobias", 36, 6, 14),
                    PRIYA => ("priya", 20, 5, 12),
                    _ => anyhow::bail!("unexpected demo chat"),
                };
                batch.messages = self.chatter(
                    "casual",
                    &[id, if chat.account == 1 { PERSONAL } else { WORK }],
                    -start * DAY,
                    -end * DAY,
                    count,
                );
                Some(name)
            }
        };
        if let Some(name) = name {
            batch.messages.extend_from_slice(&self.dialogue[name]);
        }
        batches.push(batch);
        Ok(batches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;

    // Digests of the Python build(now) dialogue, in insertion order. These
    // straddle the 09:00 anchor and cover sender choices, album IDs, filler
    // rejection sampling, independent account copies and both Book batches.
    #[test]
    fn dialogue_matches_reference_at_day_boundary() -> anyhow::Result<()> {
        let chats: Vec<Chat> = serde_json::from_str(include_str!("../fixtures/chats.json"))?;
        for (clock, expected) in [
            (
                "2024-02-29T08:59:00",
                "de753d6ea577fd6cba80c91d2bc2ce866bf2342b1a984fc41719c76898ac3523",
            ),
            (
                "2024-02-29T09:00:00",
                "0e113bf4b63f40c05eff0171bb66553af161711cdaad2eb22ea1bc6bdb328dc8",
            ),
        ] {
            let now = clock.parse()?;
            let mut script = Script::new(now)?;
            let mut dialogue = String::new();
            for chat in &chats {
                for batch in script.batches(chat)? {
                    for (offset, msg) in batch.messages.iter().enumerate() {
                        writeln!(
                            dialogue,
                            "{}|{}|{}|{}|{}|{}|{}",
                            chat.account,
                            chat.id,
                            batch.first + offset as i64,
                            msg.sender.unwrap_or_default(),
                            msg.date(now),
                            msg.text,
                            msg.raw["grouped_id"].as_i64().unwrap_or_default()
                        )?;
                    }
                }
            }
            assert_eq!(dialogue.lines().count(), 409);
            assert_eq!(crate::media::hash(dialogue.as_bytes()), expected, "{clock}");
        }
        Ok(())
    }
}
