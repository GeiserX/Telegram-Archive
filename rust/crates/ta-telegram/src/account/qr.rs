//! Fresh-device side of https://core.telegram.org/api/qr-login.
//! The owner approves the scan in Telegram on their other device.
use super::{
    Account, Inbox, Options, PasswordToken, PhoneLogin, Prompt, interactive, settle, until,
};
use crate::{Backup, Error, Result, tl};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use grammers_session::updates::UpdatesLike;
use std::{
    io::{self, IsTerminal},
    path::Path,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tl::{
    Deserializable, Serializable,
    enums::{
        Update, Updates,
        auth::{Authorization, LoginToken},
    },
    functions::auth::{ExportLoginToken, ImportLoginToken},
};
use tokio::time::{Instant, timeout, timeout_at};
use zeroize::{Zeroize, Zeroizing};

const MAX_CODES: usize = 10;
const MAX_WAIT: Duration = Duration::from_secs(35);

impl Account {
    /// Explicit interactive login only. Requires a new directory and a terminal
    /// on both stdin and stdout. Use the owner's configured phone for verification.
    ///
    /// Draw the borrowed URI as a QR code immediately on the private terminal.
    /// Never log, copy, persist or print the URI. Replace the previous code on
    /// refresh. Return false to cancel. The only prompt is a hidden 2FA password.
    pub async fn authorize_new_qr<F: Future<Output = Option<String>>>(
        dir: &Path,
        options: Options,
        phone: &str,
        api_hash: &str,
        stop: impl Future<Output = ()>,
        show_qr: impl FnMut(&str) -> bool,
        prompt: impl FnMut(Prompt) -> F,
    ) -> Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(Error::Invalid("terminal for interactive QR login"));
        }
        let (store, account) = Self::fresh(dir, options, phone, api_hash).await?;
        let login = async {
            // Borrow the pre-existing receiver so even a scan during rendering is
            // observed. Leave the receiver in place for Account::listen.
            let finish = {
                let mut slot = account.updates.lock().await;
                scan(
                    account.backup(),
                    account.handle.api_id,
                    api_hash,
                    slot.as_mut().ok_or(Error::Stopped)?,
                    show_qr,
                    &store.pending,
                )
                .await?
            };
            if let Finish::Password = finish {
                let info: tl::types::account::Password = timeout(
                    Duration::from_secs(60),
                    account
                        .client
                        .invoke(&tl::functions::account::GetPassword {}),
                )
                .await
                .map_err(|_| Error::Disconnected)?
                .map_err(Error::from)?
                .into();
                if matches!(
                    info.current_algo,
                    None | Some(tl::enums::PasswordKdfAlgo::Unknown)
                ) || info.srp_id.is_none()
                    || info.srp_b.is_none()
                {
                    return Err(Error::Protocol);
                }
                interactive(
                    PhoneLogin {
                        client: &account.client,
                        phone,
                        hash: zeroize::Zeroizing::new(String::new()),
                    },
                    &store.pending,
                    Some(PasswordToken::new(info)),
                    prompt,
                )
                .await?;
            }
            account.finish_login(dir, phone).await
        };
        until(stop, login).await
    }
}

enum Finish {
    Authorized,
    Password,
}

// Login RPCs must not enter the read retry loop. Detect the password challenge
// before the general error conversion turns a 401 into Unauthorized.
async fn exchange(backup: Backup<'_>, body: Vec<u8>) -> Result<Option<LoginToken>> {
    let dc = backup.session.home_dc_id().map_err(|_| Error::Store)?;
    match timeout(Duration::from_secs(60), backup.wire.send(dc, body)).await {
        Ok(Ok(bytes)) => LoginToken::from_bytes(&Zeroizing::new(bytes))
            .map(Some)
            .map_err(|_| Error::Protocol),
        Ok(Err(e)) if e.is("SESSION_PASSWORD_NEEDED") => Ok(None),
        Ok(Err(e)) => Err(backup.login_error(e)),
        Err(_) => Err(Error::Disconnected),
    }
}

