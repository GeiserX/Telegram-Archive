use super::*;
use crate::{Retry, Wire};
use grammers_client::InvocationError;
use grammers_session::{
    BoxFuture,
    storages::{MemorySession, erase},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tl::{
    Identifiable,
    types::{self, auth},
};

type Reply = grammers_client::Result<Vec<u8>>;

struct Mock {
    replies: Mutex<VecDeque<Reply>>,
    calls: Mutex<Vec<(i32, Vec<u8>)>>,
}

impl Wire for Mock {
    fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, Reply> {
        self.calls.lock().unwrap().push((dc, body));
        Box::pin(std::future::ready(
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected login RPC"),
        ))
    }
}

fn token(value: impl Into<LoginToken>) -> Reply {
    Ok(value.into().to_bytes())
}

fn code() -> Reply {
    token(auth::LoginToken {
        expires: (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 30) as i32,
        token: vec![0xfb, 0xff],
    })
}

fn success() -> Reply {
    token(auth::LoginTokenSuccess {
        authorization: auth::Authorization {
            setup_password_required: false,
            otherwise_relogin_days: None,
            tmp_sessions: None,
            future_auth_token: None,
            user: types::UserEmpty { id: 1 }.into(),
        }
        .into(),
    })
}

fn password() -> Reply {
    Err(InvocationError::Rpc(
        types::RpcError {
            error_code: 401,
            error_message: "SESSION_PASSWORD_NEEDED".into(),
        }
        .into(),
    ))
}

fn migration() -> Reply {
    token(auth::LoginTokenMigrateTo {
        dc_id: 3,
        token: vec![9],
    })
}

fn scanned() -> UpdatesLike {
    UpdatesLike::Updates(
        types::UpdateShort {
            update: Update::LoginToken,
            date: 0,
        }
        .into(),
    )
}

async fn run(
    replies: impl IntoIterator<Item = Reply>,
    updates: impl IntoIterator<Item = UpdatesLike>,
    show: impl FnMut(&str) -> bool,
) -> Result<Finish> {
    run_pending(replies, updates, show).await.0
}

/// Also tells whether Telegram may have accepted a login.
async fn run_pending(
    replies: impl IntoIterator<Item = Reply>,
    updates: impl IntoIterator<Item = UpdatesLike>,
    show: impl FnMut(&str) -> bool,
) -> (Result<Finish>, bool) {
    let wire = Mock {
        replies: Mutex::new(replies.into_iter().collect()),
        calls: Mutex::default(),
    };
    let session = erase(Arc::new(MemorySession::default()));
    let home = session.home_dc_id().unwrap();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::default(),
        account: None,
    };
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let mut rx = Inbox::new(rx);
    for update in updates {
        tx.try_send(update).unwrap();
    }
    let pending = AtomicBool::new(false);
    let result = scan(backup, 1, "synthetic", &mut rx, show, &pending).await;
    assert!(wire.replies.lock().unwrap().is_empty());
    for (dc, body) in wire.calls.lock().unwrap().iter() {
        if *dc == home {
            assert!(body.starts_with(&ExportLoginToken::CONSTRUCTOR_ID.to_le_bytes()));
            let export = ExportLoginToken::from_bytes(&body[4..]).unwrap();
            assert!(
                export.api_id == 1
                    && export.api_hash == "synthetic"
                    && export.except_ids.is_empty()
            );
        } else {
            assert_eq!(*dc, 3);
            assert_eq!(session.home_dc_id().unwrap(), 3);
            assert!(body.starts_with(&ImportLoginToken::CONSTRUCTOR_ID.to_le_bytes()));
            assert!(ImportLoginToken::from_bytes(&body[4..]).unwrap().token == [9]);
        }
    }
    (result, pending.into_inner())
}

