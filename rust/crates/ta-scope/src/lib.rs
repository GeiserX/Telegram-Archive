//! Shared visibility rules for HTTP, push and live updates.
//! An empty grant is a denial. Only the operator's empty display filter is inert.

pub mod query;

/// Derive the lookup key for a random 256-bit viewer cookie. The colon
/// distinguishes a digest from 9.x URL-safe random values. The complete
/// digest fits the original VARCHAR(64) column on both databases.
pub fn viewer_session_id(cookie: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    format!(
        "sha256:{}",
        URL_SAFE_NO_PAD.encode(Sha256::digest(cookie.as_bytes()))
    )
}

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

/// Name of the viewer session cookie.
pub const SESSION_COOKIE: &str = "viewer_auth";

/// Read one cookie from every `Cookie` header value, in request order, with
/// the rule the authentication layer uses: an exact name match, surrounding
/// double quotes removed, and the last occurrence wins. An empty last value
/// means no cookie. Every handler that reads the session cookie again must
/// use this, or it can resolve a different session than the one authenticated.
///
/// ```
/// let headers = ["viewer_auth=stale; theme=dark", "viewer_auth=\"fresh\""];
/// assert_eq!(ta_scope::cookie(headers, "viewer_auth"), Some("fresh"));
/// assert_eq!(ta_scope::cookie(["viewer_auth=a; viewer_auth="], "viewer_auth"), None);
/// ```
pub fn cookie<'a>(headers: impl IntoIterator<Item = &'a str>, name: &str) -> Option<&'a str> {
    headers
        .into_iter()
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .filter(|(k, _)| *k == name)
        .map(|(_, v)| v.trim_matches('"'))
        .last()
        .filter(|v| !v.is_empty())
}

/// The viewer session key, read with [cookie].
pub fn session_cookie<'a>(headers: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    cookie(headers, SESSION_COOKIE)
}

// Normalized display filters by their configured ids.
type Normalized = HashMap<Vec<i64>, Arc<[i64]>>;

/// The operator display filter (`DISPLAY_CHAT_IDS`) after normalization,
/// shared by every part of the process. A positive id becomes its marked
/// `-100...` channel id when only that channel is archived. The first
/// successful `normalize` result is kept for the life of the process, so HTTP
/// reads, live updates and push all filter on the same ids. A failed
/// `normalize` is not kept: that caller gets the configured ids unchanged,
/// which match no more chats than the normalized ids, and the next caller
/// tries again. An empty configuration never calls `normalize`.
pub async fn display_filter<E, F>(configured: &[i64], normalize: impl FnOnce() -> F) -> Arc<[i64]>
where
    F: Future<Output = Result<Vec<i64>, E>>,
{
    // Keyed by the configured ids, so one process holds one entry in practice.
    static NORMALIZED: OnceLock<Mutex<Normalized>> = OnceLock::new();
    if configured.is_empty() {
        return Arc::from([]);
    }
    let cache = NORMALIZED.get_or_init(Mutex::default);
    let lock = || cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(ids) = lock().get(configured) {
        return ids.clone();
    }
    match normalize().await {
        Ok(ids) => lock()
            .entry(configured.to_vec())
            .or_insert_with(|| ids.into())
            .clone(),
        Err(_) => configured.into(),
    }
}

/// The intersection of the display filter, account grants and chat grants.
/// An absent grant (`None`) imposes no restriction. A present empty grant
/// (`Some("[]")`) permits no rows.
///
/// ```
/// use ta_scope::ChatScope;
/// let scope = ChatScope::from_columns([7], Some("[2]"), None, false);
/// assert!(scope.allows(2, 7, "room"));
/// assert!(!scope.allows(1, 7, "room"));
/// assert!(!scope.allows(2, 8, "other"));
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct ChatScope {
    ids: Option<BTreeSet<i64>>,
    accounts: Option<BTreeSet<i64>>,
    refs: Option<BTreeSet<String>>,
}

/// Whether a request's grant leaves out part of the archive. Only
/// [Limited::of] makes one, so every reader decides it the same way. The
/// operator's display filter is not a grant and does not count: it applies
/// to unrestricted logins too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Limited(bool);

