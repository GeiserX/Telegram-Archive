// SPDX-License-Identifier: GPL-3.0-or-later
//! Telegram objects with one value that PostgreSQL refuses, and what the
//! archive stores of it. Shared by the tests of the backup, live and gap fill.
#![allow(dead_code)]
use super::cluster::{huge, list};
use ta_db::Database;
use ta_telegram::tl::{Deserializable, Serializable, enums as e, types as t};

pub const Z: &str = "a\0b";
const CLEAN: &str = "a\u{fffd}b";
fn long(n: usize) -> String {
    "x".repeat(n)
}

/// What the archive holds of the bad value in message 3 of this chat.
pub async fn stored(db: &Database, case: &str, chat: i64) -> String {
    let media = format!("FROM media WHERE message_id=3 AND chat_id={chat}");
    let message = format!("FROM messages WHERE id=3 AND chat_id={chat}");
    let person = "FROM users WHERE id=21";
    let sql = match case {
        "mime_101" | "mime_nul" => format!("SELECT mime_type {media}"),
        "file_300" | "file_nul" => {
            format!("SELECT CAST(length(file_name)<=255 AS TEXT) {media}")
        }
        "video_dur" => format!("SELECT CAST(duration AS TEXT) {media}"),
        "size_big" => format!("SELECT CAST(file_size AS TEXT) {media}"),
        "quote_nul" => format!("SELECT reply_to_text {message}"),
        "author_nul" | "poll_nul" => format!("SELECT raw_data {message}"),
        "emoji_60" | "emoji_nul" => {
            format!("SELECT emoji FROM reactions WHERE message_id=3 AND chat_id={chat}")
        }
        "name_nul" => format!("SELECT sender_name {message}"),
        "first_300" => format!("SELECT first_name {person}"),
        "last_300" => format!("SELECT last_name {person}"),
        "username_300" => format!("SELECT username {person}"),
        "phone_60" => format!("SELECT phone {person}"),
        "title_nul" | "title_300" => format!("SELECT title FROM chats WHERE id={chat}"),
        "username_chat_300" => format!("SELECT username FROM chats WHERE id={chat}"),
        _ => format!("SELECT text {message}"),
    };
    list(db, &sql).await
}

/// The value 9.16.2 stores. SQLite takes the value as it came.
pub fn expected(case: &str, pg: bool) -> String {
    let cut = |n: usize, limit: usize| long(if pg { limit.min(n) } else { n });
    let text = if pg { CLEAN } else { Z };
    match case {
        "control_doc" => "m3".into(),
        "mime_101" => format!("a/{}", cut(99, 98)),
        "mime_nul" => format!("a/{}b", if pg { '\u{fffd}' } else { '\0' }),
        "file_300" | "file_nul" => if pg { "true" } else { "1" }.into(),
        // Unknown on both: no whole number of 32 bits.
        "video_dur" => "NULL".into(),
        "size_big" => i64::MAX.to_string(),
        "emoji_60" => "e".repeat(if pg { 50 } else { 60 }),
        "first_300" | "last_300" | "username_300" | "title_300" | "username_chat_300" => {
            cut(300, 255)
        }
        "phone_60" => "1".repeat(if pg { 50 } else { 60 }),
        // Too big to search: the message is set aside.
        "text_huge" if pg => String::new(),
        "text_huge" => huge(),
        _ => text.into(),
    }
}

/// Compare without printing a value of a million characters.
pub async fn check(db: &Database, case: &str, chat: i64) {
    let stored = stored(db, case, chat).await;
    let pg = db.is_postgres();
    if matches!(case, "author_nul" | "poll_nul") {
        let (bad, clean) = (r"a\u0000b", r"a\ufffdb");
        assert!(stored.contains(if pg { clean } else { bad }), "{case}");
        assert!(!stored.contains(if pg { bad } else { clean }), "{case}");
        return;
    }
    let (n, short) = (
        stored.chars().count(),
        stored.chars().take(20).collect::<String>(),
    );
    assert!(
        stored == expected(case, pg),
        "{case} {pg}: {n} characters, {short:?}"
    );
}

pub const CASES: &[&str] = &[
    "control_doc",
    "mime_101",
    "mime_nul",
    "file_300",
    "file_nul",
    "video_dur",
    "size_big",
    "text_nul",
    "caption_nul",
    "quote_nul",
    "author_nul",
    "poll_nul",
    "emoji_60",
    "emoji_nul",
    "name_nul",
    "first_300",
    "last_300",
    "username_300",
    "phone_60",
    "title_nul",
    "title_300",
    "username_chat_300",
    "text_huge",
];

