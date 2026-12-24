use crate::{
    Backup, Error, Listener, Result, Retry,
    mtproxy::{Bridge, Endpoint, Padded, Route, Socks},
    store::{NewStore, Store},
    tl,
    updates::Inbox,
};
use grammers_client::{
    Client, SenderPool, SignInError,
    client::PasswordToken,
    sender::{
        ConnectionParams, NoRetries, SenderPoolFatHandle, UpdatesConfiguration, UpdatesReceiver,
    },
};
use grammers_session::{Session, types::ChannelState};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};
use ta_config::TelegramProxy;
use tokio::{sync::Mutex, task::JoinHandle};
use zeroize::Zeroizing;

#[cfg(test)]
mod mtproxy_tests;
mod qr;

pub struct Options {
    pub api_id: i32,
    pub device_model: String,
    /// SOCKS5 only. MTProxy secrets are never serialized into URLs.
    pub proxy_url: Option<String>,
    mtproxy: Option<Endpoint>,
    socks: Option<Socks>,
    pub retry: Retry,
}

impl Options {
    pub fn new(api_id: i32) -> Self {
        Self {
            api_id,
            device_model: "Telegram Archive".into(),
            proxy_url: None,
            mtproxy: None,
            socks: None,
            retry: Retry::from_env(),
        }
    }

    /// Apply a proxy from ta-config. Propagate failure to avoid a direct connection.
    pub fn with_proxy(mut self, proxy: &TelegramProxy) -> Result<Self> {
        self.socks = None;
        let (addr, port, auth) = match proxy {
            TelegramProxy::MtProxy { addr, port, secret } => {
                self.mtproxy = Some(Endpoint::new(addr, *port, secret)?);
                self.proxy_url = None;
                return Ok(self);
            }
            TelegramProxy::Socks5 {
                addr, port, auth, ..
            } => (addr, port, auth),
        };
        self.mtproxy = None;
        let invalid = || Error::Invalid("SOCKS5 proxy");
        let host = match addr.parse() {
            Ok(ip) => url::Host::Ipv6(ip),
            Err(_) => url::Host::parse_opaque(addr).map_err(|_| invalid())?,
        };
        let mut url = url::Url::parse(&format!("socks5://{host}:{port}")).map_err(|_| invalid())?;
        if let Some((user, password)) = auth {
            if user.is_empty() || password.is_empty() {
                return Err(invalid());
            }
            if user.len() > 255 || password.len() > 255 || *port == 0 || addr.is_empty() {
                return Err(invalid());
            }
            url.set_username(user).map_err(|_| invalid())?;
            url.set_password(Some(password)).map_err(|_| invalid())?;
            // Grammers sends URL userinfo verbatim. Keep the original bytes
            // when delimiters, escaped octets or Unicode would be transformed.
            if url.username() != user
                || url.password() != Some(password.as_str())
                || user.contains('%')
                || password.contains('%')
            {
                let host = match host {
                    url::Host::Ipv6(ip) => ip.to_string(),
                    _ => host.to_string(),
                };
                self.socks = Some(Socks {
                    host,
                    port: *port,
                    user: Zeroizing::new(user.clone()),
                    password: Zeroizing::new(password.clone()),
                });
                self.proxy_url = None;
                return Ok(self);
            }
        }
        self.proxy_url = Some(url.into());
        self.validate_proxy()?;
        Ok(self)
    }

    pub(crate) fn validate_proxy(&self) -> Result<()> {
        if let Some(proxy) = &self.proxy_url {
            let parsed = url::Url::parse(proxy).map_err(|_| Error::Invalid("proxy"))?;
            // The connector sends URL userinfo verbatim, without decoding it.
            let encoded = |value: &str| {
                value.as_bytes().windows(3).any(|bytes| {
                    bytes[0] == b'%' && bytes[1].is_ascii_hexdigit() && bytes[2].is_ascii_hexdigit()
                })
            };
            if encoded(parsed.username()) || parsed.password().is_some_and(encoded) {
                return Err(Error::Invalid("percent-encoded SOCKS5 credentials"));
            }
            if self.mtproxy.is_some()
                || self.socks.is_some()
                || parsed.scheme() != "socks5"
                || parsed.host().is_none()
                || parsed.port().is_none_or(|p| p == 0)
                || !matches!(parsed.path(), "" | "/")
                || parsed.query().is_some()
                || parsed.fragment().is_some()
            {
                return Err(Error::Invalid("SOCKS5 proxy"));
            }
        }
        Ok(())
    }

    pub(crate) async fn bridge(
        &self,
        resolve: impl Fn(SocketAddr) -> Option<i32> + Send + Sync + 'static,
    ) -> Result<Option<Bridge>> {
        self.validate_proxy()?;
        let route = match (&self.mtproxy, &self.socks) {
            (Some(endpoint), None) => Route::Mt(endpoint.clone()),
            (None, Some(endpoint)) => Route::Socks(endpoint.clone()),
            (None, None) => return Ok(None),
            _ => return Err(Error::Invalid("proxy route")),
        };
        Ok(Some(Bridge::start(route, resolve).await?))
    }

