//! Account-scoped Telegram reads and update batches for Archive-TG.
//! See the crate README for store ownership and checkpoint rules.
#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stdout, clippy::print_stderr))]

mod account;
mod download;
mod messages;
#[cfg(feature = "mock")]
pub mod mock;
mod mtproxy;
mod pages;
mod receiver;
mod retry;
use retry::Call;
pub use retry::{Backoff, Retry};
mod store;
pub mod telethon;
mod updates;

pub use account::{Account, Options, Prompt};
pub use download::{Download, DownloadOptions, FileOutcome, Parallel};
pub use grammers_client::{
    session::{
        types::{ChannelState, PeerId, PeerRef},
        updates::UpdateAndPeers,
    },
    tl,
};
pub use messages::{History, Lookup, Observation};
pub use pages::{DialogCursor, Folder, Page, TopicCursor};
pub use updates::{Event, Listener, classify, envelope_id};

use grammers_client::{
    InvocationError,
    sender::SenderPoolHandle,
    session::{BoxFuture, storages::ErasedSession, types::PeerInfo},
};
use std::{io, time::Duration};
use tl::{Deserializable, RemoteCall};

pub type Result<T> = std::result::Result<T, Error>;

/// Keep network error payloads (which can include proxy URLs) out of diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    InvalidSession(&'static str),
    #[error("{}: {source}", path.display())]
    SessionCandidate {
        path: std::path::PathBuf,
        source: Box<Error>,
    },
    #[error("{0}")]
    SessionInUse(&'static str),
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("unexpected Telegram reply: {0}")]
    Reply(&'static str),
    #[error("no account store found")]
    MissingStore,
    #[error("cannot access the account store")]
    Store,
    /// The store did not open because its file could not be locked, read or written.
    #[error(
        "Cannot use the account store at {}: {cause}. Stop any other program that uses it. If there is none, its file system cannot lock files: mount an SMB/CIFS share with nobrl.",
        path.display()
    )]
    StoreUnusable {
        path: std::path::PathBuf,
        cause: String,
    },
    /// Another process holds the account store's lock. Only one process can
    /// use a session at a time; stop the other one or run it through it.
    #[error("the session file {} is in use by another process", .0.display())]
    StoreHeld(std::path::PathBuf),
    #[error("authorization required")]
    Unauthorized,
    #[error("account identity did not match")]
    WrongAccount,
    #[error("login cancelled")]
    Cancelled,
    #[error("login code expired, restart login to request a new code")]
    CodeExpired,
    #[error("login attempts exhausted")]
    Attempts,
    #[error("QR login expired, run login again when the phone is ready")]
    QrExpired,
    #[error("sign-up is not supported")]
    SignUp,
    #[error("paid login challenges are unsupported")]
    PaidLogin,
    #[error("rate limited for {seconds} seconds (premium: {premium})")]
    Flood { seconds: u32, premium: bool },
    #[error("Telegram RPC {code}{}", known(name))]
    Rpc {
        code: i32,
        name: String,
        value: Option<u32>,
    },
    #[error("Telegram connection interrupted")]
    Disconnected,
    #[error("sender pool stopped, reopen the account")]
    Stopped,
    #[error("Telegram transport or protocol failure")]
    Protocol,
    #[error("file reference expired, refresh the source message")]
    RefreshFile,
    #[error("CDN download unavailable or integrity check failed")]
    Cdn,
    #[error("file empty, truncated, or larger than allowed")]
    Size,
    /// The transfer ended before the declared size. A retry may complete it.
    #[error("download ended before the declared size")]
    Short,
    /// The destination was published or already exists. Dropping the path
    /// retries removing only the staging link.
    #[error("download staging cleanup pending")]
    CleanupPending(tempfile::TempPath),
    #[error("file I/O failed: {0}")]
    File(#[from] io::Error),
}

/// The error names of Telegram that a text may show. The server chooses the
/// name, so any other one can hold the name of a person and is left out.
const KNOWN: &str = "API_ID_INVALID AUTH_KEY_DUPLICATED AUTH_KEY_UNREGISTERED CHANNEL_INVALID \
     CHANNEL_PRIVATE CHAT_ADMIN_REQUIRED CHAT_FORBIDDEN CHAT_ID_INVALID FILE_ID_INVALID \
     FILE_MIGRATE FILE_TOKEN_INVALID LOCATION_INVALID LOCATION_NOT_AVAILABLE MSG_ID_INVALID \
     PASSWORD_HASH_INVALID PEER_ID_INVALID PHONE_CODE_INVALID PHONE_NUMBER_BANNED \
     PHONE_NUMBER_INVALID RPC_CALL_FAIL SESSION_REVOKED USER_BANNED_IN_CHANNEL \
     USER_DEACTIVATED WEBFILE_NOT_AVAILABLE";