pub fn title(case: &str) -> String {
    match case {
        "title_nul" => Z.into(),
        "title_300" => long(300),
        _ => "Room".into(),
    }
}
pub fn user(id: i64, case: &str) -> t::User {
    let mut bytes = vec![0; 8];
    bytes.extend(id.to_bytes());
    let mut u = t::User::from_bytes(&bytes).unwrap();
    u.first_name = Some("Person".into());
    match case {
        "name_nul" => u.first_name = Some(Z.into()),
        "first_300" => u.first_name = Some(long(300)),
        "last_300" => u.last_name = Some(long(300)),
        "username_300" => u.username = Some(long(300)),
        "phone_60" => u.phone = Some("1".repeat(60)),
        _ => {}
    }
    u
}
pub fn file(id: i64, mime: &str, name: &str, size: i64, duration: Option<f64>) -> e::MessageMedia {
    let mut attributes = vec![
        t::DocumentAttributeFilename {
            file_name: name.into(),
        }
        .into(),
    ];
    if let Some(duration) = duration {
        attributes.push(
            t::DocumentAttributeVideo {
                round_message: false,
                supports_streaming: false,
                nosound: false,
                duration,
                w: 10,
                h: 10,
                preload_prefix_size: None,
                video_start_ts: None,
                video_codec: None,
            }
            .into(),
        );
    }
    t::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: false,
        document: Some(
            t::Document {
                id,
                access_hash: 0,
                file_reference: vec![],
                date: 1,
                mime_type: mime.into(),
                size,
                thumbs: None,
                video_thumbs: None,
                dc_id: 1,
                attributes,
            }
            .into(),
        ),
        alt_documents: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    }
    .into()
}
fn label(text: &str) -> e::TextWithEntities {
    t::TextWithEntities {
        text: text.into(),
        entities: vec![],
    }
    .into()
}
fn poll() -> e::MessageMedia {
    t::MessageMediaPoll {
        poll: t::Poll {
            id: 901,
            closed: false,
            public_voters: false,
            multiple_choice: false,
            quiz: false,
            open_answers: false,
            revoting_disabled: false,
            shuffle_answers: false,
            hide_results_until_close: false,
            creator: false,
            subscribers_only: false,
            question: label(Z),
            answers: vec![
                t::PollAnswer {
                    text: label(Z),
                    option: vec![0],
                    media: None,
                    added_by: None,
                    date: None,
                }
                .into(),
            ],
            close_period: None,
            close_date: None,
            countries_iso2: None,
            hash: 0,
        }
        .into(),
        results: t::PollResults {
            min: false,
            has_unread_votes: false,
            can_view_stats: false,
            results: None,
            total_voters: Some(3),
            recent_voters: None,
            solution: None,
            solution_entities: None,
            solution_media: None,
        }
        .into(),
        attached_media: None,
    }
    .into()
}
/// Message 3 carries the case and comes from person 21. Message 4 has a good file.
pub fn message(peer: e::Peer, id: i32, case: Option<&str>) -> t::Message {
    let mut bytes = vec![0; 8];
    bytes.extend(id.to_bytes());
    bytes.extend(peer.to_bytes());
    bytes.extend((1_700_000_000 + id).to_bytes());
    bytes.extend(format!("m{id}").to_bytes());
    let mut m = t::Message::from_bytes(&bytes).unwrap();
    m.from_id = Some(
        t::PeerUser {
            user_id: if id == 3 && case.is_some() { 21 } else { 20 },
        }
        .into(),
    );
    if id == 4 && case.is_some() {
        m.media = Some(file(904, "a/b", "g.bin", 3, None));
    }
    let Some(case) = case.filter(|_| id == 3) else {
        return m;
    };
    let octet = "application/octet-stream";
    match case {
        "control_doc" => m.media = Some(file(900, octet, "f.bin", 3, None)),
        "mime_101" => m.media = Some(file(900, &format!("a/{}", long(99)), "f.bin", 3, None)),
        "mime_nul" => m.media = Some(file(900, "a/\0b", "f.bin", 3, None)),
        "file_300" => m.media = Some(file(900, octet, &format!("{}.bin", long(296)), 3, None)),
        "file_nul" => m.media = Some(file(900, octet, "n\0n.bin", 3, None)),
        "video_dur" => m.media = Some(file(900, "video/mp4", "f.bin", 3, Some(1e12))),
        "size_big" => m.media = Some(file(900, octet, "f.bin", i64::MAX, None)),
        "text_nul" => m.message = Z.into(),
        "text_huge" => m.message = huge(),
        "caption_nul" => {
            m.message = Z.into();
            m.media = Some(file(901, "a/b", "f.bin", 3, None));
        }
        "quote_nul" => {
            let mut r = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
            r.reply_to_msg_id = Some(1);
            r.quote = true;
            r.quote_text = Some(Z.into());
            m.reply_to = Some(r.into());
        }
        "author_nul" => m.post_author = Some(Z.into()),
        "poll_nul" => {
            m.message = String::new();
            m.media = Some(poll());
        }
        "emoji_60" | "emoji_nul" => {
            let emoticon = if case == "emoji_60" {
                "e".repeat(60)
            } else {
                Z.into()
            };
            m.reactions = Some(
                t::MessageReactions {
                    min: false,
                    can_see_list: false,
                    reactions_as_tags: false,
                    recent_reactions: None,
                    top_reactors: None,
                    results: vec![
                        t::ReactionCount {
                            chosen_order: None,
                            reaction: t::ReactionEmoji { emoticon }.into(),
                            count: 1,
                        }
                        .into(),
                    ],
                }
                .into(),
            );
        }
        _ => {}
    }
    m
}