    fn params(&self, bridge: Option<&Bridge>) -> Result<ConnectionParams> {
        self.validate_proxy()?;
        if (self.mtproxy.is_some() || self.socks.is_some()) != bridge.is_some()
            || bridge.is_some_and(|b| b.padded != self.mtproxy.is_some())
        {
            return Err(Error::Invalid("MTProxy route"));
        }
        let mut params = ConnectionParams {
            device_model: self.device_model.clone(),
            proxy_url: self.proxy_url.clone(),
            retry_policy: Box::new(NoRetries),
            // Tokio allocates queue blocks on demand. Leave room for bursts
            // within one runner poll, independently of the relay spill limit.
            updates_channel_capacity: 65_535.try_into().unwrap(),
            ..Default::default()
        };
        if let Some(bridge) = bridge {
            params.proxy_url = Some(bridge.url.clone());
            if bridge.padded {
                params.transport = Box::new(|| Box::new(Padded));
            }
        }
        Ok(params)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Prompt {
    Code,
    Password,
}

fn digits(value: &str) -> Zeroizing<String> {
    let mut digits = Zeroizing::new(
        value
            .chars()
            .filter(char::is_ascii_digit)
            .collect::<String>(),
    );
    if digits.starts_with("00") {
        digits.drain(..2);
    }
    digits
}

pub(crate) fn matches_phone(expected: &str, returned: Option<&str>) -> bool {
    let expected = digits(expected);
    !expected.is_empty() && returned.is_some_and(|s| digits(s) == expected)
}

// Keep grammers tokens local to the login exchange. The UI only sees a
// challenge kind and may cancel at either prompt.
trait Login {
    type Token;
    async fn submit(&self, token: Option<Self::Token>, answer: &str) -> Result<Step<Self::Token>>;
}

enum Step<T> {
    Done,
    RetryCode,
    Password(T),
}

// grammers 0.12 panics on paid or immediate-success replies, and its
// LoginToken fields are private. Handle the two phone RPCs at the TL layer
// and leave the password exchange to the client.
struct PhoneLogin<'a> {
    client: &'a Client,
    phone: &'a str,
    hash: Zeroizing<String>,
}

fn code_hash(reply: tl::enums::auth::SentCode, pending: &AtomicBool) -> Result<Zeroizing<String>> {
    use tl::enums::auth::SentCode;
    match reply {
        SentCode::Code(code) => Ok(Zeroizing::new(code.phone_code_hash)),
        SentCode::PaymentRequired(_) => Err(Error::PaidLogin),
        SentCode::Success(_) => {
            // The store is signed in now.
            pending.store(true, Relaxed);
            Err(Error::Reply("unexpected immediate login"))
        }
    }
}

fn code_failure<T>(error: grammers_client::InvocationError) -> Result<Step<T>> {
    if error.is("PHONE_CODE_INVALID") || error.is("PHONE_CODE_EMPTY") {
        Ok(Step::RetryCode)
    } else {
        Err(error.into())
    }
}

impl Login for PhoneLogin<'_> {
    type Token = PasswordToken;

    async fn submit(
        &self,
        token: Option<PasswordToken>,
        answer: &str,
    ) -> Result<Step<PasswordToken>> {
        if let Some(token) = token {
            return match self.client.check_password(token, answer).await {
                Ok(_) => Ok(Step::Done),
                Err(SignInError::InvalidCode) => Ok(Step::RetryCode),
                Err(SignInError::PasswordRequired(token) | SignInError::InvalidPassword(token)) => {
                    Ok(Step::Password(token))
                }
                Err(SignInError::SignUpRequired) => Err(Error::SignUp),
                Err(SignInError::Other(e)) => Err(e.into()),
            };
        }
        let request = tl::functions::auth::SignIn {
            phone_number: self.phone.to_owned(),
            phone_code_hash: self.hash.to_string(),
            phone_code: Some(answer.trim().to_owned()),
            email_verification: None,
        };
        match self.client.invoke(&request).await {
            Ok(tl::enums::auth::Authorization::Authorization(_)) => Ok(Step::Done),
            Ok(tl::enums::auth::Authorization::SignUpRequired(_)) => Err(Error::SignUp),
            Err(e) if e.is("SESSION_PASSWORD_NEEDED") => {
                let password = self
                    .client
                    .invoke(&tl::functions::account::GetPassword {})
                    .await?;
                Ok(Step::Password(PasswordToken::new(password.into())))
            }
            Err(e) => code_failure(e),
        }
    }
}

/// `pending` is set before anything that can complete a login. Clear it only
/// when Telegram's answer rules a login out: after a lost connection or a
/// server error the request may still have signed in.
fn settle<T>(pending: &AtomicBool, reply: Result<T>, open: fn(&T) -> bool) -> Result<T> {
    let ruled_out = match &reply {
        Ok(answer) => open(answer),
        Err(Error::Rpc { code, .. }) => (400..500).contains(code),
        Err(Error::Flood { .. } | Error::CodeExpired | Error::Unauthorized | Error::SignUp) => true,
        Err(_) => false,
    };
    pending.fetch_and(!ruled_out, Relaxed);
    reply
}

async fn interactive<L: Login, F: Future<Output = Option<String>>>(
    login: L,
    pending: &AtomicBool,
    mut password: Option<L::Token>,
    mut prompt: impl FnMut(Prompt) -> F,
) -> Result<()> {
    let mut attempts = 0;
    while attempts < 3 {
        let kind = if password.is_some() {
            Prompt::Password
        } else {
            Prompt::Code
        };
        let answer = Zeroizing::new(prompt(kind).await.ok_or(Error::Cancelled)?);
        attempts += 1;
        pending.store(true, Relaxed);
        let step = login.submit(password.take(), &answer).await;
        match settle(pending, step, |step| !matches!(step, Step::Done))? {
            Step::Done => return Ok(()),
            Step::RetryCode if kind == Prompt::Code => {}
            Step::RetryCode => return Err(Error::Protocol),
            Step::Password(token) => {
                if kind == Prompt::Code {
                    attempts = 0;
                }
                password = Some(token);
            }
        }
    }
    Err(Error::Attempts)
}

// One line per import, without key material or the phone number. 9.x logs
// the same session file name at startup.
fn report_import(session_path: &Path, imported: crate::telethon::Imported) {
    let name = session_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let state = if imported.update_state {
        "with its update state"
    } else {
        "without saved update state"
    };
    ta_say::say!(
        Info,
        "connection",
        "Imported the 9.x Telethon session of {name} (data center {}, {state}). The Telethon file is unchanged.",
        imported.dc_id
    );
}

async fn until<T>(
    stop: impl Future<Output = ()>,
    login: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        () = stop => Err(Error::Cancelled),
        result = login => result,
    }
}

// A silent peer must not delay reporting a rejected identity indefinitely.
async fn reject_login(error: Error, sign_out: impl Future) -> Error {
    if matches!(error, Error::WrongAccount) {
        let _ = tokio::time::timeout(Duration::from_secs(5), sign_out).await;
    }
    error
}

/// Whether a proxy URL has a host name, not an IP address.
fn names_host(url: &str) -> bool {
    let url = url::Url::parse(url).ok();
    // A URL of this scheme keeps an IPv4 address as a name.
    matches!(url.as_ref().and_then(url::Url::host), Some(url::Host::Domain(name))
        if name.parse::<std::net::Ipv4Addr>().is_err())
}

