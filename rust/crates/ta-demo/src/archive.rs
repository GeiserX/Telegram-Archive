use std::{collections::BTreeMap, fs, num::NonZeroU32, path::Path};

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Duration, NaiveDateTime as Time};
use ring::{
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::json;
use sqlx::{Connection, SqliteConnection as Db};

use crate::{art, media, script::*};

pub fn stamp(t: Time) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0; N];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("random byte generation failed"))?;
    Ok(buf)
}

/// The public id of a chat or a folder, as the archive's migration makes it.
fn reference() -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random::<16>()?))
}

pub async fn seed(db: &mut Db, backup: &Path, now: Time) -> Result<(i64, i64, i64)> {
    let root = backup.join("media");
    let users: Users = serde_json::from_str(include_str!("../fixtures/users.json"))?;
    let chats: Vec<Chat> = serde_json::from_str(include_str!("../fixtures/chats.json"))?;
    let mut script = Script::new(now)?;
    let mut refs = BTreeMap::new();
    let mut tx = db.begin().await?;
    for (id, label, owner) in [(1, "Personal", PERSONAL), (2, "Work", WORK)] {
        sqlx::query(
            "INSERT INTO accounts(id, label, telegram_user_id)
             VALUES (?,?,?)",
        )
        .bind(id)
        .bind(label)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    }
    for (id, (first, last, username)) in &users {
        sqlx::query(
            "INSERT INTO users(id,first_name,last_name,username,is_bot)
             VALUES (?,?,?,?,0)",
        )
        .bind(id)
        .bind(first)
        .bind(last)
        .bind(username)
        .execute(&mut *tx)
        .await?;
    }
    media::emoji(&mut tx, &root, now).await?;
    for (i, chat) in chats.iter().enumerate() {
        let reference = reference()?;
        let person = users.get(&chat.id);
        let photo = chat.avatar.as_ref().map(|_| 5550000 + i as i64);
        sqlx::query(
            "INSERT INTO chats(account_id, id, ref, type, title, username, description,
             participants_count, first_name, last_name, is_forum, is_archived,
             avatar_photo_id, last_synced_message_id)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,0)",
        )
        .bind(chat.account)
        .bind(chat.id)
        .bind(&reference)
        .bind(&chat.kind)
        .bind(&chat.title)
        .bind(person.and_then(|p| p.2.as_ref()).or(chat.username.as_ref()))
        .bind(&chat.description)
        .bind(chat.participants_count)
        .bind(person.map(|p| &p.0))
        .bind(person.map(|p| &p.1))
        .bind(chat.is_forum)
        .bind(chat.is_archived)
        .bind(photo)
        .execute(&mut *tx)
        .await?;
        refs.insert((chat.account, chat.id), reference);
        if let (Some(photo), Some(kind)) = (photo, &chat.avatar) {
            let folder = root.join("avatars").join(if chat.kind == "private" {
                "users"
            } else {
                "chats"
            });
            fs::create_dir_all(&folder)?;
            let old = match chat.id {
                HIKERS => 2,
                KOFI => 1,
                _ => 0,
            };
            for n in 0..=old {
                let key = photo + 1000 * n;
                art::avatar(
                    &folder.join(format!("{}_{key}.jpg", chat.id)),
                    60 + i as u32 * 7 + 2 * n as u32,
                    kind,
                )?;
                sqlx::query(
                    "INSERT INTO avatar_history(account_id, chat_id, photo_id, seen_at)
                     VALUES (?,?,?,?)",
                )
                .bind(chat.account)
                .bind(chat.id)
                .bind(key)
                .bind(stamp(now - Duration::days(150 * n)))
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    for chat in &chats {
        let mut tx = db.begin().await?;
        for batch in script.batches(chat)? {
            for (offset, msg) in batch.messages.iter().enumerate() {
                let id = batch.first + offset as i64;
                let key = Key {
                    account: chat.account,
                    chat: chat.id,
                    id,
                    date: msg.date(now),
                };
                let quote = msg.reply.map(|original| {
                    batch.messages[(original - batch.first) as usize]
                        .text
                        .chars()
                        .take(100)
                        .collect::<String>()
                });
                key.write(&mut tx, &users, msg, quote).await?;
                if let Some(media) = &msg.media {
                    media
                        .write(&mut tx, &root, key, msg.edit_date(key.date))
                        .await?;
                }
            }
            for topic in batch.topics {
                sqlx::query(
                    "INSERT INTO forum_topics(account_id, chat_id, id, title, icon_color,
                     icon_emoji, date, is_pinned, is_closed)
                     VALUES (?,?,?,?,?,?,?,?,?)",
                )
                .bind(chat.account)
                .bind(chat.id)
                .bind(topic.id)
                .bind(&topic.title)
                .bind(topic.color)
                .bind(topic.emoji)
                .bind(stamp(now + Duration::minutes(topic.minutes)))
                .bind(topic.title == "Events")
                .bind(topic.title == "Woodworking")
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
    }
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count)
         SELECT account_id,chat_id,max(id),count(*) FROM messages GROUP BY
         account_id,chat_id",
    )
    .execute(&mut *tx)
    .await?;
    for (id, title, icon, members) in [
        (
            2,
            "Friends",
            "👋",
            &[JUNIPER, ORSON, KOFI, TOBIAS, HIKERS, BOOKS][..],
        ),
        (3, "Hobbies", "🎨", &[HIKERS, MAKERS, HARBOR, BOOKS][..]),
    ] {
        sqlx::query(
            "INSERT INTO chat_folders(account_id,id,ref,title,emoticon,sort_order)
             VALUES (1,?,?,?,?,?)",
        )
        .bind(id)
        .bind(reference()?)
        .bind(title)
        .bind(icon)
        .bind(id - 2)
        .execute(&mut *tx)
        .await?;
        for member in members {
            sqlx::query(
                "INSERT INTO chat_folder_members(account_id,folder_id,chat_id)
                 VALUES (1,?,?)",
            )
            .bind(id)
            .bind(member)
            .execute(&mut *tx)
            .await?;
        }
    }
    access(&mut tx, &refs, now).await?;
    tx.commit().await?;
    statistics(db, backup, now).await
}

