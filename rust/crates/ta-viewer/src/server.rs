use crate::{ViewerConfig, router};
use std::{process::ExitCode, time::Duration};
use ta_db::{optional_viewer_startup, viewer_startup};
use tokio::{net::TcpListener, runtime::Runtime, sync::oneshot};

pub fn serve() -> ExitCode {
    ta_db::viewer_log::install();
    // CatchPanicLayer protects the response, but the default hook prints the payload first.
    std::panic::set_hook(Box::new(|_| ta_db::viewer_log::error("Viewer panicked")));
    let Ok(runtime) = Runtime::new() else {
        ta_db::viewer_log::error("Cannot start viewer runtime");
        return ExitCode::FAILURE;
    };
    let result = runtime.block_on(run());
    // Dropping the runtime can otherwise wait indefinitely for blocking file work.
    runtime.shutdown_timeout(Duration::from_millis(500));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            ta_db::viewer_log::error(message);
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let (listener, app, stopping) = tokio::select! {
        biased;
        result = &mut shutdown => return result.map_err(str::to_owned),
        result = start() => result?,
    };
    let address = listener
        .local_addr()
        .map_err(|_| "Cannot determine viewer address")?;
    ta_db::viewer_log::info(format_args!("Viewer listening on {address}"));
    let (stop, stopped) = oneshot::channel::<()>();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = stopped.await;
    })
    .into_future();
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => return result.map_err(|_| "Viewer server failed".to_owned()),
        result = shutdown => result.map_err(str::to_owned)?,
    }
    let _ = stop.send(());
    // Both parity drivers allow five seconds, including runtime teardown.
    match tokio::time::timeout(Duration::from_secs(3), server).await {
        Ok(result) => result.map_err(|_| "Viewer server failed".to_owned())?,
        Err(_) => {
            ta_db::viewer_log::warn("Viewer shutdown timed out while draining requests");
        }
    }
    // A download that is still open does not make the stop unclean. If its
    // request changes a sign-in or push table after the record, the next start
    // sees that the digest no longer matches and clears the subscriptions.
    stopping.finish().await;
    Ok(())
}

/// What a clean stop does once the requests have drained or their time is up.
/// Anything here that does not finish in time leaves no record, so the next start clears the
/// stored push subscriptions.
struct Stopping {
    db: ta_db::Database,
    delivery: ta_viewer_events::Delivery,
}

impl Stopping {
    async fn finish(self) {
        const NOT_RECORDED: &str =
            "Clean stop not recorded: stored push subscriptions will be cleared at the next start";
        if !self.delivery.stop(Duration::from_millis(500)).await {
            ta_db::viewer_log::warn(NOT_RECORDED);
            return;
        }
        let record = ta_viewer_events::clean_stop::record(&self.db);
        if !matches!(
            tokio::time::timeout(Duration::from_millis(500), record).await,
            Ok(Ok(()))
        ) {
            ta_db::viewer_log::warn(NOT_RECORDED);
        }
    }
}

#[cfg(unix)]
async fn shutdown_signal() -> Result<(), &'static str> {
    use tokio::signal::unix::{SignalKind, signal};

    const ERROR: &str = "Cannot listen for viewer shutdown";
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| ERROR)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|_| ERROR)?;
    tokio::select! {
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(windows)]
async fn shutdown_signal() -> Result<(), &'static str> {
    use tokio::signal::windows;

    const ERROR: &str = "Cannot listen for viewer shutdown";
    let mut ctrl_c = windows::ctrl_c().map_err(|_| ERROR)?;
    let mut ctrl_break = windows::ctrl_break().map_err(|_| ERROR)?;
    let mut ctrl_close = windows::ctrl_close().map_err(|_| ERROR)?;
    let mut ctrl_logoff = windows::ctrl_logoff().map_err(|_| ERROR)?;
    let mut ctrl_shutdown = windows::ctrl_shutdown().map_err(|_| ERROR)?;
    tokio::select! {
        _ = ctrl_c.recv() => Ok(()),
        _ = ctrl_break.recv() => Ok(()),
        _ = ctrl_close.recv() => Ok(()),
        _ = ctrl_logoff.recv() => Ok(()),
        _ = ctrl_shutdown.recv() => Ok(()),
    }
}

#[cfg(all(not(unix), not(windows)))]
async fn shutdown_signal() -> Result<(), &'static str> {
    tokio::signal::ctrl_c()
        .await
        .map_err(|_| "Cannot listen for viewer shutdown")
}

/// The data that may wait unsent in one connection. Without this limit Linux
/// grows the buffer to several megabytes and asks for more only when a large
/// part of it is gone. A slow client then seems to take nothing for longer
/// than an export waits.
#[cfg(target_os = "linux")]
const UNSENT: u32 = 128 * 1024;