/// One account owns a single sender pool. Borrow backup handles freely and
/// consume updates in order from one listener.
pub struct Account {
    pub(crate) client: Client,
    handle: SenderPoolFatHandle,
    runner: Option<JoinHandle<()>>,
    bridge: Option<Bridge>,
    /// grammers itself looks up the proxy's host name.
    pub(crate) looks_up_proxy: bool,
    // The account's own handle on the store, so a shutdown can close it.
    pub(crate) store: Option<Arc<Store>>,
    updates: Mutex<Option<Inbox>>,
    needs_baseline: bool,
    retry: Retry,
    me: tl::enums::User,
    /// When Telegram takes requests for whole rich messages again.
    pub(crate) rich_pause: std::sync::Mutex<Option<tokio::time::Instant>>,
}

impl Account {
    /// Initial authorization and explicit reauthorization both require a NEW
    /// directory. Never pass an existing session as a login source. A failed or
    /// stopped login deletes it, unless Telegram may have accepted the login.
    /// `stop` ends the login with `Error::Cancelled` once the store is complete:
    /// SQLite can still write into one that is cut off while it is created.
    pub async fn authorize_new<F: Future<Output = Option<String>>>(
        dir: &Path,
        options: Options,
        phone: &str,
        api_hash: &str,
        stop: impl Future<Output = ()>,
        prompt: impl FnMut(Prompt) -> F,
    ) -> Result<Self> {
        let (store, account) = Self::fresh(dir, options, phone, api_hash).await?;
        let login = async {
            let hash = account
                .request_code(phone, api_hash, &store.pending)
                .await?;
            interactive(
                PhoneLogin {
                    client: &account.client,
                    phone,
                    hash,
                },
                &store.pending,
                None,
                prompt,
            )
            .await?;
            account.finish_login(dir, phone).await
        };
        until(stop, login).await
    }

    async fn fresh(
        dir: &Path,
        options: Options,
        phone: &str,
        api_hash: &str,
    ) -> Result<(NewStore, Self)> {
        if api_hash.is_empty() {
            return Err(Error::Invalid("API hash"));
        }
        Self::check(&options, phone)?;
        let dir = crate::telethon::store_dir(dir);
        let (store, session) = crate::store::create(&dir).await?;
        Ok((store, Self::start_prepared(session, &options).await?))
    }

    async fn finish_login(mut self, dir: &Path, phone: &str) -> Result<Self> {
        if let Err(e) = self.verify(phone).await {
            return Err(reject_login(e, self.client.sign_out()).await);
        }
        self.keep_copy(dir, phone).await;
        Ok(self)
    }

    async fn request_code(
        &self,
        phone: &str,
        api_hash: &str,
        pending: &AtomicBool,
    ) -> Result<Zeroizing<String>> {
        let request = tl::functions::auth::SendCode {
            phone_number: phone.to_owned(),
            api_id: self.handle.api_id,
            api_hash: api_hash.to_owned(),
            settings: tl::types::CodeSettings {
                allow_flashcall: false,
                current_number: false,
                allow_app_hash: false,
                allow_missed_call: false,
                allow_firebase: false,
                unknown_number: false,
                logout_tokens: None,
                token: None,
                app_sandbox: None,
            }
            .into(),
        };
        // Only a DC migration can reissue this non-idempotent request.
        let reply = match self.client.invoke(&request).await {
            Err(grammers_client::InvocationError::Rpc(e)) if e.code == 303 => {
                let target = e
                    .value
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or(Error::Protocol)?;
                let session = &self.handle.session;
                let old = session.home_dc_id().map_err(|_| Error::Store)?;
                self.handle.thin.disconnect_from_dc(old);
                session
                    .set_home_dc_id(target)
                    .await
                    .map_err(|_| Error::Store)?;
                let again = self.client.invoke(&request).await;
                again.map_err(|e| self.backup().login_error(e))?
            }
            other => other.map_err(|e| self.backup().login_error(e))?,
        };
        code_hash(reply, pending)
    }

    /// Resume only. An unauthorized store never triggers a new code. On the
    /// first start after an upgrade from 9.x, a missing store is imported once
    /// from the Telethon session beside it (`<dir>.session`), which is left
    /// untouched. The phone check below still applies to the imported login.
    pub async fn resume(dir: &Path, options: Options, phone: &str) -> Result<Self> {
        Self::resume_until(dir, options, phone, std::future::pending()).await
    }

    /// [`Account::resume`] that `stop` can end at any point until the login is
    /// verified. After that it only writes the small copy of the store and
    /// returns the account, which the caller shuts down. A stop returns
    /// `Error::Cancelled` after every client this start ran has shut down,
    /// its runner joined. An imported store is published only once its login
    /// is verified, so a stop or a wrong phone leaves nothing at `dir` and the
    /// next start imports again.
    pub async fn resume_until(
        dir: &Path,
        options: Options,
        phone: &str,
        stop: impl Future<Output = ()>,
    ) -> Result<Self> {
        Self::check(&options, phone)?;
        let mut stop = std::pin::pin!(stop);
        if let Some(staged) = crate::telethon::stage_if_missing(dir, stop.as_mut()).await? {
            // The trial client never outlives this block. It runs on the
            // staged store, which cannot move while open.
            let session =
                crate::store::open_at(&staged.path(), false, &crate::telethon::store_dir(dir))
                    .await?;
            let mut trial = Self::start_prepared(session, &options).await?;
            let checked = tokio::select! {
                biased;
                checked = trial.verify(phone) => checked,
                () = stop.as_mut() => Err(Error::Cancelled),
            };
            // Close, not drop: the staged folder is renamed or deleted next.
            let stopped = trial.shutdown_and_close().await;
            checked?;
            stopped?;
            #[cfg(test)]
            AFTER_TRIAL.with(|hook| hook.get().map(|f| f()));
            // A stop during the trial's shutdown publishes nothing either.
            let late = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(stop.as_mut().poll(cx).is_ready())
            })
            .await;
            if late {
                return Err(Error::Cancelled);
            }
            match staged.publish() {
                Ok(imported) => report_import(dir, imported),
                // Another start published the same import first.
                Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let store = crate::store::resume(&crate::telethon::store_dir(dir), phone).await?;
        let mut account = Self::start_prepared(store, &options).await?;
        let checked = tokio::select! {
            biased;
            checked = account.verify(phone) => checked,
            () = stop.as_mut() => Err(Error::Cancelled),
        };
        match checked {
            Ok(()) => {
                account.keep_copy(dir, phone).await;
                Ok(account)
            }
            Err(e) => {
                let _ = account.shutdown().await;
                Err(e)
            }
        }
    }

