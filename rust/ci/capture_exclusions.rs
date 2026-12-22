// SPDX-License-Identifier: GPL-3.0-or-later
//! The same stored peers and settings run through the listener and gap-fill.
//! Each expected result also goes through the backup's corrected filter.
use ta_config::{ChatKind, Config};
use ta_db::Database;

const PEERS: [(i64, &str, &str); 4] = [
    (7, "private", "PRIVATE_EXCLUDE_CHAT_IDS"),
    (-8, "group", "GROUPS_EXCLUDE_CHAT_IDS"),
    (-1_000_000_000_009, "channel", "CHANNELS_EXCLUDE_CHAT_IDS"),
    (-1_000_000_000_010, "supergroup", "GROUPS_EXCLUDE_CHAT_IDS"),
];

pub async fn seed(db: &Database) {
    let sql =
        "INSERT INTO chats(account_id,id,type,ref,last_synced_message_id) VALUES(1,$1,$2,$3,0)";
    for (chat, kind, _) in PEERS {
        macro_rules! insert {
            ($pool:expr) => {
                sqlx::query(sql)
                    .bind(chat)
                    .bind(kind)
                    .bind(format!("fixture-{chat}"))
                    .execute($pool)
                    .await
                    .unwrap()
            };
        }
        match db {
            Database::Sqlite(p) => {
                insert!(p);
            }
            Database::Postgres(p) => {
                insert!(p);
            }
        }
    }
    let rows = "INSERT INTO messages(account_id,chat_id,id,text,date,is_outgoing,is_pinned)
                SELECT account_id,id,n,'original',CURRENT_TIMESTAMP,0,0 FROM chats
                CROSS JOIN (SELECT 1 AS n UNION ALL SELECT 5) AS bounds";
    match db {
        Database::Sqlite(p) => {
            sqlx::query(rows).execute(p).await.unwrap();
        }
        Database::Postgres(p) => {
            sqlx::query(rows).execute(p).await.unwrap();
        }
    }
}

pub fn cases() -> Vec<(Config, i64, bool, String)> {
    let archived = PEERS.map(|p| p.0).into_iter().collect();
    let mut cases = Vec::new();
    for (chat, kind, key) in PEERS {
        let flags = ChatKind {
            is_user: kind == "private",
            is_group: matches!(kind, "group" | "supergroup"),
            is_channel: kind == "channel",
            is_bot: false,
        };
        let bare = chat.abs() % 1_000_000_000_000;
        let forms = [bare, -bare, -1_000_000_000_000 - bare];
        let exact = chat.to_string();
        for list in ["GLOBAL_EXCLUDE_CHAT_IDS", key] {
            for entry in forms {
                let other = forms
                    .into_iter()
                    .find(|&id| id != entry && id != chat)
                    .unwrap();
                let written = entry.to_string();
                let mut case = |value: &str, extra: (&str, &str), allowed: bool| {
                    let cfg = Config::from_map([
                        (list, value),
                        extra,
                        ("EXCLUDE_DELETE_EXISTING", "true"),
                    ])
                    .unwrap();
                    let label = format!("{kind} {list}={value} {extra:?}");
                    let mut backup = cfg.for_account(1).unwrap();
                    backup.filters.normalize_filter_ids(&archived);
                    assert_eq!(
                        backup.should_backup_chat(chat, flags),
                        allowed,
                        "backup: {label}"
                    );
                    cases.push((cfg, chat, allowed, label));
                };
                case(&written, ("CHAT_TYPES", "private,groups,channels"), false);
                case(&written, ("PRIORITY_CHAT_IDS", &exact), false);
                case(&written, ("SKIP_MEDIA_CHAT_IDS", &exact), false);
                case(&written, ("GLOBAL_INCLUDE_CHAT_IDS", &exact), entry != chat);
                case(&written, ("CHAT_IDS", &exact), true);
                case(&written, ("GLOBAL_INCLUDE_CHAT_IDS", &written), false);
                case(
                    &format!("{entry},{other}"),
                    ("CHAT_TYPES", "private,groups,channels"),
                    entry != chat,
                );
                let different = if key == "PRIVATE_EXCLUDE_CHAT_IDS" {
                    "GROUPS_EXCLUDE_CHAT_IDS"
                } else {
                    "PRIVATE_EXCLUDE_CHAT_IDS"
                };
                case(&written, (different, &other.to_string()), false);
            }
        }
    }
    cases
}
