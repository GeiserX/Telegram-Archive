//! Push ownership as a property: random principals and random sequences of
//! the operations that create, end or move them, with two invariants checked
//! after every step.
//!
//! (a) A channel is delivered only while push_owner names exactly the
//!     principal that registered it.
//! (b) No channel outlives its owner's revoke, rename or deletion.
//!
//! The generator is seeded, so every run checks the same sequences, and a
//! failure is shrunk by dropping steps while it still fails. Links and
//! accounts are created with SQL: creation writes no channel, and the guard
//! test in ta-db proves nothing but the owners writes one. Every change that
//! ends or moves a principal goes through the real admin, access and events
//! code.

use super::*;
use std::collections::{BTreeMap, HashSet};
use ta_db::{Claimant, PushOwner};

#[derive(Clone, Debug)]
enum Op {
    CreateLink(&'static str),
    CreateViewer(&'static str),
    /// Restart with one more configured principal.
    Configure(&'static str),
    OpenLink(usize),
    LoginViewer(usize),
    LoginConfigured(usize),
    Subscribe(usize),
    Rename(usize, &'static str),
    Revoke(usize),
    DeleteLink(usize),
    Expire(usize),
    PasswordReset(usize),
    Deactivate(usize),
    DeleteViewer(usize),
    Logout(usize),
}

const LABELS: [&str; 3] = ["a", "b", ""];
const NAMES: [&str; 4] = ["token:a", "token:b", "plain", "op"];

/// Who registered a channel: a link id, a viewer account id or a
/// configured name.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Subscriber {
    Share(i32),
    Viewer(i64),
    Configured(String),
}

struct Session {
    key: String,
    principal: Principal,
    subscriber: Subscriber,
}

struct World {
    app: Arc<App>,
    db: Database,
    pool: SqlitePool,
    admin: axum::Router,
    configured: HashSet<String>,
    links: Vec<i32>,
    viewers: Vec<i64>,
    sessions: Vec<Session>,
    /// endpoint -> who registered it
    channels: BTreeMap<String, Subscriber>,
    next: usize,
    /// Whether the last rename changed the link's name. Saving the same
    /// label keeps the name, and its channels stay by design.
    renamed: bool,
}

fn master() -> Principal {
    Principal {
        role: "master".into(),
        ..user("operator")
    }
}

fn app_with(db: &Database, configured: &HashSet<String>) -> Arc<App> {
    let mut settings = settings();
    settings.configured = configured.clone();
    App::new(db.clone(), settings)
}

async fn world() -> World {
    let (_, pool) = fixture().await;
    let db = Database::Sqlite(pool.clone());
    let configured = HashSet::from(["op".to_owned()]);
    World {
        app: app_with(&db, &configured),
        admin: ta_viewer_admin::router(db.clone()).layer(Extension(master())),
        db,
        pool,
        configured,
        links: vec![],
        viewers: vec![],
        sessions: vec![],
        channels: BTreeMap::new(),
        next: 0,
        renamed: false,
    }
}

fn pick<T: Copy>(items: &[T], n: usize) -> Option<T> {
    (!items.is_empty()).then(|| items[n % items.len()])
}

impl World {
    async fn admin(&self, method: &str, path: &str, body: Value) -> u16 {
        let req = Request::builder()
            .method(method)
            .uri(format!("/api/admin/{path}"))
            .header("content-type", "application/json")
            .body(Body::from(if body.is_null() {
                String::new()
            } else {
                body.to_string()
            }))
            .unwrap();
        self.admin
            .clone()
            .oneshot(req)
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn sql(&self, sql: String) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn scalar<T>(&self, sql: &str) -> T
    where
        T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
    {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    fn session(&mut self, principal: Principal, subscriber: Subscriber) -> String {
        self.next += 1;
        let key = format!("session-{}", self.next);
        self.sessions.push(Session {
            key: key.clone(),
            principal,
            subscriber,
        });
        key
    }

    async fn store_session(&self, key: &str, name: &str, role: &str, source: Option<i32>) {
        sqlx::query(
            "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
             VALUES ($1,$2,$3,$4,unixepoch(),unixepoch())",
        )
        .bind(key)
        .bind(name)
        .bind(role)
        .bind(source)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn apply(&mut self, op: &Op) -> Result<(), String> {
        match *op {
            Op::CreateLink(label) => {
                self.next += 1;
                let id: i32 = sqlx::query_scalar(
                    "INSERT INTO viewer_tokens(label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_chat_refs)
                     VALUES ($1,$2,'s','operator','[]','[\"one\"]') RETURNING id",
                )
                .bind((!label.is_empty()).then_some(label))
                .bind(format!("hash-{}", self.next))
                .fetch_one(&self.pool)
                .await
                .unwrap();
                self.links.push(id);
            }
            Op::CreateViewer(name) => {
                let taken: bool = self
                    .scalar(&format!(
                        "SELECT EXISTS(SELECT 1 FROM viewer_accounts WHERE username='{name}')"
                    ))
                    .await;
                if !taken {
                    let id: i64 = sqlx::query_scalar(
                        "INSERT INTO viewer_accounts(username,password_hash,salt) VALUES ($1,'x','x') RETURNING id",
                    )
                    .bind(name)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
                    self.viewers.push(id);
                }
            }
            Op::Configure(name) => {
                // A configuration change takes effect on restart.
                self.configured.insert(name.to_owned());
                self.app = app_with(&self.db, &self.configured);
            }
            Op::OpenLink(n) => {
                let Some(id) = pick(&self.links, n) else {
                    return Ok(());
                };
                // A share login mints the link's current name, while it lives.
                let live: bool = self
                    .scalar(&format!(
                        "SELECT EXISTS(SELECT 1 FROM viewer_tokens WHERE id={id} AND is_revoked=0
                         AND (expires_at IS NULL OR expires_at > datetime('now')))"
                    ))
                    .await;
                if live {
                    let name = self.link_name(id).await.unwrap();
                    let key = self.session(share(&name), Subscriber::Share(id));
                    self.store_session(&key, &name, "token", Some(id)).await;
                }
            }
            Op::LoginViewer(n) => {
                let Some(id) = pick(&self.viewers, n) else {
                    return Ok(());
                };
                let row: Option<(String,)> = sqlx::query_as(
                    "SELECT username FROM viewer_accounts WHERE id=$1 AND is_active=1",
                )
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .unwrap();
                if let Some((name,)) = row {
                    let key = self.session(user(&name), Subscriber::Viewer(id));
                    self.store_session(&key, &name, "viewer", None).await;
                }
            }
            Op::LoginConfigured(n) => {
                let mut names: Vec<&String> = self.configured.iter().collect();
                names.sort();
                if let Some(name) = pick(&names, n) {
                    let name = name.clone();
                    let principal = Principal {
                        role: "master".into(),
                        ..user(&name)
                    };
                    self.session(principal, Subscriber::Configured(name));
                }
            }
            Op::Subscribe(n) => {
                let Some(i) = pick(&(0..self.sessions.len()).collect::<Vec<_>>(), n) else {
                    return Ok(());
                };
                self.next += 1;
                let endpoint = format!("{ENDPOINT}/{}", self.next);
                let session = &self.sessions[i];
                let stored = session.principal.role != "master";
                let mut req = Request::builder()
                    .method("POST")
                    .uri(SUB)
                    .body(Body::from(
                        json!({"endpoint":endpoint,"keys":{"p256dh":"synthetic","auth":"fixture"}})
                            .to_string(),
                    ))
                    .unwrap();
                if stored {
                    req.headers_mut().insert(
                        "cookie",
                        format!("viewer_auth={}", session.key).parse().unwrap(),
                    );
                }
                req.extensions_mut().insert(session.principal.clone());
                let subscriber = session.subscriber.clone();
                let status = routes(self.app.clone())
                    .oneshot(req)
                    .await
                    .unwrap()
                    .status()
                    .as_u16();
                if status == 200 {
                    self.channels.insert(endpoint, subscriber);
                }
            }
            Op::Rename(n, label) => {
                if let Some(id) = pick(&self.links, n) {
                    let before = self.link_name(id).await;
                    self.admin("PUT", &format!("tokens/{id}"), json!({"label":label}))
                        .await;
                    self.renamed = before != self.link_name(id).await;
                }
            }
            Op::Revoke(n) => {
                if let Some(id) = pick(&self.links, n) {
                    self.admin("PUT", &format!("tokens/{id}"), json!({"is_revoked":true}))
                        .await;
                }
            }
            Op::DeleteLink(n) => {
                if let Some(id) = pick(&self.links, n) {
                    self.admin("DELETE", &format!("tokens/{id}"), Value::Null)
                        .await;
                }
            }
            Op::Expire(n) => {
                if let Some(id) = pick(&self.links, n) {
                    // The clock passes the link's expiry; nothing runs.
                    self.sql(format!(
                        "UPDATE viewer_tokens SET expires_at='2001-01-01 00:00:00' WHERE id={id}"
                    ))
                    .await;
                }
            }
            Op::PasswordReset(n) => {
                if let Some(id) = pick(&self.viewers, n) {
                    self.admin(
                        "PUT",
                        &format!("viewers/{id}"),
                        json!({"password":"fixture-password-0001"}),
                    )
                    .await;
                }
            }
            Op::Deactivate(n) => {
                if let Some(id) = pick(&self.viewers, n) {
                    self.admin("PUT", &format!("viewers/{id}"), json!({"is_active":false}))
                        .await;
                }
            }
            Op::DeleteViewer(n) => {
                if let Some(id) = pick(&self.viewers, n) {
                    self.admin("DELETE", &format!("viewers/{id}"), Value::Null)
                        .await;
                }
            }
            Op::Logout(n) => {
                let Some(i) = pick(&(0..self.sessions.len()).collect::<Vec<_>>(), n) else {
                    return Ok(());
                };
                let session = self.sessions.remove(i);
                if session.principal.role != "master" {
                    ta_viewer_access::end_session(&self.db, &session.key)
                        .await
                        .unwrap();
                }
            }
        }
        self.forget_removed().await;
        self.delivered_only_to_owners().await
    }

    async fn link_name(&self, id: i32) -> Option<String> {
        let mut tx = self.pool.begin().await.unwrap();
        ta_db::share_link_name(&mut *tx, id.into()).await.unwrap()
    }

    async fn stored(&self) -> BTreeMap<String, String> {
        sqlx::query_as::<_, (String, String)>(
            "SELECT endpoint, COALESCE(username,'') FROM push_subscriptions",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
        .into_iter()
        .collect()
    }

    async fn forget_removed(&mut self) {
        let stored = self.stored().await;
        self.channels
            .retain(|endpoint, _| stored.contains_key(endpoint));
    }

    /// (b) A revoke, rename or deletion leaves none of the principal's
    /// channels.
    async fn check_ended(&self, principal: &Subscriber) -> Result<(), String> {
        let stored = self.stored().await;
        for (endpoint, subscriber) in &self.channels {
            if subscriber == principal && stored.contains_key(endpoint) {
                return Err(format!(
                    "(b) {endpoint} of {subscriber:?} survived its owner's change"
                ));
            }
        }
        Ok(())
    }

    /// (a) Every delivered channel's name is owned by the principal that
    /// registered it.
    async fn delivered_only_to_owners(&self) -> Result<(), String> {
        let chat = self.app.resolve("one").await.unwrap().unwrap();
        let stored = self.stored().await;
        for row in push::recipients(&self.app, &chat).await.unwrap() {
            let endpoint = row.endpoint().to_owned();
            let name = &stored[&endpoint];
            let owner = self.app.push_owner(name).await.unwrap();
            let Some(subscriber) = self.channels.get(&endpoint) else {
                return Err(format!("(a) {endpoint} delivered but never registered"));
            };
            let same = match (owner, subscriber) {
                (PushOwner::Owner(Claimant::Share(id)), Subscriber::Share(by)) => id == *by,
                (PushOwner::Owner(Claimant::Viewer), Subscriber::Viewer(by)) => {
                    let current: Option<i64> = sqlx::query_scalar(
                        "SELECT id FROM viewer_accounts WHERE username=$1 AND is_active=1",
                    )
                    .bind(name)
                    .fetch_optional(&self.pool)
                    .await
                    .unwrap();
                    current == Some(*by)
                }
                (PushOwner::Owner(Claimant::Configured), Subscriber::Configured(by)) => by == name,
                _ => false,
            };
            if !same {
                return Err(format!(
                    "(a) {endpoint} under {name:?}, registered by {subscriber:?}, delivered while the owner is {owner:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Run one sequence on a fresh archive. On a violation, return the step
/// and the reason.
async fn run(ops: &[Op]) -> Result<(), (usize, String)> {
    let mut world = world().await;
    for (step, op) in ops.iter().enumerate() {
        world.apply(op).await.map_err(|e| (step, e))?;
        let ended = match *op {
            Op::Rename(..) if !world.renamed => None,
            Op::Rename(n, _) | Op::Revoke(n) | Op::DeleteLink(n) => {
                pick(&world.links, n).map(Subscriber::Share)
            }
            Op::PasswordReset(n) | Op::Deactivate(n) | Op::DeleteViewer(n) => {
                pick(&world.viewers, n).map(Subscriber::Viewer)
            }
            _ => None,
        };
        if let Some(principal) = ended {
            world.check_ended(&principal).await.map_err(|e| (step, e))?;
        }
    }
    Ok(())
}

/// SplitMix64: a seeded generator with no dependency.
struct Seeded(u64);
impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn sequence(seed: u64, steps: usize) -> Vec<Op> {
    let mut rng = Seeded(seed);
    (0..steps)
        .map(|_| {
            let n = rng.below(8);
            let label = LABELS[rng.below(LABELS.len())];
            let name = NAMES[rng.below(NAMES.len())];
            match rng.below(30) {
                0..=3 => Op::CreateLink(label),
                4..=5 => Op::CreateViewer(name),
                6 => Op::Configure(name),
                7..=9 => Op::OpenLink(n),
                10..=11 => Op::LoginViewer(n),
                12 => Op::LoginConfigured(n),
                13..=17 => Op::Subscribe(n),
                18..=19 => Op::Rename(n, label),
                20 => Op::Revoke(n),
                21 => Op::DeleteLink(n),
                22..=24 => Op::Expire(n),
                25 => Op::PasswordReset(n),
                26 => Op::Deactivate(n),
                27 => Op::DeleteViewer(n),
                _ => Op::Logout(n),
            }
        })
        .collect()
}

/// Drop steps while the sequence still fails, then return what is left.
async fn shrink(mut ops: Vec<Op>) -> (Vec<Op>, usize, String) {
    let (mut step, mut why) = run(&ops).await.unwrap_err();
    ops.truncate(step + 1);
    let mut i = 0;
    while i < ops.len() {
        let mut fewer = ops.clone();
        fewer.remove(i);
        match run(&fewer).await {
            Err((s, w)) => {
                (step, why) = (s, w);
                fewer.truncate(s + 1);
                ops = fewer;
            }
            Ok(()) => i += 1,
        }
    }
    (ops, step, why)
}

async fn holds(ops: Vec<Op>, label: &str) {
    if run(&ops).await.is_err() {
        let (ops, step, why) = shrink(ops).await;
        panic!("{label}: shrunk to {ops:?}; step {step}: {why}");
    }
}

// The dead-link leak, spelled out so it always runs: a link's device
// registers, the link expires, then a viewer account, or after a restart a
// configured principal, takes the same name. Nothing may be delivered.
#[tokio::test]
async fn an_expired_links_channel_never_reaches_a_later_owner_of_its_name() {
    let opened = [
        Op::CreateLink("a"),
        Op::OpenLink(0),
        Op::Subscribe(0),
        Op::Expire(0),
    ];
    for later in [Op::CreateViewer("token:a"), Op::Configure("token:a")] {
        let mut ops = opened.to_vec();
        ops.push(later.clone());
        let mut world = world().await;
        for op in &ops {
            world.apply(op).await.unwrap();
        }
        assert_eq!(world.channels.len(), 1, "the link registered before expiry");
        let chat = world.app.resolve("one").await.unwrap().unwrap();
        assert!(
            push::recipients(&world.app, &chat)
                .await
                .unwrap()
                .is_empty(),
            "{later:?}"
        );
        holds(ops, &format!("{later:?}")).await;
    }
}

#[tokio::test]
async fn push_ownership_holds_over_random_sequences() {
    for seed in 0..120 {
        holds(sequence(seed, 24), &format!("seed {seed}")).await;
    }
}
