//! Durable Telegram Desktop import for a migrated archive.
//!
//! Call [import] from the CLI. The caller selects and closes the database and
//! owns the media root. Run only one importing process per archive. A Desktop
//! owner determines message direction and never claims an archive account.
mod db;
mod media;
mod messages;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use db::{Sql, Tx, checked, execute, now, rows, storage_error, transaction, unless_refused};
use std::{borrow::Cow, path::Path};
use ta_db::{Database, SenderProfile, clean};
use ta_import::{Accounts, ChatKey, ChatPatch, Message, Names, Result, Storage, media::Media};
pub use ta_import::{Options, Summary};
use tokio::runtime::Handle;

/// Run JSON or HTML conversion and file I/O off the async executor. Individual
/// checkpoints, batches, media rows and cursor advances commit independently.
pub async fn import(
    db: &Database,
    export: &Path,
    media_root: &Path,
    options: &Options,
) -> Result<Summary> {
    // Keep the guard in the worker even if the caller drops its future.
    static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let guard = if options.dry_run {
        None
    } else {
        Some(WRITER.lock().await)
    };
    let mut store = ImportStore::new(db.clone(), Handle::current());
    let export = export.to_owned();
    let media_root = media_root.to_owned();
    let options = options.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        ta_import::import(&mut store, &export, &media_root, &options)
    })
    .await
    .map_err(|_| storage_error())?
}

/// Synchronous adapter for `ta_import`. Invoke its trait methods only from
/// a blocking worker while the supplied Tokio runtime is running.
pub struct ImportStore {
    db: Database,
    runtime: Handle,
}

impl ImportStore {
    pub fn new(db: Database, runtime: Handle) -> Self {
        Self { db, runtime }
    }

    /// A name or a title, as its column holds it.
    fn text<'t>(&self, value: &'t str) -> Cow<'t, str> {
        clean::text(self.db.is_postgres(), value, 255)
    }

    fn read<T>(&self, op: impl AsyncFn(&mut Tx) -> Sql<T>) -> Result<T> {
        self.runtime.block_on(transaction(&self.db, false, op))
    }

    fn write<T>(&self, op: impl AsyncFn(&mut Tx) -> Sql<T>) -> Result<T> {
        self.runtime.block_on(transaction(&self.db, true, op))
    }
}

impl Accounts for ImportStore {
    fn find_owner(&mut self, owner: i64) -> Result<Option<i64>> {
        self.read(async |tx| {
            let row: Option<(i32,)> = rows!(
                tx,
                fetch_optional,
                "SELECT id FROM accounts WHERE telegram_user_id=$1 ORDER BY id LIMIT 1",
                owner
            );
            Ok(row.map(|(id,)| i64::from(id)))
        })
    }

    fn set_label(&mut self, id: i64, label: &str) -> Result<()> {
        self.write(async |tx| {
            execute!(
                tx,
                "UPDATE accounts SET label=$1 WHERE id=$2 AND (label IS NULL OR label<>$1)",
                label,
                checked::<_, i32>(id)?
            );
            Ok(())
        })
    }

    fn claim_default(&mut self, owner: i64, label: &str) -> Result<bool> {
        self.write(async |tx| {
            lock_accounts(tx).await?;
            Ok(execute!(
                tx,
                "UPDATE accounts SET telegram_user_id=$1,label=$2
                WHERE id=1 AND telegram_user_id IS NULL
                AND NOT EXISTS (SELECT 1 FROM accounts WHERE telegram_user_id=$1)",
                owner,
                label
            ) == 1)
        })
    }

    fn create_account(&mut self, owner: i64, label: &str) -> Result<i64> {
        self.write(async |tx| {
            // Recheck after serialization. There is no UNIQUE(owner) constraint.
            lock_accounts(tx).await?;
            let found: Option<(i32,)> = rows!(
                tx,
                fetch_optional,
                "SELECT id FROM accounts WHERE telegram_user_id=$1 ORDER BY id LIMIT 1",
                owner
            );
            if let Some((id,)) = found {
                execute!(tx, "UPDATE accounts SET label=$1 WHERE id=$2", label, id);
                return Ok(id.into());
            }
            let (id,): (i32,) = rows!(
                tx,
                fetch_one,
                "INSERT INTO accounts(telegram_user_id,label) VALUES ($1,$2) RETURNING id",
                owner,
                label
            );
            Ok(id.into())
        })
    }
}

