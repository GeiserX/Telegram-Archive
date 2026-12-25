// SPDX-License-Identifier: GPL-3.0-or-later
//! Best-effort forum metadata when direct listing fails.
use crate::{Store, TelegramClient, mapping, transport::Source};
use chrono::{NaiveDateTime, Utc};
use ta_backup::Result;
use ta_db::Database;
use ta_db::{Stamp, begin_write};
use ta_telegram::{PeerRef, tl::enums as e};

impl Store {
    async fn topic_ids(&self, chat: i64) -> Result<Vec<i64>> {
        Ok(with_pool!(
            self.db,
            pool,
            sqlx::query_scalar(
                "SELECT DISTINCT reply_to_top_id FROM messages
                 WHERE account_id=$1 AND chat_id=$2 AND reply_to_top_id IS NOT NULL
                 ORDER BY reply_to_top_id"
            )
            .bind(self.account)
            .bind(chat)
            .fetch_all(pool)
            .await?
        ))
    }

    // The normal ForumTopic writer requires a color and commits a whole listing.
    // Inference has no color and each root must survive errors on other rows.
    async fn inferred_topic(
        &self,
        chat: i64,
        id: i64,
        title: &str,
        date: NaiveDateTime,
    ) -> Result<()> {
        const SQL: &str =
            "INSERT INTO forum_topics(account_id,chat_id,id,title,date,created_at,updated_at)
            VALUES($1,$2,$3,$4,$5,$6,$6)
            ON CONFLICT(account_id,chat_id,id) DO UPDATE SET title=excluded.title,
            date=excluded.date,icon_color=NULL,icon_emoji_id=NULL,icon_emoji=NULL,
            is_closed=0,is_pinned=0,is_hidden=0,updated_at=excluded.updated_at";
        let now = Utc::now().naive_utc();
        with_pool!(self.db, pool, {
            let mut tx = begin_write(pool).await?;
            sqlx::query(SQL)
                .bind(self.account)
                .bind(chat)
                .bind(id)
                .bind(ta_db::clean::text(self.db.is_postgres(), title, 500))
                .bind(Stamp(date))
                .bind(Stamp(now))
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        });
        Ok(())
    }
}

impl<S: Source> TelegramClient<'_, S> {
    pub(super) fn count_topic(&mut self, chat: i64, id: i64) {
        // The early listing and the post-history pass can observe the same root.
        if self.seen_topics.insert((chat, id)) {
            self.report.topics += 1;
        }
    }

    /// The number of topics stored.
    pub(super) async fn infer_topics(&mut self, chat: i64, peer: PeerRef) -> Result<usize> {
        if peer.id.bot_api_dialog_id() != Some(chat) {
            return Ok(0);
        }
        // Release the database connection before asking for any root messages.
        let Ok(ids) = self.store.topic_ids(chat).await else {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not read forum topic IDs for inference."
            );
            return Ok(0);
        };
        let mut found = 0;
        for id in ids {
            if id <= 0 || self.config.base.should_skip_topic(chat, Some(id)) {
                continue;
            }
            let Ok(root) = i32::try_from(id) else {
                continue;
            };
            let message = match self.source.lookup_message(peer, root).await {
                Ok(Some(message)) => message,
                Ok(None) => continue,
                Err(err) => {
                    crate::ends(&err)?;
                    continue;
                }
            };
            if message.id() != root {
                continue;
            }
            let (origin, text, date) = match message {
                e::Message::Message(m) => (m.peer_id, m.message, m.date),
                e::Message::Service(m) => (m.peer_id, String::new(), m.date),
                e::Message::Empty(_) => continue,
            };
            if mapping::marked(&origin).ok() != Some(chat) {
                continue;
            }
            let Ok(date) = mapping::time(date) else {
                continue;
            };
            let title = if text.is_empty() {
                format!("Topic {id}")
            } else {
                text.chars().take(100).collect()
            };
            if self
                .store
                .inferred_topic(chat, id, &title, date)
                .await
                .is_ok()
            {
                self.count_topic(chat, id);
                found += 1;
            }
        }
        Ok(found)
    }
}

