// SPDX-License-Identifier: GPL-3.0-or-later
//! One offline UpdateAndPeers envelope against the harness's synthetic archive.
use chrono::DateTime;
use grammers_session::updates::State;
use serde_json::{Value, json};
use std::{collections::HashMap, env, io, path::PathBuf, sync::Mutex};
use ta_backup::{Client, Document, Folder, Message, Result, User};
use ta_config::Config;
use ta_db::Database;
use ta_listener::{Listener, Senders};
use ta_telegram::{
    UpdateAndPeers,
    tl::{Deserializable, Serializable, enums as e, types as t},
};

#[derive(Default)]
struct Traffic {
    files: HashMap<(i64, i64, i64), Vec<u8>>,
    trace: Vec<Value>,
}

impl Client for Traffic {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!("unexpected dialogs request")
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!("unexpected history request")
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        panic!("unexpected history read")
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        panic!("unexpected pin query")
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        panic!("unexpected folder query")
    }
    async fn download(&mut self, chat: i64, id: i64, doc: &Document) -> Result<Vec<u8>> {
        let bytes = &self.files[&(chat, id, doc.id)];
        self.trace
            .push(json!(["download", id, doc.id, bytes.len()]));
        Ok(bytes.clone())
    }
}

/// The account's client for senders that an update names only by id.
struct Members {
    users: HashMap<i64, t::User>,
    refused: Vec<i64>,
    trace: Mutex<Vec<Value>>,
}

impl Members {
    fn new(input: &Value) -> Self {
        let list = |key: &str| input[key].as_array().cloned().unwrap_or_default();
        Self {
            users: list("senders")
                .iter()
                .map(|entry| {
                    // Flags (first_name and an optional last_name), flags2, id and the names.
                    let last = entry["last_name"].as_str();
                    let flags = 2_i32 | (i32::from(last.is_some()) << 2);
                    let id = entry["id"].as_i64().unwrap();
                    let mut bytes = flags.to_bytes();
                    bytes.extend(0_i32.to_bytes());
                    bytes.extend(id.to_bytes());
                    for name in entry["first_name"].as_str().into_iter().chain(last) {
                        bytes.extend(name.to_owned().to_bytes());
                    }
                    (id, t::User::from_bytes(&bytes).unwrap())
                })
                .collect(),
            refused: list("refused").iter().filter_map(Value::as_i64).collect(),
            trace: Mutex::default(),
        }
    }
}

impl Senders for Members {
    async fn sender(&self, _: i64, _: i32, user: i64) -> ta_telegram::Result<Option<t::User>> {
        self.trace.lock().unwrap().push(json!(["sender", user]));
        if self.refused.contains(&user) {
            return Err(ta_telegram::Error::Rpc {
                code: 400,
                name: "USER_ID_INVALID".into(),
                value: None,
            });
        }
        Ok(self.users.get(&user).cloned())
    }
}

fn timestamp(value: &Value) -> i32 {
    DateTime::parse_from_rfc3339(value.as_str().unwrap())
        .unwrap()
        .timestamp()
        .try_into()
        .unwrap()
}

fn reactions(event: &Value) -> e::MessageReactions {
    let results = event["reactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            t::ReactionCount {
                chosen_order: None,
                reaction: t::ReactionEmoji {
                    emoticon: entry[0].as_str().unwrap().to_owned(),
                }
                .into(),
                count: entry[1].as_i64().unwrap().try_into().unwrap(),
            }
            .into()
        })
        .collect();
    t::MessageReactions {
        min: event["min"] == true,
        can_see_list: false,
        reactions_as_tags: false,
        recent_reactions: None,
        top_reactors: None,
        results,
    }
    .into()
}