    fn check(options: &Options, phone: &str) -> Result<()> {
        if digits(phone).is_empty() {
            return Err(Error::Invalid("phone"));
        }
        if options.api_id <= 0 {
            return Err(Error::Invalid("API ID"));
        }
        options.validate_proxy()
    }

    #[cfg(test)]
    async fn start(dir: &Path, options: &Options, fresh: bool) -> Result<Self> {
        // Callers pass the configured session path; see telethon::store_dir.
        let dir = &crate::telethon::store_dir(dir);
        // Refuse an unsupported proxy before any store is created.
        options.validate_proxy()?;
        Self::start_prepared(crate::store::open(dir, fresh).await?, options).await
    }

    async fn start_prepared(session: Store, options: &Options) -> Result<Self> {
        let session = Arc::new(session);
        match Self::start_on(session.clone(), options).await {
            Ok(account) => Ok(account),
            Err(e) => {
                // A staged store is deleted next: let SQLite release it first.
                let _ = close_last(Some(session)).await;
                Err(e)
            }
        }
    }

    async fn start_on(session: Arc<Store>, options: &Options) -> Result<Self> {
        let routing = Arc::downgrade(&session);
        let bridge = options
            .bridge(move |target| routing.upgrade()?.dc_for(target))
            .await?;
        let params = options.params(bridge.as_ref())?;
        // Snapshot before any connection can receive updates or login can
        // replace an empty checkpoint with a more recent server head.
        let needs_baseline = session.updates_state().await.map_err(|_| Error::Store)?.pts == 0;
        session
            .begin_capture(needs_baseline)
            .await
            .map_err(|_| Error::Store)?;
        let SenderPool {
            runner,
            updates,
            handle,
        } = SenderPool::with_configuration(session.clone(), options.api_id, params);
        let client = Client::new(handle.clone());
        let runner = tokio::spawn(runner.run());
        Ok(Self {
            client,
            handle,
            runner: Some(runner),
            looks_up_proxy: options.proxy_url.as_deref().is_some_and(names_host),
            bridge,
            store: Some(session.clone()),
            updates: Mutex::new(Some(Inbox::durable(updates, session))),
            needs_baseline,
            retry: options.retry,
            me: tl::types::UserEmpty { id: 0 }.into(),
            rich_pause: Default::default(),
        })
    }

    async fn verify(&mut self, phone: &str) -> Result<()> {
        let users = self.backup().get_me().await?;
        let [tl::enums::User::User(user)] = users.as_slice() else {
            return Err(Error::Unauthorized);
        };
        if !user.is_self || user.bot || !matches_phone(phone, user.phone.as_deref()) {
            return Err(Error::WrongAccount);
        }
        self.handle
            .session
            .cache_peer(user.into())
            .await
            .map_err(|_| Error::Store)?;
        {
            let mut slot = self.updates.lock().await;
            let inbox = slot.as_mut().ok_or(Error::Stopped)?;
            if self.needs_baseline {
                inbox.initialize(self.backup()).await?;
            } else {
                // Start spilling captured originals before the dialog walk.
                inbox.start_relay();
            }
            inbox.check()?;
        }
        self.me = users.into_iter().next().unwrap();
        Ok(())
    }

    pub(crate) fn key_refused(&self) -> bool {
        let store = self.store.as_ref();
        store.is_some_and(|store| store.key_refused.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Best effort: a login that works must not fail for its copy.
    async fn keep_copy(&self, dir: &Path, phone: &str) {
        let dir = crate::telethon::store_dir(dir);
        let Some(store) = &self.store else { return };
        if store.keep_copy(&dir, phone).await.is_err() {
            ta_say::say!(
                Warn,
                "connection",
                "Could not save a copy of the session in {}. The login works without it.",
                dir.display()
            );
        }
    }

    /// Why our own adapter could not reach the proxy.
    pub(crate) fn proxy_failure(&self) -> Option<String> {
        self.bridge.as_ref()?.failure()
    }

    pub(crate) fn running(&self) -> bool {
        self.runner.as_ref().is_some_and(|task| !task.is_finished())
    }

    pub(crate) fn validate_cdn_route(&self, cdn: &Options) -> Result<()> {
        if self.bridge.as_ref().is_some_and(|b| {
            if b.padded {
                cdn.mtproxy.is_none()
            } else {
                cdn.socks.is_none()
            }
        }) {
            return Err(Error::Invalid("MTProxy CDN route"));
        }
        Ok(())
    }

    pub fn me(&self) -> &tl::enums::User {
        &self.me
    }

    pub fn backup(&self) -> Backup<'_> {
        Backup {
            wire: &self.handle.thin,
            session: &*self.handle.session,
            account: Some(self),
            retry: self.retry,
        }
    }

    /// Seed previously unseen channels from dialog pts before catch-up.
    /// Never move a persisted checkpoint forward to the latest dialog head.
    pub async fn listen(&self, channels: &[ChannelState]) -> Result<Listener<'_>> {
        let mut slot = self.updates.lock().await;
        let session = &self.handle.session;
        slot.as_mut()
            .ok_or(Error::Invalid("second listener"))?
            .seed(self.backup(), channels)
            .await?;
        Inbox::attach(&mut slot, self.backup(), |rx| {
            UpdatesReceiver::create(
                self.handle.thin.clone(),
                session.clone(),
                rx,
                UpdatesConfiguration { catch_up: true },
            )
        })
        .await
    }

    pub async fn shutdown(mut self) -> Result<()> {
        self.handle.quit();
        let runner = self
            .runner
            .take()
            .unwrap()
            .await
            .map_err(|_| Error::Stopped);
        // Even a failed runner must release the relay's store references.
        // Only a clean stop permits retirement of the recovery guards.
        let inbox = self.updates.get_mut().as_mut().ok_or(Error::Stopped)?;
        inbox.shutdown_after(runner).await
    }

    /// [`Account::shutdown`], then close the store and wait until its files
    /// are released, so its folder can be moved or deleted at once: Windows
    /// refuses both while a file in the folder is open. Fails with
    /// `Error::Store` while anything else still holds the store.
    pub(crate) async fn shutdown_and_close(mut self) -> Result<()> {
        let store = self.store.take();
        let bridge = self.bridge.take();
        let stopped = self.shutdown().await;
        // The proxy's accept loop resolves routes through the store.
        if let Some(bridge) = bridge {
            bridge.stop().await;
        }
        let closed = close_last(store).await;
        stopped.and(closed)
    }
}

