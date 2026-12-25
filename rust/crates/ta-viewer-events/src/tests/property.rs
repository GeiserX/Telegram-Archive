//! Push ownership as a property: random principals and random sequences of
//! the operations that create, end or move them, with these invariants
//! checked after every step.
//!
//! (a) A channel is delivered only while push_owner names exactly the
//!     principal that registered it, and a subscription succeeds only for
//!     a session that is the owner.
//! (b) No channel outlives its owner's revoke, rename or deletion, or the
//!     end of every session.
//! (c) push_owner answers, for every name in play, exactly what the
//!     ownership rule written out below says, from the rows as they stand.
//!
//! The generator is seeded, so every run checks the same sequences, and a
//! failure is shrunk by dropping steps while it still fails. Steps act mostly
//! on the most recent link, account or session, so they chain into
//! scenarios. A few sequences the seeds rarely reach run first. Every operation
//! goes through the real admin, access and events code; only an expiry is
//! set with SQL, since nothing runs when a link's time passes.

use super::*;
use chrono::NaiveDateTime;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use ta_db::{Claimant, Collision, PushOwner};

#[derive(Clone, Debug)]
enum Op {
    CreateLink(&'static str),
    CreateViewer(&'static str),
    /// Restart with one more configured principal.
    Configure(&'static str),
    /// Restart without a configured principal.
    Unconfigure(&'static str),
    OpenLink(usize),
    LoginViewer(usize),
    LoginConfigured(usize),
    Subscribe(usize),
    Rename(usize, &'static str),
    Revoke(usize),
    DeleteLink(usize),
    /// The link's expiry is the instant (c) checks at.
    Expire(usize),
    PasswordReset(usize),
    Deactivate(usize),
    Reactivate(usize),
    DeleteViewer(usize),
    Logout(usize),
    EndAll,
}

const LABELS: [&str; 3] = ["a", "b", ""];
const NAMES: [&str; 4] = ["token:a", "token:b", "plain", "ops"];
const PASSWORD: &str = "fixture-password-0001";

/// The instant (c) evaluates ownership at, and every expiry: a link that
/// expires exactly now is dead. Delivery reads the real clock, long after.
fn at() -> NaiveDateTime {
    chrono::NaiveDate::from_ymd_opt(2001, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
}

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
    /// Principal whose live session ended in the last `Op::Logout`.
    logged_out: Option<Subscriber>,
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
    let configured = HashSet::from(["ops".to_owned()]);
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
        logged_out: None,
    }
}

/// The `n`th most recent item, wrapping: sequences mostly act on what they
/// just created, so steps chain into real scenarios.
fn pick<T: Copy>(items: &[T], n: usize) -> Option<T> {
    (!items.is_empty()).then(|| items[items.len() - 1 - n % items.len()])
}

/// The ownership rule, written out once more from the claims: every link
/// that mints the name, an active viewer account, a configured principal.
/// One claimant that is live owns the name; anything else is a collision
/// or nobody.
fn expected(links: &[(i32, bool)], viewer: bool, configured: bool) -> PushOwner {
    let others = usize::from(viewer) + usize::from(configured);
    match (links, others) {
        ([], 0) => PushOwner::Nobody,
        ([], 1) if viewer => PushOwner::Owner(Claimant::Viewer),
        ([], 1) => PushOwner::Owner(Claimant::Configured),
        ([], _) => PushOwner::Collision(Collision::SharedName),
        ([(id, true)], 0) => PushOwner::Owner(Claimant::Share(*id)),
        ([(_, false)], 0) => PushOwner::Nobody,
        ([(_, true)], _) => PushOwner::Collision(Collision::SharedName),
        ([(_, false)], _) => PushOwner::Collision(Collision::DeadLink),
        _ => PushOwner::Collision(Collision::SharedLabel),
    }
}

impl World {
    async fn admin(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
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
        let res = self.admin.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn sql(&self, sql: String) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .unwrap();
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
        .bind(ta_scope::viewer_session_id(key))
        .bind(name)
        .bind(role)
        .bind(source)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// A restart: memory-only sessions of principals no longer configured
    /// are gone.
    fn restart(&mut self) {
        self.app = app_with(&self.db, &self.configured);
        let configured = &self.configured;
        self.sessions.retain(|s| match &s.subscriber {
            Subscriber::Configured(name) => configured.contains(name),
            _ => true,
        });
    }

    async fn apply(&mut self, op: &Op) -> Result<(), String> {
        match *op {
            Op::CreateLink(label) => {
                let (status, reply) = self
                    .admin(
                        "POST",
                        "tokens",
                        json!({"label":label,"allowed_chat_refs":["one"]}),
                    )
                    .await;
                assert_eq!(status, 200, "{reply}");
                self.links.push(reply["id"].as_i64().unwrap() as i32);
            }
            Op::CreateViewer(name) => {
                let (status, reply) = self
                    .admin(
                        "POST",
                        "viewers",
                        json!({"username":name,"password":PASSWORD}),
                    )
                    .await;
                if status == 200 {
                    self.viewers.push(reply["id"].as_i64().unwrap());
                }
            }
            Op::Configure(name) => {
                self.configured.insert(name.to_owned());
                self.restart();
            }
            Op::Unconfigure(name) => {
                self.configured.remove(name);
                self.restart();
            }
            Op::OpenLink(n) => {
                let Some(id) = pick(&self.links, n) else {
                    return Ok(());
                };
                // A share login mints the link's current name, while it lives.
                let live: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM viewer_tokens WHERE id=$1 AND is_revoked=0
                     AND (expires_at IS NULL OR expires_at > datetime('now')))",
                )
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .unwrap();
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
                        json!({"endpoint":endpoint,"keys":{"p256dh":P256DH,"auth":AUTH}})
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
                let name = session.principal.username.clone();
                let status = routes(self.app.clone())
                    .oneshot(req)
                    .await
                    .unwrap()
                    .status()
                    .as_u16();
                if status == 200 {
                    let owner = self.app.push_owner(&name).await.unwrap();
                    if !self.is_owner(&owner, &subscriber, &name).await {
                        return Err(format!(
                            "(a) {subscriber:?} registered under {name:?} while the owner is {owner:?}"
                        ));
                    }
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
                        "UPDATE viewer_tokens SET expires_at='{}' WHERE id={id}",
                        at().format("%Y-%m-%d %H:%M:%S")
                    ))
                    .await;
                }
            }
            Op::PasswordReset(n) => {
                if let Some(id) = pick(&self.viewers, n) {
                    self.admin(
                        "PUT",
                        &format!("viewers/{id}"),
                        json!({"password":PASSWORD}),
                    )
                    .await;
                }
            }
            Op::Deactivate(n) | Op::Reactivate(n) => {
                if let Some(id) = pick(&self.viewers, n) {
                    let active = matches!(op, Op::Reactivate(_));
                    self.admin("PUT", &format!("viewers/{id}"), json!({"is_active":active}))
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
                self.logged_out = None;
                let Some(i) = pick(&(0..self.sessions.len()).collect::<Vec<_>>(), n) else {
                    return Ok(());
                };
                let session = self.sessions.remove(i);
                if session.principal.role != "master"
                    && ta_viewer_access::end_session(&self.db, &session.key)
                        .await
                        .unwrap()
                        .is_some()
                {
                    self.logged_out = Some(session.subscriber);
                }
            }
            Op::EndAll => {
                let (status, reply) = self.admin("POST", "sessions/end-all", Value::Null).await;
                assert_eq!(status, 200, "{reply}");
                // Stored sessions end; the configured principals here live
                // only in memory, which this admin router has no cache of.
                self.sessions.retain(|s| s.principal.role == "master");
            }
        }
        self.forget_removed().await;
        self.owners_follow_the_rule().await?;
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

    /// Whether `subscriber` is the principal `owner` names for `name`.
    async fn is_owner(&self, owner: &PushOwner, subscriber: &Subscriber, name: &str) -> bool {
        match (owner, subscriber) {
            (PushOwner::Owner(Claimant::Share(id)), Subscriber::Share(by)) => id == by,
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
        }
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

    /// (c) For every name in play, push_owner at [at] equals the rule
    /// applied to the rows.
    async fn owners_follow_the_rule(&self) -> Result<(), String> {
        let links: Vec<(i32, String, i32, Option<NaiveDateTime>)> = sqlx::query_as(concat!(
            "SELECT id, ",
            ta_db::share_name!(),
            ", is_revoked, expires_at FROM viewer_tokens ORDER BY id"
        ))
        .fetch_all(&self.pool)
        .await
        .unwrap();
        let viewers: Vec<(String, i32)> =
            sqlx::query_as("SELECT username, is_active FROM viewer_accounts")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        let mut names: BTreeSet<String> = NAMES.iter().map(|n| n.to_string()).collect();
        names.insert(String::new());
        names.extend(links.iter().map(|l| l.1.clone()));
        names.extend(viewers.iter().map(|v| v.0.clone()));
        names.extend(self.configured.iter().cloned());
        let mut conn = self.pool.acquire().await.unwrap();
        for name in names {
            let claims: Vec<(i32, bool)> = links
                .iter()
                .filter(|l| l.1 == name)
                .map(|&(id, _, revoked, expires)| {
                    (id, revoked == 0 && expires.is_none_or(|e| e > at()))
                })
                .collect();
            let viewer = viewers.iter().any(|v| v.0 == name && v.1 == 1);
            let configured = name.is_empty() || self.configured.contains(&name);
            let want = expected(&claims, viewer, configured);
            let got = ta_db::push_owner(&mut *conn, &name, &self.configured, at())
                .await
                .unwrap();
            if got != want {
                return Err(format!(
                    "(c) {name:?}: push_owner says {got:?}, the rule {want:?}"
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
        for (row, _) in push::recipients(&self.app, &chat).await.unwrap() {
            let endpoint = row.endpoint().to_owned();
            let name = &stored[&endpoint];
            let owner = self.app.push_owner(name).await.unwrap();
            let Some(subscriber) = self.channels.get(&endpoint) else {
                return Err(format!("(a) {endpoint} delivered but never registered"));
            };
            if !self.is_owner(&owner, subscriber, name).await {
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
        let ended: Vec<Subscriber> = match *op {
            Op::Rename(..) if !world.renamed => vec![],
            Op::Rename(n, _) | Op::Revoke(n) | Op::DeleteLink(n) => pick(&world.links, n)
                .map(Subscriber::Share)
                .into_iter()
                .collect(),
            Op::PasswordReset(n) | Op::Deactivate(n) | Op::DeleteViewer(n) => {
                pick(&world.viewers, n)
                    .map(Subscriber::Viewer)
                    .into_iter()
                    .collect()
            }
            Op::EndAll => world
                .links
                .iter()
                .map(|&id| Subscriber::Share(id))
                .chain(world.viewers.iter().map(|&id| Subscriber::Viewer(id)))
                .collect(),
            Op::Logout(_) => world.logged_out.take().into_iter().collect(),
            _ => vec![],
        };
        for principal in ended {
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
            let n = rng.below(3);
            let label = LABELS[rng.below(LABELS.len())];
            let name = NAMES[rng.below(NAMES.len())];
            match rng.below(35) {
                0..=3 => Op::CreateLink(label),
                4..=5 => Op::CreateViewer(name),
                6..=7 => Op::Configure(name),
                8..=9 => Op::Unconfigure(name),
                10..=12 => Op::OpenLink(n),
                13..=14 => Op::LoginViewer(n),
                15..=16 => Op::LoginConfigured(n),
                17..=21 => Op::Subscribe(n),
                22..=24 => Op::Rename(n, label),
                25 => Op::Revoke(n),
                26 => Op::DeleteLink(n),
                27 => Op::Expire(n),
                28 => Op::PasswordReset(n),
                29 => Op::Deactivate(n),
                30 => Op::Reactivate(n),
                31 => Op::DeleteViewer(n),
                32 => Op::EndAll,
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

// A configured principal registers, a restart removes it, and a viewer
// account then takes its name. The device it left behind must never get the
// new account's alerts: creating the account removes it.
#[tokio::test]
async fn unconfigured_principal_channel_leaks_to_new_viewer() {
    let ops = vec![
        Op::LoginConfigured(0),
        Op::Subscribe(0),
        Op::Unconfigure("ops"),
        Op::CreateViewer("ops"),
    ];
    let mut world = world().await;
    for op in &ops[..2] {
        world.apply(op).await.unwrap();
    }
    assert_eq!(
        world.channels.len(),
        1,
        "the configured principal registered"
    );
    holds(ops, "unconfigured").await;
}

/// Sequences the random seeds rarely reach, run first by the same checker:
/// each hands a name to a new owner right after someone else registered
/// under it.
fn regressions() -> Vec<(&'static str, Vec<Op>)> {
    use Op::*;
    vec![
        // A renamed link's old session asks under the old name, now another
        // link's.
        (
            "old session, new link",
            vec![
                CreateLink("a"),
                OpenLink(0),
                Rename(0, "b"),
                CreateLink("a"),
                Subscribe(0),
            ],
        ),
        // The same old session asks under a name now configured.
        (
            "old session, configured name",
            vec![
                CreateLink("a"),
                OpenLink(0),
                Rename(0, "b"),
                Configure("token:a"),
                Subscribe(0),
            ],
        ),
        // A configured principal registers, is removed at a restart, and a
        // new link takes its name.
        (
            "removed principal, new link",
            vec![
                Configure("token:a"),
                LoginConfigured(0),
                Subscribe(0),
                Unconfigure("token:a"),
                CreateLink("a"),
            ],
        ),
        // The same, with a link renamed onto the name.
        (
            "removed principal, renamed link",
            vec![
                Configure("token:a"),
                LoginConfigured(0),
                Subscribe(0),
                Unconfigure("token:a"),
                CreateLink("b"),
                Rename(0, "a"),
            ],
        ),
    ]
}

/// Sequences checked at once. Each one hashes passwords on the blocking
/// pool, so this also bounds the CPU the test takes.
const AT_ONCE: usize = 2;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_ownership_holds_over_random_sequences() {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(AT_ONCE));
    let mut runs = tokio::task::JoinSet::new();
    let sequences = regressions()
        .into_iter()
        .map(|(label, ops)| (label.to_owned(), ops))
        .chain((0..160).map(|seed| (format!("seed {seed}"), sequence(seed, 32))));
    for (label, ops) in sequences {
        let slots = slots.clone();
        runs.spawn(async move {
            let _slot = slots
                .acquire_owned()
                .await
                .expect("the semaphore stays open");
            holds(ops, &label).await
        });
    }
    while let Some(result) = runs.join_next().await {
        if let Err(panic) = result {
            std::panic::resume_unwind(panic.into_panic());
        }
    }
}
