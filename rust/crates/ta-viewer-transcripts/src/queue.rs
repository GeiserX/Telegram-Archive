use crate::{
    Error, Result, Viewer,
    db::{self, Media},
    record::Record,
};
use axum::{
    extract::{ConnectInfo, Request},
    http::StatusCode,
};
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    time::{Duration, Instant},
};
use ta_scope::Principal;
use ta_transcription::is_transcribable;

pub use ta_scope::VerifiedSession;

#[derive(PartialEq, Eq, Hash)]
pub(crate) enum Client {
    Address(String),
    User(String),
    Session(String),
}

impl Client {
    pub fn resolve(request: &Request, user: &Principal, trust_proxy: bool) -> Self {
        if user.username == "anonymous" && user.role == "viewer" {
            let header = |name: &str| request.headers().get(name)?.to_str().ok();
            if trust_proxy
                && let Some(ip) = header("x-forwarded-for")
                    .and_then(|s| s.split(',').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| header("x-real-ip").filter(|s| !s.is_empty()))
            {
                return Self::Address(ip.to_owned());
            }
            let ip = request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|addr| addr.0.ip().to_string())
                .unwrap_or_else(|| "unknown".into());
            return Self::Address(ip);
        }
        if let Some(session) = request.extensions().get::<VerifiedSession>()
            && session.username == user.username
            && !session.id.is_empty()
        {
            return Self::Session(session.id.clone());
        }
        Self::User(user.username.clone())
    }
}

const WINDOW: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(crate) struct Presses {
    clients: HashMap<Client, VecDeque<Instant>>,
    last_sweep: Option<Instant>,
}

impl Presses {
    fn check(&mut self, client: &Client, limit: usize, now: Instant) -> Result<()> {
        if self
            .last_sweep
            .is_none_or(|t| now.duration_since(t) >= WINDOW)
        {
            self.clients.retain(|_, times| {
                times
                    .back()
                    .is_some_and(|&t| now.duration_since(t) < WINDOW)
            });
            self.last_sweep = Some(now);
        }
        if let Some(times) = self.clients.get_mut(client) {
            while times
                .front()
                .is_some_and(|&t| now.duration_since(t) >= WINDOW)
            {
                times.pop_front();
            }
            if times.len() >= limit {
                let seconds = WINDOW.as_secs() - now.duration_since(times[0]).as_secs();
                let minutes = seconds.div_ceil(60);
                let unit = if minutes == 1 { "minute" } else { "minutes" };
                return Err(Error::with_retry(
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("Too many transcript requests. Try again in {minutes} {unit}."),
                    Some(seconds),
                ));
            }
        }
        Ok(())
    }
}

impl Viewer {
    pub(crate) async fn ask(
        &self,
        media: &Media,
        user: &Principal,
        client: Client,
    ) -> Result<Record> {
        if !is_transcribable(
            media.kind.as_deref().unwrap_or_default(),
            media.mime_type.as_deref(),
        ) {
            return Err(Error::new(
                StatusCode::CONFLICT,
                "Only voice, audio and video can be transcribed",
            ));
        }
        if media.downloaded == 0 {
            return Err(Error::new(StatusCode::CONFLICT, "Not downloaded yet"));
        }
        let force = !matches!(client, Client::Address(_));
        // Cover the open-row read as well as count + insert, so simultaneous
        // presses on one file share one row and consume only one press.
        let mut presses = self.asks.lock().await;
        if let Some(row) = db::newest(&self.db, media).await?
            && (matches!(row.status.as_str(), "queued" | "running")
                || !force && matches!(row.status.as_str(), "done" | "skipped"))
        {
            return Ok(row);
        }
        if user.role != "master" {
            let now = Instant::now();
            let limit = self.settings.rate_limit;
            if limit > 0 {
                presses.check(&client, limit, now)?;
            }
            let cap = self.settings.max_open;
            if cap > 0 && db::waiting(&self.db).await? >= cap {
                return Err(Error::with_retry(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Many transcripts are waiting to be sent. Try again later.".into(),
                    Some(900),
                ));
            }
            if limit > 0 {
                presses.clients.entry(client).or_default().push_back(now);
            }
        }
        db::enqueue(&self.db, media, force).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_and_minutes_round_up_until_the_exact_window_boundary() {
        let mut presses = Presses::default();
        let start = Instant::now();
        let client = Client::User("reader".into());
        presses
            .clients
            .insert(Client::User("reader".into()), VecDeque::from([start]));
        for (elapsed, wait, phrase) in [(299_999, 301, "6 minutes."), (599_999, 1, "1 minute.")] {
            let error = presses
                .check(&client, 1, start + Duration::from_millis(elapsed))
                .unwrap_err();
            assert_eq!(error.retry_after, Some(wait));
            assert!(error.detail.ends_with(phrase));
        }
        presses.check(&client, 1, start + WINDOW).unwrap();
    }
}