async fn lock_accounts(tx: &mut Tx) -> Sql<()> {
    if let Tx::Pg(t) = tx {
        sqlx::query("LOCK TABLE accounts IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut **t)
            .await?;
    }
    Ok(())
}

/// For a trusted login only. Import never calls this with an export's owner.
pub async fn ensure_account(
    db: &Database,
    owner: i64,
    env_index: usize,
    label: &str,
) -> Result<i64> {
    let mut store = ImportStore::new(db.clone(), Handle::current());
    let label = label.to_owned();
    tokio::task::spawn_blocking(move || {
        ta_import::ensure_account(&mut store, owner, env_index, &label)
    })
    .await
    .map_err(|_| storage_error())?
}

/// Hydrate directions for just the authenticated account's own messages.
pub async fn backfill_is_outgoing(db: &Database, account_id: i64, owner: i64) -> Result<u64> {
    transaction(db, true, async |tx| {
        Ok(execute!(
            tx,
            "UPDATE messages SET is_outgoing=1 WHERE account_id=$1 AND sender_id=$2
            AND (is_outgoing=0 OR is_outgoing IS NULL)",
            checked::<_, i32>(account_id)?,
            owner
        ))
    })
    .await
}

/// Reset both topic backfill cursors across all copies of one chat. Returns the
/// number of chat rows, including those with no sync record. The caller should
/// start the text-only sweep only for a positive result.
pub async fn reset_chat_sync_cursor(db: &Database, chat_id: i64) -> Result<u64> {
    transaction(db, true, async |tx| {
        execute!(
            tx,
            "UPDATE sync_status SET last_message_id=0 WHERE chat_id=$1",
            chat_id
        );
        Ok(execute!(
            tx,
            "UPDATE chats SET last_synced_message_id=0 WHERE id=$1",
            chat_id
        ))
    })
    .await
}

impl Storage for ImportStore {
    fn metadata(&mut self, key: &str) -> Result<Option<String>> {
        self.read(async |tx| {
            let row: Option<(Option<String>,)> = rows!(
                tx,
                fetch_optional,
                "SELECT value FROM metadata WHERE key=$1",
                key
            );
            Ok(row.and_then(|(value,)| value))
        })
    }

    fn set_metadata(&mut self, key: &str, value: &str) -> Result<()> {
        self.write(async |tx| {
            execute!(
                tx,
                "INSERT INTO metadata(key,value) VALUES ($1,$2)
               ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                key,
                value
            );
            Ok(())
        })
    }

    fn message_count(&mut self, key: ChatKey) -> Result<i64> {
        self.read(async |tx| {
            let (count,) = rows!(
                tx,
                fetch_one,
                "SELECT COUNT(*) FROM messages WHERE account_id=$1 AND chat_id=$2",
                checked::<_, i32>(key.account_id)?,
                key.chat_id
            );
            Ok(count)
        })
    }

    fn has_messages(&mut self, key: ChatKey) -> Result<bool> {
        self.read(async |tx| {
            let (found,): (bool,) = rows!(
                tx,
                fetch_one,
                "SELECT EXISTS (SELECT 1 FROM messages WHERE account_id=$1 AND chat_id=$2)",
                checked::<_, i32>(key.account_id)?,
                key.chat_id
            );
            Ok(found)
        })
    }

    fn chat_names(&mut self, key: ChatKey) -> Result<Option<Names>> {
        self.read(async |tx| {
            let row: Option<Columns> = rows!(
                tx,
                fetch_optional,
                "SELECT first_name,last_name,title FROM chats WHERE account_id=$1 AND id=$2",
                checked::<_, i32>(key.account_id)?,
                key.chat_id
            );
            Ok(row.map(names))
        })
    }

    fn upsert_chat(&mut self, key: ChatKey, patch: ChatPatch) -> Result<()> {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
        let first_name = patch.first_name.as_deref().map(|s| self.text(s));
        let title = patch.title.as_deref().map(|s| self.text(s));
        self.write(async |tx| {
            execute!(tx, "INSERT INTO chats(account_id,id,ref,type,first_name,title,last_synced_message_id,created_at,updated_at)
                VALUES($1,$2,$3,COALESCE($4,'unknown'),$5,$6,0,$7,$7)
                ON CONFLICT(account_id,id) DO UPDATE SET type=COALESCE($4,chats.type),
                first_name=COALESCE(excluded.first_name,chats.first_name),
                title=COALESCE(excluded.title,chats.title),updated_at=excluded.updated_at",
                checked::<_, i32>(key.account_id)?, key.chat_id, &token, patch.kind,
                first_name.as_deref(), title.as_deref(), now());
            Ok(())
        })
    }

    fn replace_placeholder_title(
        &mut self,
        key: ChatKey,
        placeholder: &str,
        title: &str,
    ) -> Result<()> {
        let (placeholder, title) = (&*self.text(placeholder), &*self.text(title));
        self.write(async |tx| {
            execute!(
                tx,
                "UPDATE chats SET title=$3,updated_at=$5
                WHERE account_id=$1 AND id=$2 AND title=$4",
                checked::<_, i32>(key.account_id)?,
                key.chat_id,
                title,
                placeholder,
                now()
            );
            Ok(())
        })
    }

    fn user_names(&mut self, id: i64) -> Result<Option<Names>> {
        self.read(async |tx| {
            let row: Option<Columns> = rows!(
                tx,
                fetch_optional,
                "SELECT first_name,last_name,CAST(NULL AS TEXT) FROM users WHERE id=$1",
                id
            );
            Ok(row.map(names))
        })
    }

    fn set_first_name(&mut self, id: i64, name: &str) -> Result<()> {
        self.write(async |tx| {
            // An export knows no more than one display name.
            let profile = SenderProfile {
                first: Some(name.into()),
                partial: true,
                ..Default::default()
            };
            match tx {
                Tx::Lite(t) => profile.save(&mut **t, id, now()).await?,
                Tx::Pg(t) => profile.save(&mut **t, id, now()).await?,
            }
            Ok(())
        })
    }

    fn upsert_messages(&mut self, key: ChatKey, messages: Vec<Message>) -> Result<Vec<i64>> {
        let save = |messages: &[Message], what: &str| {
            self.write(async |tx| {
                let saved = async {
                    let account = checked(key.account_id)?;
                    for message in messages {
                        messages::upsert(tx, account, key.chat_id, message.clone()).await?;
                    }
                    Ok(true)
                };
                unless_refused(saved.await, false, what)
            })
        };
        let mut refused = vec![];
        if !save(&messages, "a message, trying each of its batch alone")? {
            for message in &messages {
                let what = format!("a message, set aside: message {}", message.id);
                if !save(std::slice::from_ref(message), &what)? {
                    refused.push(message.id);
                }
            }
        }
        Ok(refused)
    }

    fn media_rows(&mut self, key: ChatKey, message_id: i64) -> Result<Vec<Media>> {
        self.read(async |tx| media::load(tx, key, message_id).await)
    }

    fn upsert_media(&mut self, key: ChatKey, row: Media) -> Result<()> {
        self.write(async |tx| media::save(tx, key, &row, media::Write::Metadata).await)
    }

    fn publish_media(&mut self, key: ChatKey, row: Media) -> Result<bool> {
        self.write(async |tx| media::publish(tx, key, &row, media::Write::Replacement, None).await)
    }

    fn refresh_media(&mut self, key: ChatKey, row: Media) -> Result<bool> {
        self.write(async |tx| {
            media::publish(tx, key, &row, media::Write::Metadata, Some(&row)).await
        })
    }

    fn replace_media(&mut self, key: ChatKey, seen: &Media, row: Media) -> Result<bool> {
        self.write(async |tx| {
            media::publish(tx, key, &row, media::Write::Replacement, Some(seen)).await
        })
    }

    fn advance_sync(&mut self, key: ChatKey, last_message_id: i64) -> Result<()> {
        if last_message_id <= 0 {
            return Ok(());
        }
        self.write(async |tx| {
            let account = checked::<_, i32>(key.account_id)?;
            // Match the backup writer. In READ COMMITTED the count needs a
            // fresh statement snapshot *after* any earlier writer commits.
            // SQLite already holds the write lock from BEGIN IMMEDIATE.
            if let Tx::Pg(conn) = tx {
                sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                    .bind(account)
                    .fetch_one(&mut **conn)
                    .await?;
            }
            execute!(tx, "INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count,last_sync_date)
                VALUES($1,$2,$3,CAST((SELECT COUNT(*) FROM messages
                    WHERE account_id=$1 AND chat_id=$2) AS INTEGER),$4)
                ON CONFLICT(account_id,chat_id) DO UPDATE SET
                last_message_id=CASE WHEN excluded.last_message_id>sync_status.last_message_id
                    THEN excluded.last_message_id ELSE sync_status.last_message_id END,
                last_sync_date=CASE WHEN excluded.last_message_id>sync_status.last_message_id
                    THEN excluded.last_sync_date ELSE sync_status.last_sync_date END,
                message_count=excluded.message_count",
                account, key.chat_id, last_message_id, now());
            Ok(())
        })
    }
}

type Columns = (Option<String>, Option<String>, Option<String>);
fn names((first_name, last_name, title): Columns) -> Names {
    Names {
        first_name,
        last_name,
        title,
    }
}