impl Traffic {
    fn update(&mut self, chat: i64, peer: &e::Peer, event: &Value, pts: i32) -> e::Update {
        let id: i32 = event["id"].as_i64().unwrap().try_into().unwrap();
        let peer = peer.clone();
        match event["kind"].as_str().unwrap() {
            "reaction" => t::UpdateMessageReactions {
                peer,
                msg_id: id,
                top_msg_id: None,
                saved_peer_id: None,
                reactions: reactions(event),
            }
            .into(),
            "pin" => t::UpdatePinnedMessages {
                peer,
                pinned: event["pinned"].as_bool().unwrap(),
                messages: vec![id],
                pts,
                pts_count: 1,
            }
            .into(),
            "delete" => t::UpdateDeleteMessages {
                messages: vec![id],
                pts,
                pts_count: 1,
            }
            .into(),
            "service" => {
                let user = event["sender"].as_i64().unwrap();
                let users: Vec<_> = event["users"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_i64)
                    .collect();
                let action: e::MessageAction = match event["action"].as_str().unwrap() {
                    "add" => t::MessageActionChatAddUser { users }.into(),
                    "link" => t::MessageActionChatJoinedByLink { inviter_id: user }.into(),
                    "remove" => t::MessageActionChatDeleteUser { user_id: users[0] }.into(),
                    other => panic!("unknown synthetic action {other}"),
                };
                // Decode the mandatory fields with the TL flags clear.
                let mut bytes = 0_i32.to_bytes();
                bytes.extend(id.to_bytes());
                bytes.extend(peer.to_bytes());
                bytes.extend(timestamp(&event["date"]).to_bytes());
                bytes.extend(action.to_bytes());
                let mut m = t::MessageService::from_bytes(&bytes).unwrap();
                m.from_id = Some(t::PeerUser { user_id: user }.into());
                t::UpdateNewMessage {
                    message: m.into(),
                    pts,
                    pts_count: 1,
                }
                .into()
            }
            kind @ ("new" | "edit") => {
                // Decode the mandatory fields with both TL flag words clear.
                let mut bytes = vec![0; 8];
                bytes.extend(id.to_bytes());
                bytes.extend(peer.to_bytes());
                bytes.extend(timestamp(&event["date"]).to_bytes());
                bytes.extend(event["text"].as_str().unwrap().to_owned().to_bytes());
                let mut m = t::Message::from_bytes(&bytes).unwrap();
                // An anonymous group admin sends without from_id (#862).
                m.from_id = match event["sender"].as_i64() {
                    Some(user_id) => Some(t::PeerUser { user_id }.into()),
                    None => (event["anonymous"] != true).then_some(peer),
                };
                m.out = event["out"] == true;
                m.post_author = event["post_author"].as_str().map(str::to_owned);
                m.edit_date = event.get("edit_date").map(timestamp);
                m.reactions = event.get("reactions").map(|_| reactions(event));
                if let Some(doc) = event.get("document") {
                    let payload = hex::decode(doc["hex"].as_str().unwrap()).unwrap();
                    let document = t::Document {
                        id: doc["id"].as_i64().unwrap(),
                        access_hash: 0,
                        file_reference: vec![],
                        date: m.date,
                        mime_type: "application/octet-stream".into(),
                        size: payload.len().try_into().unwrap(),
                        thumbs: None,
                        video_thumbs: None,
                        dc_id: 1,
                        attributes: vec![
                            t::DocumentAttributeFilename {
                                file_name: doc["name"].as_str().unwrap().to_owned(),
                            }
                            .into(),
                        ],
                    };
                    self.files
                        .insert((chat, i64::from(id), document.id), payload);
                    m.media = Some(
                        t::MessageMediaDocument {
                            nopremium: false,
                            spoiler: false,
                            video: false,
                            round: false,
                            voice: false,
                            document: Some(document.into()),
                            alt_documents: None,
                            video_cover: None,
                            video_timestamp: None,
                            ttl_seconds: None,
                        }
                        .into(),
                    );
                }
                if kind == "new" {
                    t::UpdateNewMessage {
                        message: m.into(),
                        pts,
                        pts_count: 1,
                    }
                    .into()
                } else {
                    t::UpdateEditMessage {
                        message: m.into(),
                        pts,
                        pts_count: 1,
                    }
                    .into()
                }
            }
            other => panic!("unknown synthetic event {other}"),
        }
    }