#[tokio::test(start_paused = true)]
async fn only_a_code_without_a_clear_answer_can_leave_a_login_behind() {
    let lost = || Err(InvocationError::Dropped("synthetic"));
    let closed = || UpdatesLike::ConnectionClosed;
    let flood = || {
        Err(InvocationError::Rpc(
            types::RpcError {
                error_code: 420,
                error_message: "FLOOD_WAIT_40".into(),
            }
            .into(),
        ))
    };
    let expired = (0..=MAX_CODES).map(|_| code()).collect();
    for (name, replies, updates, pending) in [
        ("no network", vec![lost()], vec![], false),
        ("expired", expired, vec![], false),
        ("password", vec![code(), password()], vec![scanned()], false),
        ("closed", vec![code()], vec![closed()], true),
        ("lost", vec![code(), lost()], vec![scanned()], true),
        ("wait before a code", vec![flood()], vec![], false),
        (
            "wait after a code",
            vec![code(), flood()],
            vec![scanned()],
            true,
        ),
        (
            "lost in the other DC",
            vec![code(), migration(), lost()],
            vec![scanned()],
            true,
        ),
        ("approved", vec![code(), success()], vec![scanned()], true),
        ("unprompted", vec![success()], vec![], true),
    ] {
        let (_, left) = run_pending(replies, updates, |_| true).await;
        assert_eq!(left, pending, "{name}");
    }
    let (_, left) = run_pending([code()], [], |_| false).await;
    assert!(!left, "not shown");
}

#[tokio::test(start_paused = true)]
async fn scan_confirms_immediately_and_migration_uses_the_requested_dc() {
    let start = tokio::time::Instant::now();
    for replies in [
        vec![code(), success()],
        vec![code(), migration(), success()],
    ] {
        let result = run(
            replies,
            [UpdatesLike::Updates(Updates::TooLong), scanned()],
            |uri| {
                assert!(uri == "tg://login?token=-_8");
                true
            },
        )
        .await;
        assert!(matches!(result, Ok(Finish::Authorized)));
    }
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn password_challenge_on_confirmation_or_migration() {
    for replies in [
        vec![code(), password()],
        vec![code(), migration(), password()],
    ] {
        assert!(matches!(
            run(replies, [scanned()], |_| true).await,
            Ok(Finish::Password)
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_allows_late_approval_but_never_displays_an_eleventh_code() {
    for (index, last) in [code(), success(), password()].into_iter().enumerate() {
        let start = tokio::time::Instant::now();
        let mut displayed = 0;
        let replies = (0..MAX_CODES).map(|_| code()).chain([last]);
        let result = run(replies, [], |_| {
            displayed += 1;
            true
        })
        .await;
        assert_eq!(displayed, MAX_CODES);
        assert!(matches!(
            (index, result),
            (0, Err(Error::QrExpired)) | (1, Ok(Finish::Authorized)) | (2, Ok(Finish::Password))
        ));
        assert!((Duration::from_secs(280)..Duration::from_secs(310)).contains(&start.elapsed()));
    }
}

#[tokio::test(start_paused = true)]
async fn rejects_unprompted_success_repeated_redirect_and_signup() {
    assert!(matches!(
        run([success()], [], |_| panic!()).await,
        Err(Error::Protocol)
    ));
    assert!(matches!(
        run([code(), migration(), migration()], [scanned()], |_| true).await,
        Err(Error::Protocol)
    ));
    let stale = token(auth::LoginToken {
        expires: 1,
        token: vec![1],
    });
    assert!(matches!(
        run([stale, success()], [], |_| panic!()).await,
        Err(Error::Protocol)
    ));
    let signup = token(auth::LoginTokenSuccess {
        authorization: auth::AuthorizationSignUpRequired {
            terms_of_service: None,
        }
        .into(),
    });
    assert!(matches!(
        run([code(), signup], [scanned()], |_| true).await,
        Err(Error::SignUp)
    ));
}

#[tokio::test(start_paused = true)]
async fn cancellation_and_transport_failures_stop_without_replay() {
    assert!(matches!(
        run([code()], [], |_| false).await,
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        run([code()], [UpdatesLike::ConnectionClosed], |_| true).await,
        Err(Error::Disconnected)
    ));
    assert!(matches!(
        run(
            [Err(InvocationError::Dropped("synthetic"))],
            [],
            |_| panic!()
        )
        .await,
        Err(Error::Stopped)
    ));
}