fn known(name: &str) -> String {
    match KNOWN.split(' ').find(|&known| known == name) {
        Some(name) => format!(": {name}"),
        None => String::new(),
    }
}

impl Error {
    /// The error for a log line: no text that names a peer, and no path but a
    /// media folder that refused access.
    pub fn describe(&self) -> String {
        match self {
            Self::File(e) => ta_files::Denied::of(e).map_or_else(
                || format!("I/O error ({:?})", e.kind()),
                |denied| denied.to_string(),
            ),
            Self::StoreHeld(_) => "the session file is in use".into(),
            Self::SessionCandidate { source, .. } => source.describe(),
            Self::StoreUnusable { cause, .. } => format!("cannot use the account store: {cause}"),
            Self::Flood { seconds, .. } => format!("FloodWait of {seconds}s"),
            // Their texts are fixed. Each one is named, so that a new variant
            // needs a decision here.
            Self::Rpc { .. }
            | Self::InvalidSession(_)
            | Self::SessionInUse(_)
            | Self::Invalid(_)
            | Self::Reply(_)
            | Self::MissingStore
            | Self::Store
            | Self::Unauthorized
            | Self::WrongAccount
            | Self::Cancelled
            | Self::CodeExpired
            | Self::Attempts
            | Self::QrExpired
            | Self::SignUp
            | Self::PaidLogin
            | Self::Disconnected
            | Self::Stopped
            | Self::Protocol
            | Self::RefreshFile
            | Self::Cdn
            | Self::Size
            | Self::Short
            | Self::CleanupPending(_) => self.to_string(),
        }
    }

    /// Telegram reports the stored location of a media file as unavailable or
    /// invalid. A fresh message gives a new location, so the download loops
    /// refresh and try again, as 9.x does (media_errors.py:27-41). Map
    /// previews get the same name from another request and keep it as an
    /// RPC error, so it is not mapped to [Error::RefreshFile].
    pub fn is_media_location(&self) -> bool {
        matches!(self, Self::Rpc { name, .. }
            if matches!(name.as_str(), "LOCATION_NOT_AVAILABLE" | "LOCATION_INVALID"))
    }
}

/// What an I/O error says about a lost connection. The system's own text and
/// the kind name no host. Any other text can hold the proxy URL and its login.
pub(crate) fn io_text(error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(_) => error.to_string(),
        None => error.kind().to_string(),
    }
}

/// Why no connection through the proxy was made. Every text of the SOCKS
/// client is fixed, except that of an I/O error.
pub(crate) fn socks_text(error: &tokio_socks::Error) -> String {
    match error {
        tokio_socks::Error::Io(e) => proxy_text(e),
        e => e.to_string(),
    }
}

/// [`io_text`] for the connection to the proxy itself.
pub(crate) fn proxy_text(error: &io::Error) -> String {
    use io::ErrorKind::{NotFound, Other};
    // The kind of a failed name lookup has no stable name.
    let lookup = matches!(error.kind(), NotFound | Other)
        || format!("{:?}", error.kind()) == "Uncategorized";
    if error.raw_os_error().is_none() && lookup {
        return "its host name was not found".into();
    }
    io_text(error)
}

impl From<InvocationError> for Error {
    fn from(error: InvocationError) -> Self {
        match error {
            InvocationError::Rpc(e) => match (e.name.as_str(), e.value) {
                ("FLOOD_WAIT" | "FLOOD_PREMIUM_WAIT", Some(seconds)) => Self::Flood {
                    seconds,
                    premium: e.name == "FLOOD_PREMIUM_WAIT",
                },
                (
                    "FILE_REFERENCE_EXPIRED" | "FILE_REFERENCE_INVALID" | "FILEREF_UPGRADE_NEEDED",
                    _,
                ) => Self::RefreshFile,
                ("PHONE_CODE_EXPIRED", _) => Self::CodeExpired,
                _ if e.code == 401 => Self::Unauthorized,
                _ => Self::Rpc {
                    code: e.code,
                    name: e.name,
                    value: e.value,
                },
            },
            InvocationError::Io(_) => Self::Disconnected,
            InvocationError::Dropped(_) => Self::Stopped,
            InvocationError::Session(_) => Self::Store,
            _ => Self::Protocol,
        }
    }
}

// Keep the test boundary below TL serialization. Only read operations use this
// retry loop. In particular a failed sendCode is never automatically replayed.
trait Wire: Sync {
    fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, grammers_client::Result<Vec<u8>>>;
}