#[derive(Clone, Copy)]
pub struct Key {
    pub account: i64,
    pub chat: i64,
    pub id: i64,
    pub date: Time,
}
impl Key {
    async fn write(
        self,
        db: &mut Db,
        users: &Users,
        msg: &Message,
        quote: Option<String>,
    ) -> Result<()> {
        let Self {
            account,
            chat,
            id,
            date,
        } = self;
        let owner = if account == 1 { PERSONAL } else { WORK };
        let sender = msg
            .sender
            .and_then(|uid| users.get(&uid))
            .map(|(f, l, _)| format!("{f} {l}"));
        let mut raw = if msg.raw.is_null() {
            json!({})
        } else {
            msg.raw.clone()
        };
        let origin = msg.forward.as_ref().map(|(peer, mid, name)| {
            raw["forward_from_name"] = json!(name);
            raw["forward_origin"] = json!({"chat_id":peer,"message_id":mid});
            *peer
        });
        if let Some(live) = raw.get_mut("geo_live") {
            live["at"] = json!(format!("{:?}", date + Duration::minutes(14)));
            live["earlier"][0]["at"] = json!(format!("{:?}", date + Duration::minutes(2)));
        }
        let edit = msg.edit_date(date);
        sqlx::query(
            "INSERT INTO messages(account_id, chat_id, id, date, sender_id, sender_name,
             is_outgoing, text, raw_data, reply_to_msg_id, reply_to_text,
             reply_to_top_id, forward_from_id, is_pinned, is_deleted, deleted_at,
             edit_date, edit_hide)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(account)
        .bind(chat)
        .bind(id)
        .bind(stamp(date))
        .bind(msg.sender)
        .bind(sender)
        .bind(msg.sender == Some(owner))
        .bind(&msg.text)
        .bind(raw.to_string())
        .bind(msg.reply)
        .bind(quote)
        .bind(msg.topic)
        .bind(origin)
        .bind(msg.pinned)
        .bind(msg.deleted_after.is_some())
        .bind(
            msg.deleted_after
                .map(|n| stamp(date + Duration::minutes(n))),
        )
        .bind(edit.map(stamp))
        .bind(msg.reacted_after.map(|_| 1))
        .execute(&mut *db)
        .await?;
        let mut version_date = date;
        for (index, (text, entities)) in msg.versions.iter().enumerate() {
            let captured = if index + 1 == msg.versions.len() {
                edit.context("edit missing date")?
            } else {
                date + Duration::minutes(msg.edited_after + 2 * (index as i64 + 1))
            };
            sqlx::query(
                "INSERT INTO message_versions(account_id, chat_id, message_id, text, date,
                 captured_at, change_hash, entities, source)
                 VALUES (?,?,?,?,?,?,?,?,?)",
            )
            .bind(account)
            .bind(chat)
            .bind(id)
            .bind(text)
            .bind(stamp(version_date))
            .bind(stamp(captured))
            .bind(media::hash(
                format!("{account}:{chat}:{id}:{text}").as_bytes(),
            ))
            .bind(entities.as_ref().map(|e| e.to_string()))
            .bind(msg.edit_source.as_deref().unwrap_or("listener"))
            .execute(&mut *db)
            .await?;
            version_date = captured;
        }
        for snap in &msg.snapshots {
            sqlx::query(
                "INSERT INTO message_snapshots(account_id, chat_id, message_id, kind,
                 payload, observed_at, source)
                 VALUES (?,?,?,?,?,?,?)",
            )
            .bind(account)
            .bind(chat)
            .bind(id)
            .bind(&snap.kind)
            .bind(snap.payload.to_string())
            .bind(stamp(date + Duration::minutes(snap.after)))
            .bind(&snap.source)
            .execute(&mut *db)
            .await?;
        }
        for (emoji, count) in &msg.react {
            let voters = users
                .keys()
                .copied()
                .filter(|u| msg.sender.is_some() && Some(*u) != msg.sender && *u != WORK)
                .take(*count as usize)
                .collect::<Vec<_>>();
            self.reaction(db, emoji, &[(*count, 1)], &voters).await?;
        }
        for (emoji, states) in &msg.moves {
            self.reaction(db, emoji, states, &[]).await?
        }
        Ok(())
    }

    async fn reaction(
        self,
        db: &mut Db,
        emoji: &str,
        states: &[(i64, i64)],
        voters: &[i64],
    ) -> Result<()> {
        let Self {
            account,
            chat,
            id,
            date,
        } = self;
        let mut previous = None;
        let mut last_count = 0;
        let mut removed = None;
        for &(count, minutes) in states {
            let seen = stamp(date + Duration::minutes(minutes));
            sqlx::query(
                "INSERT INTO reaction_history(account_id, chat_id, message_id, emoji, count,
                 previous_count, observed_at, source)
                 VALUES (?,?,?,?,?,?,?,'listener')",
            )
            .bind(account)
            .bind(chat)
            .bind(id)
            .bind(emoji)
            .bind(count)
            .bind(previous)
            .bind(&seen)
            .execute(&mut *db)
            .await?;
            previous = Some(count);
            if count > 0 {
                last_count = count;
            }
            removed = (count == 0).then_some(seen);
        }
        for i in 0..voters.len().max(1) {
            sqlx::query(
                "INSERT INTO reactions(account_id, chat_id, message_id, emoji, count,
                 user_id, removed_at)
                 VALUES (?,?,?,?,?,?,?)",
            )
            .bind(account)
            .bind(chat)
            .bind(id)
            .bind(emoji)
            .bind(if voters.is_empty() { last_count } else { 1 })
            .bind(voters.get(i))
            .bind(&removed)
            .execute(&mut *db)
            .await?;
        }
        Ok(())
    }
}