    fn batch(&mut self, input: &Value) -> UpdateAndPeers {
        let bare = input["peer"].as_i64().unwrap();
        let (chat, peer, users, chats): (i64, e::Peer, Vec<e::User>, Vec<e::Chat>) =
            match input["dialog"]["kind"].as_str() {
                None => {
                    // Synthetic user with just first_name present, matching the Python peer.
                    let mut bytes = 2_i32.to_bytes();
                    bytes.extend(0_i32.to_bytes());
                    bytes.extend(bare.to_bytes());
                    bytes.extend("Peer".to_owned().to_bytes());
                    let user = t::User::from_bytes(&bytes).unwrap();
                    let peer = t::PeerUser { user_id: bare }.into();
                    (bare, peer, vec![user.into()], vec![])
                }
                Some("supergroup") => {
                    // Synthetic megagroup: flags (megagroup), flags2, id, title,
                    // chatPhotoEmpty and date, matching the Python dialog.
                    let mut bytes = (1_i32 << 8).to_bytes();
                    bytes.extend(0_i32.to_bytes());
                    bytes.extend(bare.to_bytes());
                    bytes.extend(
                        input["dialog"]["title"]
                            .as_str()
                            .unwrap()
                            .to_owned()
                            .to_bytes(),
                    );
                    bytes.extend(0x37c1_011c_u32.to_bytes());
                    bytes.extend(0_i32.to_bytes());
                    let channel = t::Channel::from_bytes(&bytes).unwrap();
                    let peer = t::PeerChannel { channel_id: bare }.into();
                    (
                        -1_000_000_000_000 - bare,
                        peer,
                        vec![],
                        vec![channel.into()],
                    )
                }
                Some(other) => panic!("unsupported synthetic dialog {other}"),
            };
        let updates = input["updates"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, event)| {
                let seq = i32::try_from(i + 1).unwrap();
                (
                    self.update(chat, &peer, event, seq),
                    State {
                        date: 1,
                        seq,
                        message_box: None,
                    },
                )
            })
            .collect();
        (updates, users, chats)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env::args_os().nth(1).expect("expected archive root"));
    let input: Value = serde_json::from_reader(io::stdin().lock())?;
    let mut traffic = Traffic::default();
    let mut batch = traffic.batch(&input);
    let members = Members::new(&input);
    for event in input["updates"].as_array().unwrap() {
        if event["carried"] == true {
            let user = &members.users[&event["sender"].as_i64().unwrap()];
            batch.1.push(user.clone().into());
        }
    }
    let mut cfg = Config::from_map([
        ("BACKUP_PATH", root.join("backup").to_str().unwrap()),
        ("LISTEN_DELETIONS", "true"),
    ])?;
    cfg.accounts[0].label = "Replay".into();
    let mut extra = env::args_os().skip(2);
    let db = if let Some(flag) = extra.next() {
        let socket = PathBuf::from(extra.next().ok_or("missing socket path")?);
        if flag != "--pg-socket"
            || extra.next().is_some()
            || !socket.is_absolute()
            || socket != root.parent().ok_or("missing replay root")?.join("socket")
            || root.file_name().is_none_or(|name| name != "candidate")
        {
            return Err("expected private replay socket".into());
        }
        let options = sqlx::postgres::PgConnectOptions::new()
            .socket(socket)
            .port(5432)
            .username("synthetic")
            .database("candidate")
            .ssl_mode(sqlx::postgres::PgSslMode::Disable);
        Database::Postgres(sqlx::PgPool::connect_with(options).await?)
    } else {
        let path = root.join("archive.sqlite");
        let url = path
            .to_str()
            .unwrap()
            .replace('%', "%25")
            .replace('?', "%3F");
        Database::connect(&format!("sqlite:///{url}?mode=rw")).await?
    };
    let mut listener = Listener::open(
        db.clone(),
        cfg.for_account(1).unwrap(),
        input["owner"].as_i64().unwrap(),
    )
    .await?;
    listener.apply(&mut traffic, &batch).await?;
    let mut lookup = listener.sender_lookup().ok_or("lookup is out")?;
    lookup.settle(&members).await;
    drop(lookup);
    traffic.trace.append(&mut members.trace.lock().unwrap());
    let stats = listener.stats();
    let report = json!({
        "traffic": traffic.trace,
        "stats": {
            "new_messages_saved": stats.new_messages_saved,
            "edits_applied": stats.edits_applied,
            "edits_stored_as_new": stats.edits_stored_as_new,
            "edits_skipped": stats.edits_skipped,
            "deletions_applied": stats.deletions_applied,
            "reactions_received": stats.reactions_received,
            "reactions_applied": stats.reactions_applied,
            "pins": stats.pins,
            "errors": stats.errors,
        }
    });
    drop(listener);
    db.close().await;
    println!("{report}");
    Ok(())
}