async fn listen(host: &str, port: u16) -> Result<TcpListener, String> {
    let listener = TcpListener::bind((host, port))
        .await
        .map_err(|e| format!("Cannot bind viewer address {host}:{port}: {e}"))?;
    // Every accepted connection takes the option over from the listener.
    #[cfg(target_os = "linux")]
    if let Err(error) = socket2::SockRef::from(&listener).set_tcp_notsent_lowat(UNSENT) {
        ta_db::viewer_log::warn(format_args!(
            "Could not limit the unsent data of a connection ({error}). \
             A chat export to a slow client can end early."
        ));
    }
    Ok(listener)
}

async fn start() -> Result<(TcpListener, axum::Router, Stopping), String> {
    ta_config::environment::load().map_err(|_| "Invalid archive settings")?;
    let host = ta_config::environment::var("VIEWER_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    // An empty or blank VIEWER_PORT means not set, as through archive-tg.
    let port = ta_config::environment::var("VIEWER_PORT").unwrap_or_default();
    let port: u16 = match port.trim() {
        "" => 8000,
        port => port.parse().map_err(|_| "Invalid VIEWER_PORT")?,
    };
    let mut config = ViewerConfig::from_env()?;
    let settings = ta_config::Config::viewer_from_env().map_err(|_| "Invalid archive settings")?;
    let db = viewer_startup("Cannot open archive database", || {
        ta_db::Database::viewer_from_config(&settings)
    })
    .await?;
    viewer_startup("Cannot prepare archive schema", || db.initialize_viewer()).await?;
    viewer_startup("Could not protect viewer sessions", || {
        ta_viewer_access::protect_sessions(&db)
    })
    .await?;
    crate::check_background(&config);
    let display: Vec<i64> = settings.viewer.display_chat_ids.iter().copied().collect();
    crate::check_display_ids(&db, &display).await;
    if let Some(matched) =
        optional_viewer_startup("Could not check the backup database identity", || {
            db.backup_database_matches(&settings.backup_path)
        })
        .await?
    {
        match matched {
            Some(true) => (),
            Some(false) => ta_db::viewer_log::warn(
                "Viewer and backup database locations or revisions differ. Check DATABASE_URL, DB_TYPE and the archive mount.",
            ),
            None => ta_db::viewer_log::warn(
                "The backup database location could not be verified. Check the viewer and backup select the same archive.",
            ),
        }
    }
    // Resolve router settings and bind before consuming the clean-stop record.
    // Nothing is served until the check has committed.
    let transcripts = ta_viewer_transcripts::router(db.clone())?;
    let transcript_callback = ta_viewer_transcripts::public_router(db.clone())?;
    let listener = listen(host.trim(), port).await?;
    start_statistics(&db, &settings).await?;
    let prepared = ta_viewer_events::prepare(db.clone()).await?;
    // Committed before push delivery starts and before any request is answered.
    let cleared = viewer_startup("Could not check push subscriptions", || {
        ta_viewer_events::clean_stop::settle(&db)
    })
    .await?;
    if cleared > 0 {
        ta_db::viewer_log::info(format_args!(
            "Cleared {cleared} stored push subscriptions at start. \
             Browsers subscribe again when the app is opened."
        ));
    }
    config.database = Some(match &db {
        ta_db::Database::Sqlite(pool) => crate::DatabaseProbe::Sqlite(pool.clone()),
        ta_db::Database::Postgres(pool) => crate::DatabaseProbe::Postgres(pool.clone()),
    });
    let (events, internal, push, updates, delivery) =
        ta_viewer_events::split_routes(prepared, &settings.database_path);
    let (changes, mut incoming) =
        tokio::sync::broadcast::channel::<ta_viewer_transcripts::TranscriptChange>(128);
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match incoming.recv().await {
                Ok(row) => {
                    if updates
                        .transcript(
                            row.account_id,
                            row.chat_id,
                            row.message_id,
                            row.transcript_id,
                            &row.status,
                        )
                        .await
                        .is_err()
                    {
                        ta_db::viewer_log::warn("Transcript update unavailable");
                    }
                }
                Err(RecvError::Lagged(_)) => ta_db::viewer_log::warn("Missed transcript updates"),
                Err(RecvError::Closed) => return,
            }
        }
    });
    let protected = ta_viewer_chats::router(db.clone())
        .merge(ta_viewer_messages::router(db.clone()))
        .merge(ta_viewer_admin::management_routes(db.clone()))
        .merge(ta_viewer_search::configured_router(db.clone(), &settings))
        .merge(ta_viewer_export::router(db.clone()))
        .merge(
            ta_viewer_stats::router(db.clone())
                .layer(axum::Extension(ta_viewer_stats::PushEnabled(push))),
        )
        .merge(transcripts)
        .merge(events)
        .merge(ta_viewer_media::router(db.clone()));
    let app = router(
        config,
        ta_viewer_access::router(db.clone(), protected)
            .merge(internal)
            .merge(transcript_callback.layer(axum::Extension(changes))),
    );
    Ok((listener, app, Stopping { db, delivery }))
}

