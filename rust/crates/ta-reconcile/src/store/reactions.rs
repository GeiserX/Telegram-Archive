// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

type StoredReaction = (String, i32, i32, Time, Option<Time>, Option<i64>);
type Prior = (i32, i32, Time, Option<Time>, Option<i64>);

// A receipt stamp in microseconds, with three more digits when needed, as
// the listener writes it. 9.x ignores a stamp of any other shape.
fn newer(stamp: &str, micros: i64) -> bool {
    let (whole, fraction) = stamp.split_once('.').unwrap_or((stamp, "000"));
    if fraction.len() != 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let (Ok(whole), Ok(fraction)) = (whole.parse::<i64>(), fraction.parse::<i128>()) else {
        return false;
    };
    let sign = if stamp.starts_with('-') { -1 } else { 1 };
    i128::from(whole) * 1000 + sign * fraction > i128::from(micros) * 1000
}

/// The highest count a column holds stands for any higher one.
fn total(counts: impl Iterator<Item = i32>) -> i32 {
    counts.fold(0, i32::saturating_add)
}

impl Tx {
    pub(super) async fn reactions(
        &mut self,
        key: Key,
        counts: wire::Counts,
        include_deleted: bool,
        observed: Time,
        emoji: &mut BTreeSet<i64>,
    ) -> Result<()> {
        let Key {
            account: a,
            chat: c,
            id: i,
        } = key;
        let prior: Vec<StoredReaction> = rows!(
            self,
            fetch_all,
            "SELECT emoji,id,count,created_at,removed_at,user_id FROM reactions
             WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 ORDER BY created_at,id",
            a,
            c,
            i
        );
        if counts.is_empty() && prior.is_empty() {
            return Ok(());
        }
        let parent: Option<(i64,)> = rows!(
            self,
            fetch_optional,
            "SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND (is_deleted=0 OR $4=1)",
            a,
            c,
            i,
            i32::from(include_deleted)
        );
        if parent.is_none() {
            return Ok(());
        }
        // The account lock orders this write after any live one, but not the
        // observations. Keep a newer committed receipt, as 9.x does.
        let stamp = format!("{}{i}", ta_backup::reaction_prefix(a, c));
        let micros = observed.and_utc().timestamp_micros();
        let receipt: Option<(Option<String>,)> = rows!(
            self,
            fetch_optional,
            "SELECT value FROM metadata WHERE key=$1",
            &stamp
        );
        let later: Option<(i32,)> = rows!(
            self,
            fetch_optional,
            "SELECT 1 FROM reaction_history WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
             AND observed_at>$4 LIMIT 1",
            a,
            c,
            i,
            Stamp(observed)
        );
        if later.is_some()
            || receipt
                .as_ref()
                .and_then(|r| r.0.as_deref())
                .is_some_and(|v| newer(v, micros))
        {
            return Ok(());
        }
        let mut groups = BTreeMap::<String, (Vec<Prior>, i32)>::new();
        for (name, row, n, created, removed, user) in prior {
            groups
                .entry(name)
                .or_default()
                .0
                .push((row, n, created, removed, user));
        }
        for (name, n) in clean::reactions(self.pg(), &counts) {
            if let Some(id) = ta_messages::custom_emoji_reaction_id(&name) {
                emoji.insert(id);
            }
            let count = &mut groups.entry(name).or_default().1;
            *count = count.saturating_add(n);
        }
        let time = observed;
        let mut history = false;
        for (name, (rows, n)) in groups {
            let last: Option<(i32,)> = rows!(self,fetch_optional,
                "SELECT count FROM reaction_history WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND emoji=$4
                 ORDER BY observed_at DESC,id DESC LIMIT 1",a,c,i,&name);
            let mut previous = last.map(|r| r.0);
            if let Some(&(row, old, created, removed, user)) = rows.first() {
                if previous.is_none() {
                    let live = rows.iter().any(|r| r.3.is_none());
                    let baseline = if live {
                        total(rows.iter().filter(|r| r.3.is_none()).map(|r| r.1)).max(1)
                    } else {
                        total(rows.iter().map(|r| r.1.max(1)))
                    };
                    self.history(key, &name, baseline, None, created, "baseline")
                        .await?;
                    history = true;
                    previous = Some(baseline);
                    if !live && let Some(at) = rows.iter().filter_map(|r| r.3).max() {
                        self.history(key, &name, 0, previous, at, "baseline")
                            .await?;
                        previous = Some(0);
                    }
                }
                let retained = if n == 0 {
                    total(rows.iter().map(|r| r.1))
                } else {
                    n
                };
                let tombstone = (n == 0).then(|| removed.unwrap_or(time));
                if old != retained || user.is_some() || removed != tombstone {
                    run!(
                        self,
                        "UPDATE reactions SET user_id=NULL,count=$5,removed_at=$6
                        WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",
                        a,
                        c,
                        i,
                        row,
                        retained,
                        tombstone.map(Stamp)
                    );
                }
                for duplicate in rows.iter().skip(1) {
                    run!(
                        self,
                        "DELETE FROM reactions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",
                        a,
                        c,
                        i,
                        duplicate.0
                    );
                }
            } else {
                let added: sqlx::Result<u64> = async {
                    Ok(run!(
                        self,
                        "INSERT INTO reactions(account_id,chat_id,message_id,emoji,count,created_at)
                        VALUES($1,$2,$3,$4,$5,$6)",
                        a,
                        c,
                        i,
                        &name,
                        n,
                        Stamp(time)
                    ))
                }
                .await;
                if let Err(e) = &added
                    && let Some(e) = e.as_database_error()
                    && e.is_unique_violation()
                {
                    if e.constraint() == Some("reactions_pkey") {
                        ta_say::say!(
                            Warn,
                            "db.adapter",
                            "Reactions sequence out of sync during reconcile; this batch is not stored. Run archive-tg migrate to check the id counters"
                        );
                    } else {
                        ta_say::say!(
                            Warn,
                            "db.adapter",
                            "A reaction is already stored with the same key; this batch is not stored"
                        );
                    }
                }
                added?;
            }
            if previous != Some(n) {
                self.history(key, &name, n, previous, time, "backup")
                    .await?;
                history = true;
            }
        }
        // History carries the observation time. Without a row, the stamp does.
        if history {
            run!(self, "DELETE FROM metadata WHERE key=$1", &stamp);
        } else {
            run!(
                self,
                "INSERT INTO metadata(key,value) VALUES($1,$2)
                ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                &stamp,
                micros.to_string()
            );
        }
        Ok(())
    }

    async fn history(
        &mut self,
        key: Key,
        emoji: &str,
        count: i32,
        previous: Option<i32>,
        time: Time,
        source: &str,
    ) -> Result<()> {
        run!(self,"INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8)",key.account,key.chat,key.id,emoji,count,previous,Stamp(time),source);
        Ok(())
    }
}