impl Limited {
    /// Limited when any of the request's scopes carries a grant. An unreadable
    /// grant is an empty one, so it counts, and so does having no scope at all.
    ///
    /// ```
    /// use ta_scope::{ChatScope, Limited};
    /// let limited = |accounts, refs| {
    ///     Limited::of([&ChatScope::from_columns([7], accounts, refs, false)]).get()
    /// };
    /// assert!(!limited(None, None));
    /// assert!(limited(Some("[1]"), None) && limited(None, Some("not json")));
    /// assert!(Limited::of([]).get());
    /// ```
    pub fn of<'a>(scopes: impl IntoIterator<Item = &'a ChatScope>) -> Self {
        let mut scopes = scopes.into_iter().peekable();
        Self(
            scopes.peek().is_none()
                || scopes.any(|scope| scope.accounts.is_some() || scope.refs.is_some()),
        )
    }

    pub fn get(self) -> bool {
        self.0
    }
}

/// Key for an archived conversation. The same chat id can occur in multiple accounts.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Chat<'a> {
    pub account_id: i64,
    pub chat_id: i64,
    pub chat_ref: &'a str,
    pub kind: &'a str,
}

// Python integers have unbounded precision. Ignore valid integers which
// cannot match an archive key. Other JSON types still invalidate the grant.
fn account_ids(raw: &str) -> BTreeSet<i64> {
    let Ok(values) = serde_json::from_str::<Vec<&serde_json::value::RawValue>>(raw) else {
        return BTreeSet::new();
    };
    let mut ids = BTreeSet::new();
    for value in values {
        let token = value.get();
        if !token
            .trim_start_matches('-')
            .bytes()
            .all(|b| b.is_ascii_digit())
        {
            return BTreeSet::new();
        }
        if let Ok(id) = token.parse::<i64>() {
            ids.insert(id);
        }
    }
    ids
}

impl ChatScope {
    /// Convert stored JSON grants. An invalid member invalidates the entire list.
    /// A remaining legacy grant with neither modern field means migration is incomplete.
    pub fn from_columns(
        display_ids: impl IntoIterator<Item = i64>,
        allowed_accounts: Option<&str>,
        allowed_chat_refs: Option<&str>,
        has_legacy_grant: bool,
    ) -> Self {
        let ids: BTreeSet<_> = display_ids.into_iter().collect();
        let mut accounts = allowed_accounts.map(account_ids);
        let mut refs = allowed_chat_refs.map(|raw| serde_json::from_str(raw).unwrap_or_default());
        if has_legacy_grant && accounts.is_none() && refs.is_none() {
            accounts = Some(BTreeSet::new());
            refs = Some(BTreeSet::new());
        }
        Self {
            ids: (!ids.is_empty()).then_some(ids),
            accounts,
            refs,
        }
    }

    /// Operator filter for chat listings. The account picker ignores it.
    pub fn display_ids(&self) -> Option<&BTreeSet<i64>> {
        self.ids.as_ref()
    }

    /// An empty set must compile to a predicate that matches no account.
    pub fn allowed_accounts(&self) -> Option<&BTreeSet<i64>> {
        self.accounts.as_ref()
    }

    /// An empty set must compile to a predicate that matches no chat.
    pub fn allowed_chat_refs(&self) -> Option<&BTreeSet<String>> {
        self.refs.as_ref()
    }

    /// True only when no active filter restricts this caller.
    pub fn unrestricted(&self) -> bool {
        self.ids.is_none() && self.accounts.is_none() && self.refs.is_none()
    }

    /// Whether this grant alone leaves out part of the archive.
    pub fn limited(&self) -> Limited {
        Limited::of([self])
    }

    /// A row is visible only when every active filter permits it.
    pub fn allows(&self, account_id: i64, chat_id: i64, chat_ref: &str) -> bool {
        self.ids.as_ref().is_none_or(|ids| ids.contains(&chat_id))
            && self
                .accounts
                .as_ref()
                .is_none_or(|ids| ids.contains(&account_id))
            && self
                .refs
                .as_ref()
                .is_none_or(|refs| refs.contains(chat_ref))
    }

    /// Fold only visible copies of shared chats. Use the lowest entitled account
    /// as the stable representative, preserving the input order of surviving rows.
    /// Pass all candidates before pagination. Direct links still use `allows`.
    pub fn displayed<'a>(&self, chats: &[Chat<'a>]) -> Vec<Chat<'a>> {
        let mut lowest = BTreeMap::<i64, i64>::new();
        let visible = chats
            .iter()
            .copied()
            .filter(|row| self.allows(row.account_id, row.chat_id, row.chat_ref));
        for row in visible.clone().filter(|row| row.kind != "private") {
            lowest
                .entry(row.chat_id)
                .and_modify(|account| *account = (*account).min(row.account_id))
                .or_insert(row.account_id);
        }
        visible
            .filter(|row| {
                row.kind == "private" || lowest.get(&row.chat_id) == Some(&row.account_id)
            })
            .collect()
    }
}