/// Close a store nothing else holds, and wait until SQLite has released its
/// file. A dropped store closes the file later, on the driver's thread.
async fn close_last(store: Option<Arc<Store>>) -> Result<()> {
    let Some(store) = store else {
        return Ok(());
    };
    let store = Arc::try_unwrap(store).map_err(|_| Error::Store)?;
    store.close().await.map_err(|_| Error::Store)
}

impl Drop for Account {
    fn drop(&mut self) {
        if self.runner.is_some() {
            self.handle.quit();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::tests::{home, logged_in};
    use std::{future::ready, sync::atomic::Ordering};

    #[test]
    fn paid_login_is_an_error_and_ordinary_challenges_keep_the_code_hash() {
        let paid = tl::types::auth::SentCodePaymentRequired {
            store_product: String::new(),
            phone_code_hash: "unused".into(),
            support_email_address: String::new(),
            support_email_subject: String::new(),
            premium_days: 1,
            currency: "USD".into(),
            amount: 1,
        };
        assert!(matches!(
            code_hash(paid.into(), &AtomicBool::new(false)),
            Err(Error::PaidLogin)
        ));
        // An immediate login keeps its store.
        let user = tl::types::UserEmpty { id: 1 };
        let done = tl::types::auth::SentCodeSuccess {
            authorization: tl::types::auth::Authorization {
                setup_password_required: false,
                otherwise_relogin_days: None,
                tmp_sessions: None,
                future_auth_token: None,
                user: user.into(),
            }
            .into(),
        };
        let pending = AtomicBool::new(false);
        assert!(matches!(
            code_hash(done.into(), &pending),
            Err(Error::Reply(_))
        ));
        assert!(pending.into_inner());
        let ordinary = tl::types::auth::SentCode {
            r#type: tl::types::auth::SentCodeTypeApp { length: 5 }.into(),
            phone_code_hash: "synthetic".into(),
            next_type: None,
            timeout: None,
        };
        assert_eq!(
            code_hash(ordinary.into(), &AtomicBool::new(false))
                .unwrap()
                .as_str(),
            "synthetic"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rejecting_login_bounds_cleanup_and_preserves_the_original_error() {
        let start = tokio::time::Instant::now();
        let error = reject_login(Error::WrongAccount, std::future::pending::<()>()).await;
        assert!(matches!(error, Error::WrongAccount));
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        let error = reject_login(Error::Store, async { panic!("unexpected sign-out") }).await;
        assert!(matches!(error, Error::Store));
    }

    #[tokio::test]
    async fn expiration_ends_the_challenge_immediately() {
        let mut prompts = 0;
        let result = interactive(FakeLogin, &AtomicBool::new(false), None, |_| {
            prompts += 1;
            ready(Some("expired".into()))
        })
        .await;
        assert!(matches!(result, Err(Error::CodeExpired)));
        assert_eq!(prompts, 1);
    }

    struct FakeLogin;

    impl Login for FakeLogin {
        type Token = bool;
        async fn submit(&self, token: Option<bool>, answer: &str) -> Result<Step<bool>> {
            Ok(match (token, answer) {
                (None, "expired" | "invalid") => {
                    return code_failure(grammers_client::InvocationError::Rpc(
                        tl::types::RpcError {
                            error_code: 400,
                            error_message: format!("PHONE_CODE_{}", answer.to_ascii_uppercase()),
                        }
                        .into(),
                    ));
                }
                (None, "code") => Step::Password(false),
                (Some(_), "invalid") => Step::Password(true),
                (Some(true), " padded ") => Step::Done,
                _ => panic!("unexpected authorization step"),
            })
        }
    }

    #[tokio::test]
    async fn password_only_login_never_prompts_for_a_code() {
        let mut attempts = 0;
        let result = interactive(FakeLogin, &AtomicBool::new(false), Some(false), |kind| {
            assert_eq!(kind, Prompt::Password);
            attempts += 1;
            ready(Some("invalid".into()))
        })
        .await;
        assert!(matches!(result, Err(Error::Attempts)));
        assert_eq!(attempts, 3);
        assert!(matches!(
            interactive(FakeLogin, &AtomicBool::new(false), Some(false), |_| ready(
                None
            ))
            .await,
            Err(Error::Cancelled)
        ));
    }

    #[tokio::test]
    async fn code_then_password_retries_and_cancellation() {
        let mut replies = [
            (Prompt::Code, "invalid"),
            (Prompt::Code, "code"),
            (Prompt::Password, "invalid"),
            (Prompt::Password, " padded "),
        ]
        .into_iter();
        interactive(FakeLogin, &AtomicBool::new(false), None, |kind| {
            let (want, answer) = replies.next().unwrap();
            assert_eq!(kind, want);
            ready(Some(answer.into()))
        })
        .await
        .unwrap();
        assert_eq!(replies.len(), 0);
        assert!(matches!(
            interactive(FakeLogin, &AtomicBool::new(false), None, |_| ready(None)).await,
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            interactive(FakeLogin, &AtomicBool::new(false), None, |_| ready(Some(
                "invalid".into()
            )))
            .await,
            Err(Error::Attempts)
        ));
    }

    #[tokio::test]
    async fn reauthorization_refuses_existing_directory_before_prompting() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("account");
        drop(crate::store::open(&dir, true).await.unwrap());
        let attempt = Account::authorize_new(
            &dir,
            Options::new(1),
            "123",
            "synthetic",
            std::future::pending(),
            |_| -> std::future::Ready<Option<String>> {
                panic!("an existing store must never start a login")
            },
        );
        assert!(
            matches!(attempt.await, Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
        );
        crate::store::open(&dir, false).await.unwrap();
    }

    // A route that refuses every connection, so nothing reaches Telegram.
    async fn fresh(dir: &Path) -> (NewStore, Account) {
        let mut options = Options::new(1);
        options.proxy_url = Some("socks5://127.0.0.1:1".into());
        let made = Account::fresh(dir, options, "123", "synthetic").await;
        let made = made.unwrap();
        assert!(dir.join("session.sqlite").exists());
        made
    }

    /// Fails with the given error, or never answers.
    struct Failing(Option<fn() -> Error>);

    impl Login for Failing {
        type Token = bool;
        async fn submit(&self, _: Option<bool>, _: &str) -> Result<Step<bool>> {
            match self.0 {
                Some(error) => Err(error()),
                None => std::future::pending().await,
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_login_that_cannot_be_signed_in_leaves_its_name_free() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("account");
        // Every attempt creates the same folder, so the one before deleted it.
        for (password, answer) in [
            (None, Some("invalid")),
            (None, Some("expired")),
            (None, None),
            (Some(false), Some("invalid")),
            (Some(false), None),
        ] {
            let (store, _account) = fresh(&dir).await;
            let answer = |_| ready(answer.map(str::to_owned));
            let failed = interactive(FakeLogin, &store.pending, password, answer).await;
            assert!(failed.is_err());
        }
        // Ctrl+C at a prompt, also after a correct code.
        for answers in [0, 1] {
            let (store, _account) = fresh(&dir).await;
            let mut left = answers;
            let login = interactive(FakeLogin, &store.pending, None, |_| {
                left -= 1;
                async move {
                    if left < 0 {
                        std::future::pending::<()>().await;
                    }
                    Some("code".into())
                }
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(50), login)
                    .await
                    .is_err()
            );
        }
        let (_store, _account) = fresh(&dir).await;
        drop((_account, _store));
        assert!(!dir.exists());
        // The real login without a network, twice with one name.
        for _ in 0..2 {
            let mut options = Options::new(1);
            options.proxy_url = Some("socks5://127.0.0.1:1".into());
            let no_prompt =
                |_| -> std::future::Ready<Option<String>> { panic!("no code was sent") };
            let never = std::future::pending();
            let error =
                Account::authorize_new(&dir, options, "123", "synthetic", never, no_prompt).await;
            assert!(!matches!(error, Err(Error::File(_)) | Ok(_)));
            assert!(!dir.exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_login_deletes_only_the_files_it_made() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("account");
        let (store, account) = fresh(&dir).await;
        std::fs::create_dir(dir.join("folder")).unwrap();
        std::fs::write(dir.join("folder/foreign"), "kept").unwrap();
        std::fs::write(dir.join("foreign"), "kept").unwrap();
        drop((account, store));
        assert!(dir.join("foreign").exists() && dir.join("folder/foreign").exists());
        assert!(!dir.join("session.sqlite").exists());
        assert!(!dir.join("ta-telegram-sqlx-v1").exists());
    }

    /// A stop that comes first waits until the store is complete.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_while_the_store_is_created_leaves_its_name_free() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("account");
        for _ in 0..2 {
            let mut options = Options::new(1);
            options.proxy_url = Some("socks5://127.0.0.1:1".into());
            let no_prompt =
                |_| -> std::future::Ready<Option<String>> { panic!("no code was sent") };
            let stop = ready(());
            let ended = Account::authorize_new(&dir, options, "123", "synthetic", stop, no_prompt);
            assert!(matches!(ended.await, Err(Error::Cancelled)));
            assert!(!dir.exists());
        }
    }

    #[tokio::test]
    async fn a_failed_login_never_deletes_a_store_that_existed_before() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("account");
        drop(crate::store::open(&dir, true).await.unwrap());
        std::fs::write(dir.join("sentinel"), "kept").unwrap();
        let mut options = Options::new(1);
        options.proxy_url = Some("socks5://127.0.0.1:1".into());
        let no_prompt = |_| -> std::future::Ready<Option<String>> { panic!("no code was sent") };
        let never = std::future::pending();
        let result =
            Account::authorize_new(&dir, options, "123", "synthetic", never, no_prompt).await;
        assert!(dir.join("sentinel").exists(), "deleted");
        assert!(
            matches!(result, Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
        );
        crate::store::open(&dir, false).await.unwrap();
    }

    #[tokio::test]
    async fn a_login_that_telegram_may_have_accepted_keeps_its_store() {
        let root = tempfile::tempdir().unwrap();
        let server = || Error::Rpc {
            code: 500,
            name: "INTERNAL".into(),
            value: None,
        };
        for (name, failure) in [
            ("lost", Some((|| Error::Disconnected) as fn() -> Error)),
            ("server", Some(server)),
            ("interrupted", None),
        ] {
            let dir = root.path().join(name);
            let (store, account) = fresh(&dir).await;
            let login = interactive(Failing(failure), &store.pending, None, |_| {
                ready(Some("code".into()))
            });
            let ended = tokio::time::timeout(Duration::from_millis(50), login).await;
            assert!(!matches!(ended, Ok(Ok(()))));
            account.shutdown_and_close().await.unwrap();
            drop(store);
            crate::store::open(&dir, false).await.unwrap();
        }
        let dir = root.path().join("accepted");
        let (store, account) = fresh(&dir).await;
        interactive(FakeLogin, &store.pending, Some(true), |_| {
            ready(Some(" padded ".into()))
        })
        .await
        .unwrap();
        account.shutdown_and_close().await.unwrap();
        drop(store);
        crate::store::open(&dir, false).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_login_leaves_a_store_that_replaced_its_own() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("account");
        let (store, account) = fresh(&dir).await;
        std::fs::rename(&dir, root.path().join("moved")).unwrap();
        drop(crate::store::open(&dir, true).await.unwrap());
        drop((account, store));
        crate::store::open(&dir, false).await.unwrap();
    }

    /// An account without a connection.
    pub(crate) fn offline() -> Account {
        let pool = SenderPool::new(
            Arc::new(grammers_session::storages::MemorySession::default()),
            1,
        );
        Account {
            client: Client::new(pool.handle.clone()),
            handle: pool.handle,
            runner: None,
            bridge: None,
            looks_up_proxy: false,
            store: None,
            updates: Mutex::new(Some(Inbox::new(pool.updates))),
            needs_baseline: false,
            retry: Retry::ONCE,
            me: tl::types::UserEmpty { id: 0 }.into(),
            rich_pause: Default::default(),
        }
    }

    #[tokio::test]
    async fn listener_slot_is_exclusive_only_after_success() {
        let account = offline();
        assert!(matches!(
            account.listen(&[ChannelState { id: 1, pts: 0 }]).await,
            Err(Error::Invalid("channel state"))
        ));
        drop(account.listen(&[]).await.unwrap());
        assert!(matches!(
            account.listen(&[]).await,
            Err(Error::Invalid("second listener"))
        ));
    }

    /// The names a reply carries stay in this account's own store.
    #[tokio::test]
    async fn a_reply_leaves_its_names_in_the_accounts_own_store() {
        use tl::{Deserializable, Serializable, types as t};
        let root = tempfile::tempdir().unwrap();
        let store = crate::store::open(&root.path().join("account"), true).await;
        let store = Arc::new(store.unwrap());
        let pool = SenderPool::new(store.clone(), 1);
        let account = Account {
            client: Client::new(pool.handle.clone()),
            handle: pool.handle,
            runner: None,
            bridge: None,
            looks_up_proxy: false,
            store: Some(store),
            updates: Mutex::new(None),
            needs_baseline: false,
            retry: Retry::ONCE,
            me: t::UserEmpty { id: 0 }.into(),
            rich_pause: Default::default(),
        };
        let user = |id: i64, first: &str, last: Option<&str>, min| {
            let mut bytes = vec![0; 8];
            bytes.extend(id.to_bytes());
            let mut user = t::User::from_bytes(&bytes).unwrap();
            user.first_name = Some(first.into());
            user.last_name = last.map(str::to_owned);
            user.username = Some(format!("sample{id}"));
            user.min = min;
            tl::enums::User::from(user)
        };
        let forbidden = t::ChannelForbidden {
            broadcast: true,
            megagroup: false,
            id: 7,
            access_hash: 1,
            title: "Closed".into(),
            until_date: None,
            monoforum: false,
        };
        let backup = account.backup();
        let first = [
            user(5, "Sample", Some("Person"), false),
            user(6, " ", None, false),
            user(7, "Partial", None, true),
        ];
        backup.cache(&first, &[forbidden.into()]).await.unwrap();
        // A partial object never replaces the name of a complete one.
        let second = [user(5, "Sample", None, true)];
        backup.cache(&second, &[]).await.unwrap();
        for (id, name) in [
            (5, Some("Sample Person")),
            (6, Some("sample6")),
            (7, None),
            (-1_000_000_000_007, None),
        ] {
            assert_eq!(
                backup.known_name(id).await.unwrap().as_deref(),
                name,
                "{id}"
            );
        }
        let renamed = [user(5, "Renamed", None, false)];
        backup.cache(&renamed, &[]).await.unwrap();
        assert_eq!(backup.known_name(5).await.unwrap().unwrap(), "Renamed");
    }

    #[test]
    fn phone_requires_complete_match() {
        assert!(matches_phone("+1-2", Some("0012")));
        assert!(!matches_phone("12", Some("2")));
        assert!(!matches_phone("12", None));
        assert!(!matches_phone("00", Some("")));
    }

    #[test]
    fn proxy_credentials_must_be_plain() {
        let mut options = Options::new(1);
        for auth in ["", "user:pass@", "user:100%@"] {
            options.proxy_url = Some(format!("socks5://{auth}example.test:1080"));
            assert!(options.params(None).is_ok());
        }
        for auth in ["us%40er:pass", "user:p%40ss"] {
            options.proxy_url = Some(format!("socks5://{auth}@example.test:1080"));
            assert!(matches!(
                options.params(None),
                Err(Error::Invalid("percent-encoded SOCKS5 credentials"))
            ));
        }
    }

    #[test]
    fn configured_proxy_preserves_direct_and_socks5_routes() {
        assert!(Options::new(1).params(None).unwrap().proxy_url.is_none());
        let mut options = Options::new(1);
        options.device_model = "Test desktop".into();
        assert_eq!(options.params(None).unwrap().device_model, "Test desktop");
        for (addr, host) in [
            ("proxy.invalid", "proxy.invalid"),
            ("192.0.2.1", "192.0.2.1"),
            ("2001:db8::1", "[2001:db8::1]"),
        ] {
            let cfg = ta_config::Config::from_map([
                ("TELEGRAM_PROXY_TYPE", " SOCKS5 "),
                ("TELEGRAM_PROXY_ADDR", addr),
                ("TELEGRAM_PROXY_PORT", "1080"),
            ])
            .unwrap();
            let options = Options::new(1)
                .with_proxy(cfg.telegram_proxy.as_ref().unwrap())
                .unwrap();
            assert_eq!(
                options.params(None).unwrap().proxy_url,
                Some(format!("socks5://{host}:1080"))
            );
        }
    }

    #[test]
    fn socks5_keeps_auth_separate_from_the_endpoint() {
        let proxy = |addr: &str| TelegramProxy::Socks5 {
            addr: addr.into(),
            port: 1080,
            rdns: false,
            auth: Some(("synthetic".into(), "example".into())),
        };
        let options = Options::new(1).with_proxy(&proxy("proxy.invalid")).unwrap();
        assert_eq!(
            options.params(None).unwrap().proxy_url.as_deref(),
            Some("socks5://synthetic:example@proxy.invalid:1080")
        );
        for addr in [
            "",
            "proxy.invalid:80",
            "user@proxy.invalid",
            "proxy.invalid/path",
        ] {
            assert!(matches!(
                Options::new(1).with_proxy(&proxy(addr)),
                Err(Error::Invalid(_))
            ));
        }
    }

    #[test]
    fn configured_mtproxy_requires_its_own_route() {
        for prefix in ["01", "DD", "EE"] {
            let key = format!("{prefix}{}", "AB".repeat(15));
            for secret in [key.clone(), format!("DD{key}")] {
                let cfg = ta_config::Config::from_map([
                    ("TELEGRAM_PROXY_TYPE", " MTPROXY "),
                    ("TELEGRAM_PROXY_ADDR", "proxy.invalid"),
                    ("TELEGRAM_PROXY_PORT", "443"),
                    ("TELEGRAM_PROXY_SECRET", &secret),
                    ("TELEGRAM_PROXY_RDNS", "false"),
                ])
                .unwrap();
                let proxy = cfg.telegram_proxy.unwrap();
                assert_eq!(
                    proxy.mtproxy_transport_secret(),
                    Some(format!("dd{}", key.to_ascii_lowercase()))
                );
                let options = Options::new(1).with_proxy(&proxy).unwrap();
                assert!(options.proxy_url.is_none());
                assert!(options.mtproxy.is_some());
                assert!(options.params(None).is_err());
            }
        }
    }

    #[tokio::test]
    async fn a_closed_account_store_folder_can_be_moved_and_deleted() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("staged");
        let account = Account::start(&dir, &Options::new(1), true).await.unwrap();
        account.shutdown_and_close().await.unwrap();
        let moved = root.path().join("published");
        std::fs::rename(&dir, &moved).unwrap();
        // Another holder keeps the store: closing refuses instead of leaving
        // the file open behind a drop, and the last holder closes it.
        let account = Account::start(&moved, &Options::new(1), false)
            .await
            .unwrap();
        let held = account.store.clone();
        assert!(matches!(
            account.shutdown_and_close().await,
            Err(Error::Store)
        ));
        close_last(held).await.unwrap();
        std::fs::remove_dir_all(&moved).unwrap();
    }

    #[tokio::test]
    async fn unsupported_proxy_stops_before_store_creation() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("account");
        for proxy in [
            "mtproxy://proxy.invalid:443?secret=synthetic",
            "socks5://proxy.invalid:1080?secret=synthetic",
            "socks5://proxy.invalid:0",
            "socks5://proxy.invalid",
            "https://proxy.invalid:443",
        ] {
            let mut options = Options::new(1);
            options.proxy_url = Some(proxy.into());
            let result = Account::start(&dir, &options, true).await;
            assert!(matches!(result, Err(Error::Invalid(_))));
            assert!(!dir.exists());
        }
    }

    /// A login that was started and never finished leaves a key without a
    /// login. `auth` refuses that folder and takes a new one, where error 404
    /// still brings a new key.
    #[tokio::test]
    async fn an_unfinished_login_never_keeps_a_new_login_from_a_new_key() {
        use crate::telethon::tests::mock;
        const PHONE: &str = "15550100";
        let root = tempfile::tempdir().unwrap();
        let (port, _) = mock::start([8; 256], mock::Reply::Authorized { phone: PHONE }).await;
        let mut options = Options::new(1);
        options.retry = Retry::quick(1, Duration::from_millis(10));
        let dead = async |dir: &Path| {
            let account = Account::start(dir, &options, true).await.unwrap();
            let store = account.store.as_ref().unwrap();
            let mut dc = home(store);
            dc.ipv4 = std::net::SocketAddrV4::new([127, 0, 0, 1].into(), port);
            dc.auth_key = Some([7; 256]);
            store.set_dc_option(&dc).await.unwrap();
            account
        };
        let dir = root.path().join("unfinished");
        dead(&dir).await.shutdown_and_close().await.unwrap();
        crate::NEW_KEYS.set(vec![[8; 256]; 2]);
        let store = crate::store::resume(&dir, PHONE).await.unwrap();
        let mut account = Account::start_prepared(store, &options).await.unwrap();
        let start = account.verify(PHONE).await;
        assert!(matches!(start, Err(Error::Disconnected)), "{start:?}");
        assert!(crate::NEW_KEYS.take().is_empty());
        account.shutdown_and_close().await.unwrap();
        let again = Account::fresh(&dir, Options::new(1), PHONE, "synthetic").await;
        assert!(
            matches!(again, Err(Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
        );
        let dir = root.path().join("new");
        let account = dead(&dir).await;
        crate::NEW_KEYS.set(vec![[8; 256]]);
        let account = account.finish_login(&dir, PHONE).await.unwrap();
        assert!(crate::NEW_KEYS.take().is_empty());
        account.shutdown_and_close().await.unwrap();
        let account = Account::resume(&dir, options, PHONE).await.unwrap();
        assert!(home(account.store.as_ref().unwrap()).auth_key == Some([8; 256]));
        account.shutdown_and_close().await.unwrap();
    }

    /// Does what grammers does after the transport error 404: it stores a new key
    /// before it uses the connection (`create_connection` in its sender pool).
    struct NotFound {
        store: Arc<Store>,
        /// How many of the next connections meet the error.
        times: std::sync::atomic::AtomicUsize,
        sent: std::sync::atomic::AtomicUsize,
    }

    impl crate::Wire for NotFound {
        fn send(
            &self,
            dc: i32,
            _: Vec<u8>,
        ) -> futures_util::future::BoxFuture<'_, grammers_client::Result<Vec<u8>>> {
            Box::pin(async move {
                let sent = self.sent.fetch_add(1, Ordering::AcqRel);
                if sent < self.times.load(Ordering::Acquire) {
                    let mut dc = self.store.dc_option(dc).unwrap().unwrap();
                    dc.auth_key = Some([100 + sent as u8; 256]);
                    let saved = self.store.set_dc_option(&dc).await;
                    saved.map_err(|e| grammers_client::InvocationError::Session(e.into()))?;
                    panic!("a new key replaced the login");
                }
                Ok(crate::tl::Serializable::to_bytes(&Vec::<
                    crate::tl::enums::User,
                >::new()))
            })
        }
    }

    /// Error 404 once: the next attempt uses the old key. Every time: the read
    /// ends as a lost connection does, after the same number of waits.
    #[tokio::test]
    async fn a_refused_key_is_tried_again_with_the_waits_of_a_lost_connection() {
        const WAIT: std::time::Duration = std::time::Duration::from_millis(40);
        let root = tempfile::tempdir().unwrap();
        for (times, attempts) in [(1, 2), (usize::MAX, 4)] {
            let dir = root.path().join(attempts.to_string());
            let store = logged_in(&dir, 7, "+10000000001").await;
            let before = home(&store).auth_key;
            store.close().await.unwrap();
            let account = Account::start(&dir, &Options::new(1), false).await.unwrap();
            let wire = NotFound {
                store: account.store.clone().unwrap(),
                times: times.into(),
                sent: 0.into(),
            };
            let backup = crate::Backup {
                wire: &wire,
                session: &*account.handle.session,
                retry: Retry::quick(3, WAIT),
                account: Some(&account),
            };
            let start = std::time::Instant::now();
            let read = backup
                .read(&crate::tl::functions::users::GetUsers { id: vec![] })
                .await;
            match read {
                Ok(_) => assert_eq!(times, 1),
                Err(e) => assert!(matches!(e, Error::Disconnected), "{e:?}"),
            }
            assert_eq!(wire.sent.load(Ordering::Acquire), attempts);
            assert!(start.elapsed() >= WAIT * (attempts as u32 - 1));
            assert!(home(&wire.store).auth_key == before);
            drop(wire);
            account.shutdown_and_close().await.unwrap();
            let store = crate::store::open(&dir, false).await.unwrap();
            assert!(home(&store).auth_key == before);
            store.close().await.unwrap();
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Runs once a first-start import's trial client has shut down.
    pub(crate) static AFTER_TRIAL: std::cell::Cell<Option<fn()>> =
        const { std::cell::Cell::new(None) };
}
