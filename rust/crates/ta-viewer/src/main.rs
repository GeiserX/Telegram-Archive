use std::{process::ExitCode, time::Duration};
use ta_viewer::{ViewerConfig, router};
use tokio::{net::TcpListener, runtime::Runtime, sync::oneshot};

fn main() -> ExitCode {
    // CatchPanicLayer protects the response, but the default hook prints the payload first.
    std::panic::set_hook(Box::new(|_| eprintln!("Viewer panicked")));
    if std::env::args_os().nth(1).is_some() {
        eprintln!(
            "telegram-archive-viewer accepts no arguments. Remove the command override and set VIEWER_HOST and VIEWER_PORT."
        );
        return ExitCode::from(2);
    }
    let Ok(runtime) = Runtime::new() else {
        eprintln!("Cannot start viewer runtime");
        return ExitCode::FAILURE;
    };
    let result = runtime.block_on(run());
    // Dropping the runtime can otherwise wait indefinitely for blocking file work.
    runtime.shutdown_timeout(Duration::from_millis(500));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), &'static str> {
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let (listener, app) = tokio::select! {
        biased;
        result = &mut shutdown => return result,
        result = start() => result?,
    };
    let address = listener
        .local_addr()
        .map_err(|_| "Cannot determine viewer address")?;
    eprintln!("Viewer listening on {address}");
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
        result = &mut server => return result.map_err(|_| "Viewer server failed"),
        result = shutdown => result?,
    }
    let _ = stop.send(());
    // Both parity drivers allow five seconds, including runtime teardown.
    match tokio::time::timeout(Duration::from_secs(3), server).await {
        Ok(result) => result.map_err(|_| "Viewer server failed"),
        Err(_) => {
            eprintln!("Viewer shutdown timed out while draining requests");
            Ok(())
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

#[cfg(not(unix))]
async fn shutdown_signal() -> Result<(), &'static str> {
    tokio::signal::ctrl_c()
        .await
        .map_err(|_| "Cannot listen for viewer shutdown")
}

async fn start() -> Result<(TcpListener, axum::Router), &'static str> {
    let settings = ta_config::Config::viewer_from_env().map_err(|_| "Invalid archive settings")?;
    let host = ta_config::environment::var("VIEWER_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = ta_config::environment::var("VIEWER_PORT")
        .unwrap_or_else(|_| "8000".into())
        .trim()
        .parse()
        .map_err(|_| "Invalid VIEWER_PORT")?;
    let mut config = ViewerConfig::from_env()?;
    let db = ta_db::Database::from_config(&settings)
        .await
        .map_err(|_| "Cannot open archive database")?;
    db.initialize_viewer()
        .await
        .map_err(|_| "Cannot prepare archive schema")?;
    if ta_viewer_stats::initialize(&db, settings.backup_path.clone())
        .await
        .is_err()
    {
        eprintln!("Initial statistics unavailable");
    }
    config.database = Some(match &db {
        ta_db::Database::Sqlite(pool) => ta_viewer::DatabaseProbe::Sqlite(pool.clone()),
        ta_db::Database::Postgres(pool) => ta_viewer::DatabaseProbe::Postgres(pool.clone()),
    });
    let (events, internal, push, updates) =
        ta_viewer_events::split_routes(db.clone(), &settings.database_path).await;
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
                        eprintln!("Transcript update unavailable");
                    }
                }
                Err(RecvError::Lagged(_)) => eprintln!("Missed transcript updates"),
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
        .merge(ta_viewer_transcripts::router(db.clone()))
        .merge(events)
        .merge(ta_viewer_media::router(db.clone()));
    let app = router(
        config,
        ta_viewer_access::router(db.clone(), protected)
            .merge(internal)
            .merge(
                ta_viewer_transcripts::public_router(db.clone()).layer(axum::Extension(changes)),
            ),
    );
    let listener = TcpListener::bind((host.trim(), port))
        .await
        .map_err(|_| "Cannot bind viewer address")?;
    Ok((listener, app))
}
