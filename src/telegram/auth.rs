//! Interactive Telegram authentication.
//!
//! One session file per configured account. `--qr` is rejected with a clear
//! message because grammers 0.12 does not expose Telegram's QR login methods;
//! the code-based flow is the supported path.

use std::io::{BufRead, Write};

use grammers_client::{Client, SignInError};

use crate::config::{AccountConfig, Config};
use crate::db::Database;
use crate::error::{Error, Result};
use crate::telegram::connection::{self, TelegramConnection};
use crate::telegram::store;

fn effective_phone(cfg: &Config, account: &AccountConfig) -> Option<String> {
    account
        .phone
        .clone()
        .or_else(|| cfg.phone.clone())
        .filter(|value| !value.trim().is_empty())
}

fn effective_api_hash(cfg: &Config, account: &AccountConfig) -> Option<String> {
    account
        .api_hash
        .clone()
        .or_else(|| cfg.api_hash.clone())
        .filter(|value| !value.trim().is_empty())
}

fn validate_account(cfg: &Config, account: &AccountConfig) -> Result<()> {
    if account.api_id.or(cfg.api_id).is_none() {
        return Err(Error::Config(
            "TELEGRAM_API_ID is required for Telegram operations".into(),
        ));
    }
    if effective_api_hash(cfg, account).is_none() {
        return Err(Error::Config(
            "TELEGRAM_API_HASH is required for Telegram operations".into(),
        ));
    }
    if effective_phone(cfg, account).is_none() {
        return Err(Error::Config(
            "TELEGRAM_PHONE is required for Telegram operations".into(),
        ));
    }
    Ok(())
}

async fn prompt(label: &str) -> Result<String> {
    let label = label.to_string();
    let line = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        print!("{label}");
        std::io::stdout().flush()?;
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let mut line = String::new();
        reader.read_line(&mut line)?;
        Ok(line)
    })
    .await
    .map_err(|error| Error::Other(anyhow::anyhow!("reading stdin: {error}")))?
    .map_err(Error::Io)?;
    Ok(line)
}

/// Resolve/create the accounts row for a logged-in identity. A database outage
/// is reported but does not undo a successful Telegram login.
async fn remember_account(cfg: &Config, account: &AccountConfig, client: &Client) -> Result<()> {
    let me = match client.get_me().await {
        Ok(user) => user,
        Err(error) => {
            tracing::warn!("Could not read the logged-in identity: {error}");
            return Ok(());
        }
    };
    let telegram_user_id = me.id().bare_id_unchecked();
    let db = match Database::connect().await {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!("Could not open the archive database after login: {error}");
            return Ok(());
        }
    };
    if let Err(error) = db.init_schema().await {
        tracing::warn!("Could not initialize the archive schema: {error}");
        return Ok(());
    }
    match store::ensure_account(&db, telegram_user_id, account.index, &account.label).await {
        Ok(row) => tracing::info!("Authenticated account maps to archive account row {row}"),
        Err(error) => tracing::warn!("Could not record the authenticated account: {error}"),
    }
    let _ = cfg;
    Ok(())
}

/// Complete a password-protected login, retrying a mistyped password a few
/// times before surfacing the error.
async fn complete_password(
    client: &Client,
    token: grammers_client::client::PasswordToken,
    hint: Option<&str>,
) -> Result<()> {
    let hint = hint.unwrap_or("none");
    let mut token = token;
    for attempt in 0..3 {
        let password = prompt(&format!(
            "Two-factor authentication is enabled (hint: {hint}).\nEnter your 2FA password (input is echoed): "
        ))
        .await?;
        match client.check_password(token, password.trim()).await {
            Ok(_) => {
                tracing::info!("Authentication successful with 2FA");
                return Ok(());
            }
            Err(SignInError::InvalidPassword(new_token)) => {
                token = new_token;
                if attempt == 2 {
                    return Err(Error::Telegram("invalid 2FA password".into()));
                }
                tracing::warn!("Invalid 2FA password, try again");
            }
            Err(SignInError::PasswordRequired(_)) => {
                return Err(Error::Telegram(
                    "Telegram requested the 2FA password again; run auth again".into(),
                ));
            }
            Err(SignInError::SignUpRequired) => {
                return Err(Error::Telegram(
                    "this phone number has no Telegram account; sign up in an official app first"
                        .into(),
                ));
            }
            Err(SignInError::InvalidCode) => {
                return Err(Error::Telegram("Telegram rejected the login code".into()));
            }
            Err(SignInError::Other(error)) => {
                return Err(Error::Telegram(format!("2FA login failed: {error}")));
            }
        }
    }
    Err(Error::Telegram("invalid 2FA password".into()))
}