// The viewer hashes passwords with the printable hex salt. Shares use
// the original salt bytes. Both are synthetic, local demo fixtures.
fn verifier(secret: &[u8], salt: &[u8]) -> String {
    let mut out = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(600000).unwrap(),
        salt,
        secret,
        &mut out,
    );
    hex::encode(out)
}

async fn access(db: &mut Db, refs: &BTreeMap<(i64, i64), String>, now: Time) -> Result<()> {
    let family = json!([refs[&(1, HIKERS)], refs[&(1, JUNIPER)], refs[&(1, BOOKS)]]).to_string();
    for (name, active) in [("family", true), ("work-readonly", false)] {
        let salt = hex::encode(random::<16>()?);
        sqlx::query(
            "INSERT INTO viewer_accounts(username, password_hash, salt, created_by,
             is_active, no_download, allowed_accounts, allowed_chat_refs)
             VALUES (?,?,?,'admin',?,?,?,?)",
        )
        .bind(name)
        .bind(verifier(b"demo-viewer-not-a-secret", salt.as_bytes()))
        .bind(salt)
        .bind(active)
        .bind(!active)
        .bind((!active).then_some("[2]"))
        .bind(active.then_some(&family))
        .execute(&mut *db)
        .await?;
    }
    for (label, chat, revoked) in [
        ("Hike photos", HIKERS, false),
        ("Book club link", BOOKS, true),
    ] {
        let salt = random::<16>()?;
        let secret = if revoked {
            URL_SAFE_NO_PAD.encode(random::<24>()?)
        } else {
            "demo-share-link-not-a-secret".to_owned()
        };
        sqlx::query(
            "INSERT INTO viewer_tokens(label, token_hash, token_salt, created_by,
             allowed_chat_ids, allowed_chat_refs, no_download, expires_at, is_revoked,
             use_count, last_used_at)
             VALUES (?,?,?,'admin','[]',?,?,?,?,?,?)",
        )
        .bind(label)
        .bind(verifier(secret.as_bytes(), &salt))
        .bind(hex::encode(salt))
        .bind(json!([refs[&(1, chat)]]).to_string())
        .bind(!revoked)
        .bind((!revoked).then(|| stamp(now + Duration::days(14))))
        .bind(revoked)
        .bind(if revoked { 5 } else { 0 })
        .bind(revoked.then(|| stamp(now - Duration::days(3))))
        .execute(&mut *db)
        .await?;
    }
    for (name, role, action, minutes) in [
        ("admin", "master", "login_success", 190),
        ("admin", "master", "viewer_created", 185),
        ("admin", "master", "token_created", 180),
        ("family", "viewer", "login_failed", 95),
        ("family", "viewer", "login_success", 94),
        ("Hike photos", "token", "token_auth_success", 40),
        ("admin", "master", "token_updated", 12),
    ] {
        sqlx::query(
            "INSERT INTO viewer_audit_log(username, role, action, ip_address, created_at)
             VALUES (?,?,?,'192.0.2.10',?)",
        )
        .bind(name)
        .bind(role)
        .bind(action)
        .bind(stamp(now - Duration::minutes(minutes)))
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

// Match compute_directory_size: sum individual file lengths, skipping
// unreadable entries and symlinks (including links to shared media).
fn disk_usage(path: &Path) -> u64 {
    let mut size = 0;
    let mut dirs = vec![path.to_owned()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if meta.is_file() {
                size += meta.len();
            }
        }
    }
    size
}