async fn start_statistics(
    db: &ta_db::Database,
    settings: &ta_config::Config,
) -> Result<(), String> {
    optional_viewer_startup("Initial statistics unavailable", || {
        ta_viewer_stats::initialize(db, settings.backup_path.clone())
    })
    .await?;
    tokio::spawn(ta_viewer_stats::daily(
        db.clone(),
        settings.backup_path.clone(),
        settings.viewer.clone(),
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn accepted_connections_limit_their_unsent_data() {
        let listener = listen("127.0.0.1", 0).await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap());
        let (client, accepted) = tokio::join!(client, listener.accept());
        let (_client, (accepted, _)) = (client.unwrap(), accepted.unwrap());
        let limit = socket2::SockRef::from(&accepted).tcp_notsent_lowat();
        assert_eq!(limit.unwrap(), UNSENT);
    }

    /// The body ends early, as an export does, when one piece waits too long.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_slow_client_that_keeps_reading_never_seems_to_stand_still() {
        use axum::body::{Body, Bytes};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const PIECE: usize = 8 * 1024;
        const SIZE: usize = 640 * PIECE;
        async fn download() -> Body {
            let (sender, mut pieces) = tokio::sync::mpsc::channel(2);
            tokio::spawn(async move {
                for _ in 0..SIZE / PIECE {
                    let piece = Bytes::from_static(&[0; PIECE]);
                    if sender
                        .send_timeout(piece, Duration::from_secs(2))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
            Body::from_stream(async_stream::stream! {
                while let Some(piece) = pieces.recv().await {
                    yield Ok::<_, std::io::Error>(piece);
                }
            })
        }

        let listener = listen("127.0.0.1", 0).await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/", axum::routing::get(download));
        let server = tokio::spawn(axum::serve(listener, app).into_future());
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(128 * 1024).unwrap();
        let mut client = socket.connect(address).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: viewer.invalid\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        // 400 kB each second.
        let (mut taken, mut part) = (0, vec![0; 40_000]);
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            tick.tick().await;
            match client.read(&mut part).await.unwrap() {
                0 => break,
                n => taken += n,
            }
        }
        assert!(taken > SIZE, "the client got {taken} of {SIZE} bytes");
        server.abort();
    }

    #[test]
    fn daily_statistics_refresh_at_the_configured_local_hour() {
        for delay in [Duration::ZERO, Duration::from_millis(250)] {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .build()
                .unwrap()
                .block_on(check_daily_refresh(delay));
        }
    }

    async fn check_daily_refresh(delay: Duration) {
        let dir = tempfile::tempdir().unwrap();
        let settings = ta_config::Config::from_map([
            ("BACKUP_PATH", dir.path().to_str().unwrap()),
            ("VIEWER_TIMEZONE", "Europe/Madrid"),
            ("STATS_CALCULATION_HOUR", "7"),
        ])
        .unwrap();
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let ta_db::Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let _before = ta_clock::fix("2026-07-01T04:59:00Z".parse().unwrap());
        start_statistics(&db, &settings).await.unwrap();
        sqlx::query(
            "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
             VALUES (1,41,'a','private',0)",
        )
        .execute(pool)
        .await
        .unwrap();
        let chats = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT json_extract(value,'$.chats') FROM metadata WHERE key='cached_stats'",
            )
            .fetch_one(pool)
            .await
            .unwrap()
        };
        tokio::time::pause();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::time::resume();
        assert_eq!(chats().await, 0);
        // The refresh is the next write on the in-memory pool's only connection.
        let committed = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = committed.clone();
        let mut conn = pool.acquire().await.unwrap();
        conn.lock_handle().await.unwrap().set_commit_hook(move || {
            signal.notify_one();
            true
        });
        drop(conn);

        // Queue the directory walk behind another job while SQLite can still serve reads.
        let busy = tokio::task::spawn_blocking(move || std::thread::sleep(delay));
        let _at = ta_clock::fix("2026-07-01T05:00:00Z".parse().unwrap());
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(5), async {
            committed.notified().await;
            assert_eq!(chats().await, 1);
        })
        .await
        .expect("daily statistics did not commit at the configured hour");
        busy.await.unwrap();
    }
}