/// The listing of a forum's topics failed: say what the archive has instead.
pub(super) fn failed(reason: &str, kept: usize, inferred: usize) {
    if kept > 0 {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "GetForumTopicsRequest failed mid-pagination ({reason}); keeping {kept} topics fetched so far"
        );
        return;
    }
    ta_say::say!(
        Warn,
        "telegram_backup",
        "GetForumTopicsRequest failed ({reason}), falling back to message inference"
    );
    if inferred > 0 {
        ta_say::say!(
            Info,
            "telegram_backup",
            "  \u{2192} Inferred {inferred} forum topics from messages"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Archive, Catalog, Client, Dialog, Names,
        transport::{HistoryPage, Topics},
    };
    use std::{collections::VecDeque, num::NonZeroUsize, path::Path, sync::Mutex};
    use ta_config::{ChatKind, Config};
    use ta_telegram::{
        Download, DownloadOptions, Error, FileOutcome, Page, PeerId, Result as Rpc, TopicCursor,
        tl::{Deserializable, Serializable, types as t},
    };

    const CHAT: i64 = -1_000_000_000_007;

    fn peer() -> PeerRef {
        PeerId::channel(7).unwrap().to_ambient_ref()
    }

    fn creation() -> e::Message {
        let action: e::MessageAction = t::MessageActionTopicCreate {
            title_missing: false,
            title: "Created".into(),
            icon_color: 3,
            icon_emoji_id: None,
        }
        .into();
        let mut bytes = 0_i32.to_bytes();
        bytes.extend(20_i32.to_bytes());
        bytes.extend(e::Peer::from(peer().id).to_bytes());
        bytes.extend(42_i32.to_bytes());
        bytes.extend(action.to_bytes());
        t::MessageService::from_bytes(&bytes).unwrap().into()
    }

    #[derive(Default)]
    struct Script {
        pages: Mutex<VecDeque<Rpc<Topics>>>,
        roots: Mutex<Vec<i32>>,
    }

    impl Source for Script {
        async fn topics(&self, _: TopicCursor) -> Rpc<Topics> {
            self.pages.lock().unwrap().pop_front().unwrap_or_else(|| {
                Err(Error::Rpc {
                    code: 403,
                    name: "CHAT_ADMIN_REQUIRED".into(),
                    value: None,
                })
            })
        }

        async fn lookup_message(&self, p: PeerRef, id: i32) -> Rpc<Option<e::Message>> {
            assert_eq!(p, peer());
            self.roots.lock().unwrap().push(id);
            match id {
                4 => return Err(Error::Disconnected),
                5 => return Ok(None),
                20 => return Ok(Some(creation())),
                _ => {}
            }
            let mut bytes = vec![0; 8];
            bytes.extend(id.to_bytes());
            bytes.extend(e::Peer::from(p.id).to_bytes());
            bytes.extend(33_i32.to_bytes());
            bytes.extend("🌱".repeat(101).to_bytes());
            let mut message = t::Message::from_bytes(&bytes).unwrap();
            match id {
                6 => message.peer_id = PeerId::channel(8).unwrap().into(),
                7 => message.id += 1,
                9 => message.message.clear(),
                _ => {}
            }
            Ok(Some(message.into()))
        }

        async fn page(&self, p: PeerRef, after: i32) -> Rpc<HistoryPage> {
            assert_eq!((p, after), (peer(), 0));
            Ok(HistoryPage {
                received: chrono::DateTime::from_timestamp(1735689600, 0)
                    .unwrap()
                    .naive_utc(),
                messages: vec![creation()],
                names: Names::new(),
                profiles: Default::default(),
                next: None,
            })
        }

        async fn pins(&self, _: PeerRef) -> Rpc<Vec<i64>> {
            Ok(vec![])
        }
        async fn description(&self, _: PeerRef) -> Rpc<(Option<String>, Option<i32>)> {
            Ok((None, None))
        }
        async fn icons(&self, _: &[i64]) -> Rpc<Vec<e::Document>> {
            unreachable!()
        }
        async fn rich(&self, _: PeerRef, _: i32) -> Rpc<Vec<e::Message>> {
            unreachable!()
        }
        async fn followed_dialog(&self, _: PeerId, _: Option<PeerRef>) -> Rpc<Option<Dialog>> {
            unreachable!()
        }
        async fn refresh(&self, _: PeerRef, _: i32) -> Rpc<e::Message> {
            unreachable!()
        }
        async fn save(
            &self,
            _: &Download,
            _: &Path,
            _: &DownloadOptions<'_>,
            _: i64,
        ) -> Rpc<FileOutcome> {
            unreachable!()
        }
    }

    impl ta_assets::map::Source for Script {
        async fn dc(&self) -> Rpc<i32> {
            unreachable!()
        }
        async fn chunk(
            &self,
            _: i32,
            _: &t::InputWebFileGeoPointLocation,
            _: i32,
        ) -> Rpc<(i32, Vec<u8>)> {
            unreachable!()
        }
    }

    fn client<'a>(db: &Database, config: &'a Config) -> TelegramClient<'a, Script> {
        let mut catalog = Catalog::default();
        catalog.insert(
            CHAT,
            Dialog {
                peer: peer(),
                migrated_to: None,
                kind: ChatKind {
                    is_group: true,
                    ..Default::default()
                },
                name: "Forum".into(),
                last: None,
                phone: None,
                deleted: false,
                partial: false,
                username: None,
                participants: None,
                avatar: None,
                forum: true,
                archived: false,
                date: 1,
            },
        );
        catalog.followed.insert(CHAT);
        TelegramClient::new(
            Script::default(),
            Store {
                db: db.clone(),
                account: 2,
            },
            config.for_account(1).unwrap(),
            72,
            catalog,
            NonZeroUsize::new(2).unwrap(),
        )
    }

    #[tokio::test]
    async fn inference_scopes_roots_and_retries_after_history_for_a_followed_forum() {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let archive = Archive::open(db.clone(), temp.path().join("media"), 72, 2, "B")
            .await
            .unwrap();
        assert_eq!(archive.account_id(), 2);
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
                (1,-1000000000007,'other','group',0),
                (2,-3,'previous','group',0),
                (2,-1000000000007,'current','group',0);
             INSERT INTO messages(account_id,chat_id,id,reply_to_top_id,date,is_outgoing,is_pinned) VALUES
                (1,-1000000000007,10,10,CURRENT_TIMESTAMP,0,0),
                (2,-3,11,11,CURRENT_TIMESTAMP,0,0);
             INSERT INTO forum_topics(account_id,chat_id,id,title) VALUES
                (1,-1000000000007,2,'Other account'),
                (2,-1000000000007,3,'Excluded');
             INSERT INTO forum_topics(account_id,chat_id,id,title,icon_color)
                VALUES(2,-1000000000007,2,'Old title',5);
             CREATE TRIGGER reject_one BEFORE INSERT ON forum_topics WHEN NEW.id=8
             BEGIN SELECT RAISE(ABORT, 'synthetic write failure'); END;"
        ).execute(pool).await.unwrap();
        for (n, id) in [
            None,
            Some(2_i64),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            Some(7),
            Some(8),
            Some(9),
            Some(0),
            Some(i64::MAX),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query("INSERT INTO messages(account_id,chat_id,id,reply_to_top_id,date,is_outgoing,is_pinned)
                VALUES(2,$1,$2,$3,CURRENT_TIMESTAMP,0,0)")
                .bind(CHAT).bind(n as i64 + 1).bind(id).execute(pool).await.unwrap();
        }
        let config = Config::from_map([
            ("CHAT_IDS", "-3"),
            ("FOLLOW_CHAT_MIGRATIONS", "true"),
            ("SKIP_TOPIC_IDS", "-1000000000007:3"),
        ])
        .unwrap();
        let mut sweep = client(&db, &config);
        let log = ta_say::capture();
        let report = sweep.run(&archive).await.unwrap();
        // The read before the history and the one after it both fail, and each
        // says so, as in 9.16.0. The history brings the root of topic 20.
        let said = log.take();
        let said: Vec<_> = said
            .iter()
            .filter(|l| l.contains("orum topics") || l.contains("ForumTopics"))
            .collect();
        assert_eq!(
            said,
            [
                "WARNING - telegram_archive.telegram_backup - GetForumTopicsRequest failed (Telegram RPC 403: CHAT_ADMIN_REQUIRED), falling back to message inference",
                "INFO - telegram_archive.telegram_backup -   \u{2192} Inferred 2 forum topics from messages",
                "INFO - telegram_archive.telegram_backup - Checking for forum topics...",
                "WARNING - telegram_archive.telegram_backup - GetForumTopicsRequest failed (Telegram RPC 403: CHAT_ADMIN_REQUIRED), falling back to message inference",
                "INFO - telegram_archive.telegram_backup -   \u{2192} Inferred 3 forum topics from messages",
            ]
        );
        assert_eq!(report.completed, [CHAT]);
        assert_eq!((report.topics, report.messages), (3, 1));
        assert_eq!(
            *sweep.source.roots.lock().unwrap(),
            [2, 4, 5, 6, 7, 8, 9, 2, 4, 5, 6, 7, 8, 9, 20]
        );
        type TopicRow = (i32, i64, String, Option<i32>, Option<NaiveDateTime>);
        let rows: Vec<TopicRow> = sqlx::query_as(
            "SELECT account_id,id,title,icon_color,date FROM forum_topics ORDER BY account_id,id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (1, 2, "Other account".into(), None, None),
                (
                    2,
                    2,
                    "🌱".repeat(100),
                    None,
                    Some(mapping::time(33).unwrap())
                ),
                (2, 3, "Excluded".into(), None, None),
                (
                    2,
                    9,
                    "Topic 9".into(),
                    None,
                    Some(mapping::time(33).unwrap())
                ),
                (
                    2,
                    20,
                    "Topic 20".into(),
                    None,
                    Some(mapping::time(42).unwrap())
                ),
            ]
        );
    }

    #[tokio::test]
    async fn successful_empty_listing_and_partial_failure_do_not_fetch_roots() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "INSERT INTO accounts(id,label) VALUES(2,'B');
             INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                VALUES(2,-1000000000007,'forum','group',0);
             INSERT INTO messages(account_id,chat_id,id,reply_to_top_id,date,is_outgoing,is_pinned)
                VALUES(2,-1000000000007,4,2,CURRENT_TIMESTAMP,0,0);",
        )
        .execute(pool)
        .await
        .unwrap();
        let config = Config::from_map([("SKIP_TOPIC_IDS", "-1000000000007:3")]).unwrap();
        let mut sweep = client(&db, &config);
        let topic = t::ForumTopic {
            my: false,
            closed: false,
            pinned: true,
            short: false,
            hidden: false,
            title_missing: false,
            id: 12,
            date: 33,
            peer: peer().id.into(),
            title: "Listed".into(),
            icon_color: 1,
            icon_emoji_id: None,
            top_message: 12,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_count: 0,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            from_id: PeerId::user(8).unwrap().into(),
            notify_settings: t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap().into(),
            draft: None,
        };
        let next = Some(TopicCursor::first(peer()));
        sweep.source.pages.lock().unwrap().extend([
            Ok(Page {
                raw: vec![],
                next: None,
            }),
            Ok(Page {
                raw: vec![topic.clone().into()],
                next,
            }),
            Err(Error::Flood {
                seconds: 1,
                premium: false,
            }),
            Ok(Page {
                raw: vec![t::ForumTopic { id: 3, ..topic }.into()],
                next,
            }),
            Err(Error::Disconnected),
        ]);
        assert!(sweep.topics(CHAT).await.unwrap().is_empty());
        let log = ta_say::capture();
        let partial = sweep.topics(CHAT).await.unwrap();
        assert_eq!(
            log.take(),
            [
                "INFO - telegram_archive.telegram_backup - Checking for forum topics...",
                "WARNING - telegram_archive.telegram_backup - GetForumTopicsRequest failed mid-pagination (FloodWait of 1s); keeping 1 topics fetched so far",
            ]
        );
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].title, "Listed");
        assert!(sweep.source.roots.lock().unwrap().is_empty());
        // A page with only excluded topics has no usable metadata.
        sweep.topics(CHAT).await.unwrap();
        assert_eq!(*sweep.source.roots.lock().unwrap(), [2]);
        assert_eq!(sweep.report.topics, 2);
    }
}