async fn scan(
    backup: Backup<'_>,
    api_id: i32,
    api_hash: &str,
    updates: &mut Inbox,
    mut show_qr: impl FnMut(&str) -> bool,
    pending: &AtomicBool,
) -> Result<Finish> {
    let mut export = ExportLoginToken {
        api_id,
        api_hash: api_hash.into(),
        except_ids: vec![],
    };
    let request = Zeroizing::new(export.to_bytes());
    export.api_hash.zeroize();

    let open = |reply: &_| matches!(reply, None | Some(LoginToken::Token(_)));
    // One final export after the last wait catches approval at the expiry boundary.
    let mut shown = false;
    for attempt in 0..=MAX_CODES {
        let reply = exchange(backup, request.to_vec()).await;
        // Once a code was shown, a failed export does not tell whether the owner
        // approved it, whatever the error is.
        let mut reply = if shown && reply.is_err() {
            reply?
        } else {
            settle(pending, reply, open)?
        };
        if let Some(LoginToken::Token(code)) = reply {
            let token = Zeroizing::new(code.token);
            if attempt == MAX_CODES {
                return Err(Error::QrExpired);
            }
            if token.is_empty() || code.expires <= 0 {
                return Err(Error::Protocol);
            }
            let expires = UNIX_EPOCH + Duration::from_secs(code.expires as u64);
            let Ok(remaining) = expires.duration_since(SystemTime::now()) else {
                continue;
            };
            let deadline = Instant::now() + remaining.min(MAX_WAIT);
            let mut uri = Zeroizing::new(String::from("tg://login?token="));
            URL_SAFE_NO_PAD.encode_string(&*token, &mut uri);
            if !show_qr(&uri) {
                return Err(Error::Cancelled);
            }
            shown = true;
            // The owner can approve this code from now on.
            pending.store(true, Relaxed);
            drop(uri);
            drop(token);
            if let Ok(result) = timeout_at(deadline, wait_for_scan(updates)).await {
                result?;
            }
            continue;
        }
        // A fresh, unscanned client cannot already be signed in.
        if !shown {
            pending.store(true, Relaxed);
            return Err(Error::Protocol);
        }
        if let Some(LoginToken::MigrateTo(migration)) = reply {
            reply = settle(pending, migrate(backup, migration).await, open)?;
        }
        return match reply {
            None => Ok(Finish::Password),
            Some(LoginToken::Success(success)) => match success.authorization {
                Authorization::Authorization(_) => Ok(Finish::Authorized),
                Authorization::SignUpRequired(_) => Err(Error::SignUp),
            },
            _ => Err(Error::Protocol),
        };
    }
    Err(Error::QrExpired)
}

async fn migrate(
    backup: Backup<'_>,
    migration: tl::types::auth::LoginTokenMigrateTo,
) -> Result<Option<LoginToken>> {
    let session = backup.session;
    let old = session.home_dc_id().map_err(|_| Error::Store)?;
    let dc = migration.dc_id;
    if migration.token.is_empty()
        || dc == old
        || session.dc_option(dc).map_err(|_| Error::Store)?.is_none()
    {
        return Err(Error::Protocol);
    }
    // Switch the home DC before import so 2FA, verification and future
    // calls all use the same DC. Only this exchange's redirect is valid.
    if let Some(account) = backup.account {
        account.handle.disconnect_from_dc(old);
    }
    session.set_home_dc_id(dc).await.map_err(|_| Error::Store)?;
    let mut import = ImportLoginToken {
        token: migration.token,
    };
    let body = import.to_bytes();
    import.token.zeroize();
    exchange(backup, body).await
}

async fn wait_for_scan(updates: &mut Inbox) -> Result<()> {
    while let Some(batch) = updates.receive().await {
        let scanned = match &batch {
            UpdatesLike::Updates(Updates::UpdateShort(u)) => matches!(u.update, Update::LoginToken),
            UpdatesLike::Updates(Updates::Combined(u)) => u.updates.contains(&Update::LoginToken),
            UpdatesLike::Updates(Updates::Updates(u)) => u.updates.contains(&Update::LoginToken),
            UpdatesLike::ConnectionClosed => return Err(Error::Disconnected),
            _ => false,
        };
        updates.retain_early(batch);
        if scanned {
            return Ok(());
        }
    }
    Err(Error::Stopped)
}

#[cfg(test)]
mod tests;