impl Wire for SenderPoolHandle {
    fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, grammers_client::Result<Vec<u8>>> {
        Box::pin(self.raw_invoke_in_dc(dc, body))
    }
}

#[derive(Clone, Copy)]
pub struct Backup<'a> {
    wire: &'a dyn Wire,
    session: &'a ErasedSession,
    retry: Retry,
    account: Option<&'a Account>,
}

impl Backup<'_> {
    /// Use ONCE for background work (e.g. reaction sweeps) that should defer on flood.
    pub fn with_retry(mut self, retry: Retry) -> Self {
        self.retry = retry;
        self
    }

    /// Retry a short server wait on this page or chunk without exponential
    /// escalation. Copies of the reader keep independent operation thresholds.
    pub fn with_short_floods(mut self, seconds: i64) -> Self {
        self.retry.backoff.short_wait = Duration::from_secs(seconds.max(0) as u64);
        self.retry.backoff.transfer = "_fetch_media_bytes_bounded";
        self
    }

    /// Whether the caller waits out each flood wait above the ceiling, and logs it.
    pub fn hand_back_floods(mut self, on: bool) -> Self {
        self.retry.backoff.hands_back = on;
        self
    }

    /// Inside a request, wait out only what [Self::with_short_floods] allows.
    /// A longer flood wait is returned at once.
    pub fn only_short_floods(mut self) -> Self {
        self.retry.max_wait = self.retry.backoff.short_wait;
        self
    }

    /// The name this account's own session store keeps for a person, group or
    /// channel. It sends no request.
    pub async fn known_name(&self, id: i64) -> Result<Option<String>> {
        let Some(store) = self.account.and_then(|a| a.store.as_ref()) else {
            return Ok(None);
        };
        store.name(id).await.map_err(|_| Error::Store)
    }

    /// Keep the access hashes and the names that a reply carries.
    async fn cache(&self, users: &[tl::enums::User], chats: &[tl::enums::Chat]) -> Result<()> {
        cache(self.session, users, chats).await?;
        if let Some(store) = self.account.and_then(|a| a.store.as_ref()) {
            // A name is optional: a failed write never costs the reply.
            let _ = store.keep_names(&peer_names(users, chats)).await;
        }
        Ok(())
    }

    pub async fn peer(&self, id: PeerId) -> Result<Option<PeerRef>> {
        self.session.peer_ref(id).await.map_err(|_| Error::Store)
    }

    /// Why the connection was lost, for the log line of a request. It never
    /// holds the address, login or secret of a proxy.
    fn cause(&self, error: &InvocationError) -> Option<String> {
        let InvocationError::Io(e) = error else {
            return None;
        };
        // Only a connection that was never made carries this error. One that
        // was open and broke has the system's own.
        let socks = || {
            let e = e.get_ref()?.downcast_ref::<tokio_socks::Error>()?;
            // Our own adapter knows why it closed the connection.
            let adapter = self.account.and_then(Account::proxy_failure);
            Some(adapter.unwrap_or_else(|| socks_text(e)))
        };
        // grammers looks up the proxy's name itself, with an error of its own.
        let lookup = || {
            let own = e.kind() == io::ErrorKind::Other || e.kind() == io::ErrorKind::NotFound;
            (own && self.account.is_some_and(|a| a.looks_up_proxy)).then(|| proxy_text(e))
        };
        match socks().or_else(lookup) {
            Some(text) => Some(format!("proxy connection failed: {text}")),
            // It says nothing.
            None if e.kind() == io::ErrorKind::Other => None,
            None => Some(io_text(e)),
        }
    }

    /// The failure of a login request, which nothing repeats or logs.
    fn login_error(&self, error: InvocationError) -> Error {
        if let Some(cause) = self.cause(&error) {
            ta_say::say!(Warn, "connection", "Could not connect to Telegram: {cause}");
        }
        error.into()
    }

    fn read_error(&self, error: InvocationError) -> Error {
        // An interrupted connection can drop a pending oneshot while its
        // pool remains healthy. A fresh read then creates a new connection.
        // After a refused key, that connection tries the saved key again.
        let lost = match error {
            InvocationError::Dropped(_) => self.account.is_some_and(Account::running),
            InvocationError::Session(_) => self.account.is_some_and(Account::key_refused),
            _ => false,
        };
        if lost {
            Error::Disconnected
        } else {
            error.into()
        }
    }

    async fn read<R: RemoteCall>(&self, request: &R) -> Result<R::Return> {
        let dc = self.session.home_dc_id().map_err(|_| Error::Store)?;
        self.read_in(dc, request).await
    }

    async fn get_me(&self) -> Result<Vec<tl::enums::User>> {
        let request = tl::functions::users::GetUsers {
            id: vec![tl::enums::InputUser::UserSelf],
        };
        let dc = self.session.home_dc_id().map_err(|_| Error::Store)?;
        self.read_as(Call::Named("get_me"), dc, &request).await
    }

    async fn read_in<R: RemoteCall>(&self, dc: i32, request: &R) -> Result<R::Return> {
        self.read_as(Call::of::<R>(), dc, request).await
    }

    async fn read_as<R: RemoteCall>(&self, call: Call, dc: i32, request: &R) -> Result<R::Return> {
        let mut attempts = self.retry.attempts(call);
        loop {
            let mut lost = false;
            let sent = self.wire.send(dc, request.to_bytes());
            #[cfg(test)]
            let sent = not_found(self.session, dc, sent);
            let failure = match tokio::time::timeout(Duration::from_secs(60), sent).await {
                Ok(Ok(bytes)) => {
                    attempts.answered();
                    return R::Return::from_bytes(&bytes).map_err(|_| Error::Protocol);
                }
                // Only an unregistered foreign key permits a media authorization exchange.
                Ok(Err(InvocationError::Rpc(e)))
                    if e.code == 401
                        && e.name == "AUTH_KEY_UNREGISTERED"
                        && dc != self.session.home_dc_id().map_err(|_| Error::Store)? =>
                {
                    return Err(Error::Rpc {
                        code: e.code,
                        name: e.name,
                        value: e.value,
                    });
                }
                Ok(Err(e)) => {
                    attempts.because(self.cause(&e));
                    let failure = self.read_error(e);
                    lost = matches!(failure, Error::Disconnected);
                    failure
                }
                Err(_) => {
                    attempts.because(None);
                    Error::Disconnected
                }
            };
            attempts.wait(failure, lost).await?;
        }
    }
}