async fn statistics(db: &mut Db, backup: &Path, now: Time) -> Result<(i64, i64, i64)> {
    let mut messages = BTreeMap::new();
    let mut counts = BTreeMap::new();
    let mut bytes = BTreeMap::new();
    for (key, n) in sqlx::query_as::<_, (String, i64)>(
        "SELECT account_id||':'||chat_id,message_count FROM sync_status",
    )
    .fetch_all(&mut *db)
    .await?
    {
        messages.insert(key, n);
    }
    for (key, n, size) in sqlx::query_as::<_, (String, i64, i64)>(
        "SELECT account_id||':'||chat_id,count(*),sum(file_size)
        FROM media WHERE downloaded=1 GROUP BY account_id,chat_id",
    )
    .fetch_all(&mut *db)
    .await?
    {
        counts.insert(key.clone(), n);
        bytes.insert(key, size);
    }
    let chats = messages.len() as i64;
    let total = messages.values().sum::<i64>();
    let media = sqlx::query_scalar("SELECT count(*) FROM media")
        .fetch_one(&mut *db)
        .await?;
    let size = match disk_usage(backup) {
        size if size > 0 => size as f64,
        _ => bytes.values().sum::<i64>() as f64,
    };
    let stats = json!({"chats":chats,"messages":total,"media_files":counts.values().sum::<i64>(),
        "total_size_mb":(size*100.0/1048576.0).round_ties_even()/100.0,
        "per_account_chat_message_counts":messages,"per_account_chat_media_counts":counts,"per_account_chat_media_bytes":bytes});
    // A finished backup 25 minutes ago and no listener: nothing runs in a
    // demo, so the viewer must not show Live. 9.15.1 wrote a listener
    // heartbeat a year ahead for each account (scripts/generate_dummy_db.py
    // :1983-1994) and the demo read Live for a year (#1009).
    let backup = format!("{:?}Z", now - Duration::minutes(25));
    for (key, value) in [
        ("last_backup_time", backup),
        ("cached_stats", stats.to_string()),
        (
            "stats_calculated_at",
            format!("{:?}", chrono::Utc::now().naive_utc()),
        ),
    ] {
        sqlx::query(
            "INSERT INTO metadata(key, value)
             VALUES (?,?)",
        )
        .bind(key)
        .bind(value)
        .execute(&mut *db)
        .await?;
    }
    Ok((chats, total, media))
}