async fn authorize_account(cfg: &Config, account: &AccountConfig, qr: bool) -> Result<()> {
    validate_account(cfg, account)?;

    // Import an existing Telethon `.session` before opening the client so an
    // operator moving from the Python build keeps their login. The Telethon
    // file is read-only; a failure just falls back to a fresh login.
    let json_path = connection::prepare_json_session(account).await?;
    tracing::info!(
        "Telethon session: {} (read-only; grammers session {} )",
        connection::session_file(&account.session_path).display(),
        json_path.display()
    );

    let connection = TelegramConnection::open(cfg, account, false).await?;
    let client = connection.client.clone();

    if connection.is_authorized().await? {
        tracing::info!("Already authorized!");
        remember_account(cfg, account, &client).await?;
        connection.close().await;
        return Ok(());
    }

    if qr {
        connection.close().await;
        return Err(Error::Config(
            "--qr is not available in this build: grammers 0.12 has no Telegram QR-login API. \
             Run `telegram-archive auth` without --qr and enter the code sent to the Telegram app."
                .into(),
        ));
    }

    let phone = effective_phone(cfg, account).ok_or_else(|| {
        Error::Config("TELEGRAM_PHONE is required for Telegram operations".into())
    })?;
    let api_hash = effective_api_hash(cfg, account).ok_or_else(|| {
        Error::Config("TELEGRAM_API_HASH is required for Telegram operations".into())
    })?;

    tracing::info!("Not authorized yet. Requesting a login code...");
    let token = client
        .request_login_code(&phone, &api_hash)
        .await
        .map_err(|error| Error::Telegram(format!("requesting login code: {error}")))?;

    println!("A verification code was sent through Telegram.");
    println!("Enter the code from the Telegram app (or `qr` to stop and use the app).");

    let mut signed_in = false;
    for attempt in 0..3 {
        let code = prompt("Enter verification code: ").await?;
        let code = code.trim();
        if code.eq_ignore_ascii_case("qr") {
            connection.close().await;
            return Err(Error::Config(
                "QR login is not available in this build; enter the numeric code instead".into(),
            ));
        }
        if code.is_empty() {
            continue;
        }
        match client.sign_in(&token, code).await {
            Ok(_) => {
                signed_in = true;
                break;
            }
            Err(SignInError::PasswordRequired(password_token)) => {
                let hint = password_token.hint().map(str::to_string);
                complete_password(&client, password_token, hint.as_deref()).await?;
                signed_in = true;
                break;
            }
            Err(SignInError::InvalidCode) => {
                if attempt == 2 {
                    connection.close().await;
                    return Err(Error::Telegram(
                        "Telegram rejected the login code three times".into(),
                    ));
                }
                tracing::warn!("Invalid login code, try again");
            }
            Err(SignInError::SignUpRequired) => {
                connection.close().await;
                return Err(Error::Telegram(
                    "this phone number has no Telegram account; sign up in an official app first"
                        .into(),
                ));
            }
            Err(SignInError::InvalidPassword(_)) => {
                connection.close().await;
                return Err(Error::Telegram("2FA password rejected".into()));
            }
            Err(SignInError::Other(error)) => {
                connection.close().await;
                return Err(Error::Telegram(format!("sign in failed: {error}")));
            }
        }
    }

    if !signed_in {
        connection.close().await;
        return Err(Error::Telegram("could not complete Telegram login".into()));
    }

    tracing::info!("Authentication successful!");
    remember_account(cfg, account, &client).await?;
    connection.close().await;
    Ok(())
}

/// Interactive login for every configured account. A failure on one account
/// does not stop the remaining accounts when several are configured.
pub async fn run(cfg: Config, qr: bool) -> Result<()> {
    let accounts = cfg.active_accounts().to_vec();
    if accounts.is_empty() {
        return Err(Error::Config("no Telegram accounts are configured".into()));
    }

    let mut failures = 0usize;
    for account in &accounts {
        tracing::info!("Authenticating account {}...", account.index);
        match authorize_account(&cfg, account, qr).await {
            Ok(()) => {}
            Err(error) => {
                failures += 1;
                tracing::error!("account {} authentication failed: {error}", account.index);
            }
        }
    }

    if failures == accounts.len() {
        return Err(Error::Telegram(
            "no configured account could be authenticated".into(),
        ));
    }
    if failures > 0 {
        tracing::warn!(
            "{failures} of {} accounts failed to authenticate",
            accounts.len()
        );
    }
    Ok(())
}