async fn cache(
    session: &ErasedSession,
    users: &[tl::enums::User],
    chats: &[tl::enums::Chat],
) -> Result<()> {
    if users.is_empty() && chats.is_empty() {
        return Ok(());
    }
    let peers = users
        .iter()
        .map(PeerInfo::from)
        .chain(chats.iter().map(PeerInfo::from))
        .collect();
    session.cache_peers(peers).await.map_err(|_| Error::Store)
}

#[cfg(test)]
thread_local! {
    /// The keys that the next reads of this thread get after error 404.
    pub(crate) static NEW_KEYS: std::cell::RefCell<Vec<[u8; 256]>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Does what grammers does after the transport error 404: it stores a new key
/// before it uses the connection (`create_connection` in its sender pool).
#[cfg(test)]
fn not_found<'a>(
    session: &'a ErasedSession,
    dc: i32,
    sent: BoxFuture<'a, grammers_client::Result<Vec<u8>>>,
) -> BoxFuture<'a, grammers_client::Result<Vec<u8>>> {
    Box::pin(async move {
        if let Some(key) = NEW_KEYS.with_borrow_mut(Vec::pop) {
            let mut option = session.dc_option(dc).unwrap().unwrap();
            option.auth_key = Some(key);
            let saved = session.set_dc_option(&option).await;
            saved.map_err(InvocationError::Session)?;
        }
        sent.await
    })
}

/// `first last`, else the username.
fn person_name(first: Option<&str>, last: Option<&str>, username: Option<&str>) -> Option<String> {
    let parts: Vec<_> = [first, last]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        let username = username.map(str::trim).filter(|s| !s.is_empty());
        return username.map(str::to_owned);
    }
    Some(parts.join(" "))
}

/// The names in a reply, by marked id. As Telethon's session file, they come
/// only from complete objects.
fn peer_names(users: &[tl::enums::User], chats: &[tl::enums::Chat]) -> Vec<(i64, String)> {
    use tl::enums::{Chat, User};
    let people = users.iter().filter_map(|user| match user {
        User::User(u) if !u.min => {
            let (first, last) = (u.first_name.as_deref(), u.last_name.as_deref());
            Some((u.id, person_name(first, last, u.username.as_deref())?))
        }
        _ => None,
    });
    let groups = chats.iter().filter_map(|chat| {
        let (id, title) = match chat {
            Chat::Chat(c) => (PeerId::chat(c.id), &c.title),
            Chat::Channel(c) if !c.min => (PeerId::channel(c.id), &c.title),
            _ => return None,
        };
        Some((
            id?.bot_api_dialog_id()?,
            person_name(Some(title), None, None)?,
        ))
    });
    people.chain(groups).collect()
}

/// How long a socket test may wait before it counts as hung. It only stops
/// a hang: no assertion measures time, and a loaded box can take seconds
/// for a local handshake.
#[cfg(test)]
pub(crate) const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(test)]
mod tests;