/// Identity resolved by the viewer before it dispatches a protected request.
#[derive(Clone)]
pub struct Principal {
    pub username: String,
    pub role: String,
    pub scope: ChatScope,
    pub no_download: bool,
}

/// Optional extension from authentication middleware. Supply a stable opaque
/// session identifier only after validating the session. Raw request cookies
/// are never trusted as rate-limit keys.
#[derive(Clone)]
pub struct VerifiedSession {
    pub username: String,
    pub id: String,
}

/// The names the configured principals sign in with, read from the same
/// variables and with the same gates the authentication layer applies, so
/// push ownership and login never disagree about who is configured:
///
/// - `VIEWER_USERNAME`, only when `VIEWER_PASSWORD` is also set;
/// - `OIDC_ADMIN_USERS`, lowercased as single sign-on compares them, only
///   when password login and every OIDC setting are configured;
/// - `AUTH_PROXY_ADMIN_USERS`, only when `AUTH_PROXY_HEADER` is set;
/// - `anonymous`, only when `ALLOW_ANONYMOUS_VIEWER` is on and neither
///   password nor proxy login is configured.
///
/// `get` returns a variable's value, or an empty string when it is unset.
///
/// ```
/// let env = |k: &str| match k {
///     "VIEWER_USERNAME" => "admin".to_owned(),
///     "VIEWER_PASSWORD" => "secret".to_owned(),
///     "AUTH_PROXY_ADMIN_USERS" => "ops".to_owned(),
///     _ => String::new(),
/// };
/// let names = ta_scope::configured_principals(env);
/// assert!(names.contains("admin") && !names.contains("ops"));
/// ```
pub fn configured_principals(get: impl Fn(&str) -> String) -> HashSet<String> {
    let value = |key: &str| get(key).trim().to_owned();
    let list = |key: &str| {
        value(key)
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let master = value("VIEWER_USERNAME");
    let passwords = !master.is_empty() && !value("VIEWER_PASSWORD").is_empty();
    let proxy = !value("AUTH_PROXY_HEADER").is_empty();
    let mut names = HashSet::new();
    if passwords {
        let oidc = !value("OIDC_ISSUER").trim_end_matches('/').is_empty()
            && ["OIDC_CLIENT_ID", "OIDC_CLIENT_SECRET", "OIDC_REDIRECT_URI"]
                .iter()
                .all(|key| !value(key).is_empty());
        if oidc {
            names.extend(list("OIDC_ADMIN_USERS").iter().map(|n| n.to_lowercase()));
        }
        names.insert(master);
    }
    if proxy {
        names.extend(list("AUTH_PROXY_ADMIN_USERS"));
    }
    if !passwords && !proxy && get("ALLOW_ANONYMOUS_VIEWER").eq_ignore_ascii_case("true") {
        names.insert("anonymous".to_owned());
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: [Chat<'static>; 4] = [
        Chat {
            account_id: 2,
            chat_id: -7,
            chat_ref: "second",
            kind: "channel",
        },
        Chat {
            account_id: 1,
            chat_id: 8,
            chat_ref: "one",
            kind: "private",
        },
        Chat {
            account_id: 1,
            chat_id: -7,
            chat_ref: "first",
            kind: "channel",
        },
        Chat {
            account_id: 2,
            chat_id: 8,
            chat_ref: "two",
            kind: "private",
        },
    ];

    fn refs(scope: &ChatScope) -> Vec<&'static str> {
        scope
            .displayed(&ROWS)
            .into_iter()
            .map(|row| row.chat_ref)
            .collect()
    }

    #[test]
    fn scope_precedes_folding_and_private_chats_remain_distinct() {
        let all = ChatScope::from_columns([], None, None, false);
        assert!(all.unrestricted());
        assert_eq!(refs(&all), ["one", "first", "two"]);
        assert!(all.allows(2, -7, "second"));
        let account = ChatScope::from_columns([], Some("[2]"), None, false);
        assert_eq!(refs(&account), ["second", "two"]);
        let filtered = ChatScope::from_columns([-7], None, Some(r#"["second","two"]"#), false);
        assert_eq!(refs(&filtered), ["second"]);
    }

    #[test]
    fn malformed_and_unconverted_grants_fail_closed() {
        for raw in [
            "",
            "null",
            "{}",
            "true",
            "1",
            "[]",
            "[1,true]",
            "[1.0]",
            r#"[1,"one"]"#,
        ] {
            let scope = ChatScope::from_columns([], Some(raw), None, false);
            assert!(!scope.unrestricted());
            assert!(refs(&scope).is_empty());
            assert!(refs(&ChatScope::from_columns([], None, Some(raw), false)).is_empty());
        }
        assert!(refs(&ChatScope::from_columns([], None, None, true)).is_empty());
        assert_eq!(
            refs(&ChatScope::from_columns([], Some("[1,1]"), None, true)),
            ["one", "first"]
        );
    }

    #[test]
    fn session_cookie_matches_the_authentication_rule() {
        for (headers, expected) in [
            (vec!["viewer_auth=one"], Some("one")),
            (vec!["viewer_auth=\"quoted\""], Some("quoted")),
            (vec!["viewer_auth=stale; viewer_auth=fresh"], Some("fresh")),
            (
                vec!["viewer_auth=stale", "a=b; viewer_auth=fresh"],
                Some("fresh"),
            ),
            (
                vec!["viewer_auth=bogus;  viewer_auth=\"fresh\" "],
                Some("fresh"),
            ),
            (vec!["xviewer_auth=x; viewer_authx=y"], None),
            (vec!["viewer_auth=one; viewer_auth="], None),
            (vec!["viewer_auth=\"\""], None),
            (vec!["theme=dark"], None),
            (vec![], None),
        ] {
            assert_eq!(session_cookie(headers.clone()), expected, "{headers:?}");
        }
        assert_eq!(cookie(["oidc_session=1"], "oidc_session"), Some("1"));
    }

    fn ready<T>(future: impl Future<Output = T>) -> T {
        use std::task::{Context, Poll, Waker};
        match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("test futures complete at once"),
        }
    }

    #[test]
    fn display_filter_keeps_only_a_successful_normalization() {
        // Ids unique to this test: the cache is shared by the whole process.
        let configured = [990_001, -990_002];
        let calls = std::cell::Cell::new(0);
        let failing = || {
            calls.set(calls.get() + 1);
            async { Err::<Vec<i64>, ()>(()) }
        };
        assert_eq!(*ready(display_filter(&configured, failing)), configured);
        assert_eq!(*ready(display_filter(&configured, failing)), configured);
        assert_eq!(calls.get(), 2);
        let marked = [-1_000_000_990_001, -990_002];
        let working = || {
            calls.set(calls.get() + 1);
            async move { Ok::<_, ()>(marked.to_vec()) }
        };
        assert_eq!(*ready(display_filter(&configured, working)), marked);
        assert_eq!(*ready(display_filter(&configured, failing)), marked);
        assert_eq!(*ready(display_filter(&configured, working)), marked);
        assert_eq!(calls.get(), 3);
        assert!(ready(display_filter(&[], failing)).is_empty());
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn intersection_matches_independent_filters_in_all_48_cells() {
        let accounts = [
            (None, 15),
            (Some("[]"), 0),
            (Some("[1]"), 6),
            (Some("[2]"), 9),
        ];
        let grants = [
            (None, 15),
            (Some("[]"), 0),
            (Some(r#"["second","one"]"#), 3),
            (Some(r#"["first","two"]"#), 12),
        ];
        for (ids, display_mask) in [(vec![], 15), (vec![-7], 5), (vec![8], 10)] {
            for (account, account_mask) in accounts {
                for (grant, grant_mask) in grants {
                    let scope = ChatScope::from_columns(ids.iter().copied(), account, grant, false);
                    let mask = display_mask & account_mask & grant_mask;
                    for (i, row) in ROWS.iter().enumerate() {
                        assert_eq!(
                            scope.allows(row.account_id, row.chat_id, row.chat_ref),
                            mask & (1 << i) != 0
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn retain_representable_ids_but_reject_mixed_types() {
    for v in [
        "9223372036854775808",
        "-9223372036854775809",
        "100000000000000000000000000000000000",
    ] {
        let scope = ChatScope::from_columns([], Some(&format!("[1,{v}]")), None, false);
        assert!(scope.allows(1, 7, "room"));
        assert!(!scope.allows(2, 7, "room"));
    }
    for raw in ["[1,null]", "[1,2.0]", "[1,1e999]", "[1,true]"] {
        assert!(!ChatScope::from_columns([], Some(raw), None, false).allows(1, 7, "room"));
    }
}
