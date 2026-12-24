use super::*;
use crate::{receiver::UpdatesReceiver, updates::Inbox};
use grammers_client::sender::{SenderPool, UpdatesConfiguration};
use grammers_session::{
    storages::{MemorySession, erase},
    updates::UpdatesLike,
};
use std::{
    collections::VecDeque,
    fs,
    sync::{Arc, Mutex},
};
use tl::{
    Identifiable, Serializable,
    enums::{self, Message, messages::Messages},
    functions::{channels, messages, upload},
    types as t,
};

type Response = grammers_client::Result<Vec<u8>>;

struct Mock {
    session: Arc<ErasedSession>,
    sent: Mutex<Vec<(i32, Vec<u8>)>>,
    replies: Mutex<VecDeque<Response>>,
}

impl Mock {
    fn new(replies: impl IntoIterator<Item = Response>) -> Self {
        Self {
            session: erase(Arc::new(MemorySession::default())),
            sent: Mutex::default(),
            replies: Mutex::new(replies.into_iter().collect()),
        }
    }

    fn backup(&self) -> Backup<'_> {
        Backup {
            wire: self,
            session: &*self.session,
            retry: Retry::default(),
            account: None,
        }
    }

    fn request<R: Identifiable + Deserializable>(&self, i: usize) -> R {
        let sent = self.sent.lock().unwrap();
        let body = &sent[i].1;
        assert_eq!(&body[..4], R::CONSTRUCTOR_ID.to_le_bytes());
        R::from_bytes(&body[4..]).unwrap()
    }
}

impl Wire for Mock {
    fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, Response> {
        self.sent.lock().unwrap().push((dc, body));
        Box::pin(std::future::ready(
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected request"),
        ))
    }
}

fn chat() -> PeerRef {
    PeerId::chat(1).unwrap().to_ambient_ref()
}

fn service(peer: PeerRef, id: i32) -> Message {
    t::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id,
        from_id: None,
        peer_id: peer.id.into(),
        saved_peer_id: None,
        reply_to: None,
        date: id * 10,
        action: enums::MessageAction::Empty,
        reactions: None,
        ttl_period: None,
    }
    .into()
}

fn empty(id: i32) -> Message {
    t::MessageEmpty { id, peer_id: None }.into()
}

fn messages(messages: Vec<Message>) -> Response {
    Ok(Messages::Messages(t::messages::Messages {
        messages,
        topics: vec![t::ForumTopicDeleted { id: 1 }.into()],
        chats: vec![],
        users: vec![],
    })
    .to_bytes())
}

fn rpc(code: i32, name: &str) -> Response {
    Err(InvocationError::Rpc(
        t::RpcError {
            error_code: code,
            error_message: name.into(),
        }
        .into(),
    ))
}

#[tokio::test]
async fn history_ascending_exclusive_and_resumable() {
    let mock = Mock::new([
        messages(vec![
            service(chat(), 8),
            service(chat(), 6),
            empty(5),
            service(chat(), 4),
            service(chat(), 3),
        ]),
        messages(vec![empty(7)]),
    ]);
    let backup = mock.backup();
    let page = backup.history(chat(), 3, Some(8), 5).await.unwrap();
    assert_eq!(page.messages().map(Message::id).collect::<Vec<_>>(), [4, 6]);
    assert_eq!(page.next_after, Some(6));
    let req: messages::GetHistory = mock.request(0);
    assert_eq!(
        (
            req.offset_id,
            req.add_offset,
            req.min_id,
            req.max_id,
            req.limit
        ),
        (4, -5, 3, 8, 5)
    );
    let page = backup.history(chat(), 6, Some(8), 5).await.unwrap();
    assert_eq!(page.messages().count(), 0);
    assert_eq!(page.next_after, None);
    assert!(backup.history(chat(), 0, None, 101).await.is_err());
    assert!(backup.history(chat(), i32::MAX, None, 1).await.is_err());
}

#[tokio::test]
async fn channel_lookup_keeps_full_reply_and_uses_channel_method() {
    let peer = PeerId::channel(2).unwrap().to_ambient_ref();
    let reply = Messages::ChannelMessages(t::messages::ChannelMessages {
        inexact: false,
        pts: 7,
        count: 2,
        offset_id_offset: None,
        messages: vec![service(peer, 1), empty(2)],
        topics: vec![t::ForumTopicDeleted { id: 1 }.into()],
        chats: vec![],
        users: vec![],
    });
    let mock = Mock::new([Ok(reply.to_bytes())]);
    let lookup = mock.backup().lookup(peer, &[1, 2]).await.unwrap();
    assert_eq!(lookup.raw(), &reply);
    assert!(matches!(
        lookup.observations().collect::<Vec<_>>().as_slice(),
        [(1, Observation::Present(_)), (2, Observation::Deleted)]
    ));
    let request: channels::GetMessages = mock.request(0);
    assert_eq!(request.channel, peer.into());
    assert_eq!(request.id.len(), 2);
}

#[tokio::test]
async fn unscoped_lookup_requires_peer_evidence_for_deletion() {
    let identified = t::MessageEmpty {
        id: 1,
        peer_id: Some(chat().id.into()),
    };
    let mock = Mock::new([messages(vec![empty(1)]), messages(vec![identified.into()])]);
    let backup = mock.backup();
    let reply = backup.lookup(chat(), &[1]).await.unwrap();
    assert!(matches!(
        reply.observations().next(),
        Some((1, Observation::Unknown))
    ));
    let reply = backup.lookup(chat(), &[1]).await.unwrap();
    assert!(matches!(
        reply.observations().next(),
        Some((1, Observation::Deleted))
    ));
}

#[tokio::test]
async fn ambiguous_replies_never_confirm_deletions() {
    let other = PeerId::chat(2).unwrap().to_ambient_ref();
    let mock = Mock::new([
        messages(vec![empty(1)]),
        messages(vec![
            service(chat(), 2),
            t::MessageEmpty {
                id: 1,
                peer_id: Some(chat().id.into()),
            }
            .into(),
        ]),
        messages(vec![empty(1), service(other, 2)]),
        messages(vec![empty(1), service(chat(), 1)]),
        Ok(Messages::NotModified(t::messages::MessagesNotModified { count: 2 }).to_bytes()),
    ]);
    let backup = mock.backup();
    for i in 0..5 {
        let reply = backup.lookup(chat(), &[1, 2]).await.unwrap();
        let mut rows = reply.observations();
        assert!(matches!(rows.next(), Some((1, Observation::Unknown))));
        if i == 1 {
            assert!(matches!(rows.next(), Some((2, Observation::Present(m))) if m.id() == 2));
        } else {
            assert!(matches!(rows.next(), Some((2, Observation::Unknown))));
        }
    }
    let _: messages::GetMessages = mock.request(0);
    assert!(backup.lookup(chat(), &[1, 1]).await.is_err());
    assert!(backup.lookup(chat(), &[]).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn read_reconnects_then_honors_premium_wait_at_same_cursor() {
    let mock = Mock::new([
        Err(InvocationError::Io(io::ErrorKind::ConnectionReset.into())),
        rpc(420, "FLOOD_PREMIUM_WAIT_7"),
        messages(vec![]),
    ]);
    let start = tokio::time::Instant::now();
    mock.backup().history(chat(), 3, None, 10).await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(9));
    let calls = mock.sent.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls.windows(2).all(|w| w[0] == w[1]));
}

#[tokio::test(start_paused = true)]
async fn exhausted_long_and_one_shot_flood_errors_surface() {
    let mock = Mock::new([
        rpc(420, "FLOOD_WAIT_1"),
        rpc(420, "FLOOD_WAIT_2"),
        rpc(420, "FLOOD_PREMIUM_WAIT_3601"),
        rpc(420, "FLOOD_WAIT_3"),
    ]);
    let limited = mock.backup().with_retry(Retry {
        retries: 1,
        ..Default::default()
    });
    let start = tokio::time::Instant::now();
    assert!(matches!(
        limited.dialog_filters().await,
        Err(Error::Flood {
            seconds: 2,
            premium: false
        })
    ));
    assert!(matches!(
        limited.dialog_filters().await,
        Err(Error::Flood {
            seconds: 3601,
            premium: true
        })
    ));
    assert!(matches!(
        limited
            .with_retry(Retry::ONCE)
            .reactions(chat(), &[1])
            .await,
        Err(Error::Flood { seconds: 3, .. })
    ));
    assert_eq!(start.elapsed(), Duration::from_secs(2));
}

fn settings() -> enums::PeerNotifySettings {
    t::PeerNotifySettings {
        show_previews: None,
        silent: None,
        mute_until: None,
        ios_sound: None,
        android_sound: None,
        other_sound: None,
        stories_muted: None,
        stories_hide_sender: None,
        stories_ios_sound: None,
        stories_android_sound: None,
        stories_other_sound: None,
    }
    .into()
}

#[tokio::test]
async fn whitelist_requests_all_folders_with_a_bounded_page_size() {
    let end = enums::messages::Dialogs::Dialogs(t::messages::Dialogs {
        dialogs: vec![],
        messages: vec![],
        chats: vec![],
        users: vec![],
    });
    let mock = Mock::new([Ok(end.to_bytes()), Ok(end.to_bytes())]);
    for (i, budget) in [103, 3].into_iter().enumerate() {
        mock.backup()
            .dialogs(DialogCursor::all().with_limit(budget))
            .await
            .unwrap();
        let request: messages::GetDialogs = mock.request(i);
        assert_eq!(request.folder_id, None);
        assert_eq!(request.limit, budget.min(100) as i32);
    }
}

#[tokio::test]
async fn folders_advance_by_peer_and_message_together() {
    let dialog = t::Dialog {
        pinned: false,
        unread_mark: false,
        view_forum_as_messages: false,
        peer: chat().id.into(),
        top_message: 3,
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count: 0,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        notify_settings: settings(),
        pts: None,
        draft: None,
        folder_id: Some(1),
        ttl_period: None,
    };
    let slice = enums::messages::Dialogs::Slice(t::messages::DialogsSlice {
        count: 2,
        dialogs: vec![dialog.into()],
        messages: vec![service(chat(), 3)],
        chats: vec![
            t::ChatForbidden {
                id: 1,
                title: String::new(),
            }
            .into(),
        ],
        users: vec![],
    });
    let end = enums::messages::Dialogs::Dialogs(t::messages::Dialogs {
        dialogs: vec![],
        messages: vec![],
        chats: vec![],
        users: vec![],
    });
    let mock = Mock::new([Ok(slice.to_bytes()), Ok(end.to_bytes()), Ok(end.to_bytes())]);
    let backup = mock.backup();
    let first = backup
        .dialogs(DialogCursor::first(Folder::Archived))
        .await
        .unwrap();
    assert!(
        backup
            .dialogs(first.next.unwrap())
            .await
            .unwrap()
            .next
            .is_none()
    );
    backup
        .dialogs(DialogCursor::first(Folder::Main))
        .await
        .unwrap();
    let first: messages::GetDialogs = mock.request(0);
    let next: messages::GetDialogs = mock.request(1);
    assert_eq!(first.folder_id, Some(1));
    assert!(!first.exclude_pinned);
    assert!(next.exclude_pinned);
    assert_eq!(
        (next.folder_id, next.offset_id, next.offset_date),
        (Some(1), 3, 30)
    );
    assert_eq!(next.offset_peer, chat().into());
    assert_eq!(mock.request::<messages::GetDialogs>(2).folder_id, Some(0));
}

fn topic_page(count: i32, topics: Vec<enums::ForumTopic>) -> Response {
    Ok(
        enums::messages::ForumTopics::Topics(t::messages::ForumTopics {
            order_by_create_date: false,
            count,
            topics,
            messages: vec![service(chat(), 5)],
            chats: vec![],
            users: vec![],
            pts: 1,
        })
        .to_bytes(),
    )
}

#[tokio::test]
async fn topic_paging_uses_the_first_total_even_after_deletions() {
    let topics = |ids: std::ops::RangeInclusive<i32>| {
        ids.rev()
            .map(|id| t::ForumTopicDeleted { id }.into())
            .collect()
    };
    for later_count in [151, 250] {
        let mock = Mock::new([
            topic_page(250, topics(151..=250)),
            topic_page(later_count, topics(51..=150)),
            topic_page(later_count, topics(1..=50)),
        ]);
        let backup = mock.backup();
        let first = backup.topics(TopicCursor::first(chat())).await.unwrap();
        let second = backup.topics(first.next.unwrap()).await.unwrap();
        let third = backup.topics(second.next.unwrap()).await.unwrap();
        assert_eq!(
            mock.request::<messages::GetForumTopics>(1).offset_topic,
            151
        );
        assert_eq!(mock.request::<messages::GetForumTopics>(2).offset_topic, 51);
        assert!(third.next.is_none());
    }
}

#[tokio::test]
async fn topic_paging_keeps_deleted_tail_and_last_live_message_date() {
    let topic = t::ForumTopic {
        my: false,
        closed: false,
        pinned: false,
        short: false,
        hidden: false,
        title_missing: false,
        id: 3,
        date: 1,
        peer: chat().id.into(),
        title: String::new(),
        icon_color: 0,
        icon_emoji_id: None,
        top_message: 5,
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count: 0,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        from_id: chat().id.into(),
        notify_settings: settings(),
        draft: None,
    };
    let mock = Mock::new([
        topic_page(3, vec![topic.into(), t::ForumTopicDeleted { id: 2 }.into()]),
        topic_page(3, vec![t::ForumTopicDeleted { id: 1 }.into()]),
    ]);
    let first = mock
        .backup()
        .topics(TopicCursor::first(chat()))
        .await
        .unwrap();
    let last = mock.backup().topics(first.next.unwrap()).await.unwrap();
    assert!(last.next.is_none());
    let next: messages::GetForumTopics = mock.request(1);
    assert_eq!(
        (next.offset_topic, next.offset_id, next.offset_date),
        (2, 5, 50)
    );
}

#[tokio::test(start_paused = true)]
async fn missing_login_state_retains_events_already_in_the_server_head() {
    let head = enums::updates::State::State(t::updates::State {
        pts: 42,
        qts: 0,
        date: 123,
        seq: 19,
        unread_count: 0,
    });
    let mock = Mock::new([
        Err(InvocationError::Io(io::ErrorKind::ConnectionReset.into())),
        Ok(head.to_bytes()),
    ]);
    let backup = mock.backup();
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let mut inbox = Inbox::new(rx);
    let raw = enums::Updates::Updates(t::Updates {
        updates: vec![
            t::UpdateDeleteMessages {
                messages: vec![7],
                pts: 42,
                pts_count: 1,
            }
            .into(),
        ],
        users: vec![],
        chats: vec![],
        date: 123,
        seq: 19,
    });
    // Queue the update during the backoff from the failed login-time read.
    tokio::join!(async { inbox.initialize(backup).await.unwrap() }, async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tx.send(UpdatesLike::Updates(raw)).await.unwrap();
    });
    assert_eq!(mock.session.updates_state().await.unwrap().pts, 42);
    let pool = SenderPool::new(Arc::new(MemorySession::default()), 1);
    // No runner is started. Any attempt to fetch a difference before
    // delivering the queued envelope would hit a closed sender.
    drop(pool.runner);
    let mut slot = Some(inbox);
    let mut listener = Inbox::attach(&mut slot, backup, |rx| {
        UpdatesReceiver::create(
            pool.handle.thin,
            mock.session.clone(),
            rx,
            UpdatesConfiguration { catch_up: true },
        )
    })
    .await
    .unwrap();
    for _ in 0..2 {
        let (updates, _, _) = listener.batch().await.unwrap();
        assert_eq!(updates.len(), 1);
        assert!(matches!(
            classify(&updates[0].0),
            Event::Delete {
                channel: None,
                ids: [7]
            }
        ));
    }
    listener.ack().await.unwrap();
    assert_eq!(mock.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn listener_delivers_whole_batch_until_checkpointed() {
    // The sender runner is never started. The receiver sees only this local channel.
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("listener");
    let store = store::open(&dir, true).await.unwrap();
    let pool = SenderPool::new(Arc::new(store), 1);
    let session = pool.handle.session;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let mut slot = Some(Inbox::new(rx));
    let raw = enums::Updates::Updates(t::Updates {
        updates: vec![
            t::UpdateDeleteMessages {
                messages: vec![1],
                pts: 2,
                pts_count: 1,
            }
            .into(),
            t::UpdateDeleteChannelMessages {
                channel_id: 2,
                messages: vec![1],
                pts: 4,
                pts_count: 1,
            }
            .into(),
        ],
        users: vec![],
        chats: vec![],
        date: 5,
        seq: 1,
    });
    tx.send(UpdatesLike::Updates(raw)).await.unwrap();
    let mock = Mock::new([]);
    let backup = Backup {
        session: &*session,
        ..mock.backup()
    };
    let failed = Inbox::attach(&mut slot, backup, |_| std::future::ready(Err(()))).await;
    assert!(matches!(failed, Err(Error::Store)));
    drop(failed);
    tokio::select! {
        biased;
        _ = Inbox::attach(&mut slot, backup, |_| std::future::pending::<std::result::Result<UpdatesReceiver, ()>>()) => panic!("unexpected initialization"),
        _ = std::future::ready(()) => {}
    }
    let mut listener = Inbox::attach(&mut slot, backup, |rx| {
        UpdatesReceiver::create(
            pool.handle.thin,
            session.clone(),
            rx,
            UpdatesConfiguration { catch_up: true },
        )
    })
    .await
    .unwrap();
    assert!(slot.is_none());
    assert!(listener.ack().await.is_err());
    let (updates, _, _) = listener.batch().await.unwrap();
    assert_eq!(updates.len(), 2);
    assert!(updates.iter().any(|(u, _)| matches!(
        classify(u),
        Event::Delete {
            channel: None,
            ids: [1]
        }
    )));
    assert!(updates.iter().any(|(u, _)| matches!(
        classify(u),
        Event::Delete {
            channel: Some(2),
            ids: [1]
        }
    )));
    assert_eq!(session.updates_state().await.unwrap().pts, 0);
    assert_eq!(listener.batch().await.unwrap().0.len(), 2);
    listener.ack().await.unwrap();
    let state = session.updates_state().await.unwrap();
    assert_eq!(state.pts, 2);
    assert_eq!(state.channels[0].pts, 4);
    drop(tx);
    assert!(matches!(listener.batch().await, Err(Error::Stopped)));
    drop(listener);
    drop(session);
    drop(pool.runner);
    let reopened = store::open(&dir, false).await.unwrap();
    assert_eq!(
        grammers_session::Session::updates_state(&reopened)
            .await
            .unwrap(),
        state
    );
}

fn source(expected_bytes: Option<u64>) -> Download {
    Download {
        location: t::InputPeerPhotoFileLocation {
            big: true,
            peer: chat().into(),
            photo_id: 1,
        }
        .into(),
        dc: None,
        expected_bytes,
        max_bytes: 1024 * 1024,
    }
}

fn chunk(bytes: Vec<u8>) -> Response {
    Ok(enums::upload::File::File(t::upload::File {
        r#type: enums::storage::FileType::FileUnknown,
        mtime: 0,
        bytes,
    })
    .to_bytes())
}

#[tokio::test(start_paused = true)]
async fn download_migration_and_flood_retry_resume_same_chunk_without_clobber() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("file");
    let n = 512 * 1024;
    let mock = Mock::new([
        rpc(303, "FILE_MIGRATE_4"),
        chunk(vec![1; n]),
        rpc(420, "FLOOD_WAIT_3"),
        chunk(vec![2]),
    ]);
    let expected = n as u64 + 1;
    let input = source(Some(expected));
    let backup = mock.backup();
    assert_eq!(
        backup.download(&input, &dest).await.unwrap(),
        FileOutcome::Saved { bytes: expected }
    );
    assert_eq!(
        backup.download(&input, &dest).await.unwrap(),
        FileOutcome::Exists
    );
    let saved = fs::read(dest).unwrap();
    assert_eq!(saved.len(), n + 1);
    assert_eq!(saved[n], 2);
    let req = mock.request::<upload::GetFile>(2);
    assert!(!req.cdn_supported);
    assert_eq!(req.offset, n as i64);
    let calls = mock.sent.lock().unwrap();
    assert_eq!(calls[1].0, 4);
    assert_eq!(calls[2], calls[3]);
}

// 9.x raises ShortDownloadError for any file shorter than its declared size,
// an empty one included (message_utils.py:562-577).
// As in 9.x, a file declared as 0 bytes is saved as an empty file. There is
// nothing to read, so no request reaches Telegram.
#[tokio::test]
async fn a_file_declared_as_empty_is_saved_without_a_request() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("file");
    let mock = Mock::new([]);
    let result = mock.backup().download(&source(Some(0)), &dest).await;
    assert!(
        matches!(result, Ok(FileOutcome::Saved { bytes: 0 })),
        "{result:?}"
    );
    assert_eq!(std::fs::metadata(&dest).unwrap().len(), 0);
    assert!(mock.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_empty_transfer_of_a_known_size_is_short() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("file");
    let mock = Mock::new([chunk(vec![]), chunk(vec![])]);
    let backup = mock.backup();
    let result = backup.download(&source(Some(2)), &dest).await;
    assert!(matches!(result, Err(Error::Short)), "{result:?}");
    let result = backup.download(&source(None), &dest).await;
    assert!(matches!(result, Err(Error::Size)), "{result:?}");
    assert!(!dest.exists());
}

#[tokio::test]
async fn empty_truncated_oversized_expired_and_cdn_leave_no_files() {
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("file");
    let redirect = enums::upload::File::CdnRedirect(t::upload::FileCdnRedirect {
        dc_id: 1,
        file_token: vec![],
        encryption_key: vec![],
        encryption_iv: vec![],
        file_hashes: vec![],
    });
    let mock = Mock::new([
        chunk(vec![]),
        chunk(vec![1]),
        chunk(vec![1; 3]),
        rpc(400, "FILE_REFERENCE_EXPIRED"),
        Ok(redirect.to_bytes()),
    ]);
    let backup = mock.backup();
    for (size, short) in [(None, false), (Some(2), true), (Some(2), false)] {
        let result = backup.download(&source(size), &dest).await;
        if short {
            assert!(matches!(result, Err(Error::Short)), "{result:?}");
        } else {
            assert!(matches!(result, Err(Error::Size)), "{result:?}");
        }
    }
    assert!(matches!(
        backup.download(&source(None), &dest).await,
        Err(Error::RefreshFile)
    ));
    assert!(matches!(
        backup.download(&source(None), &dest).await,
        Err(Error::Cdn)
    ));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn cancelled_transfer_removes_staging_file() {
    struct Stall;
    impl Wire for Stall {
        fn send(&self, _: i32, _: Vec<u8>) -> BoxFuture<'_, Response> {
            Box::pin(std::future::pending())
        }
    }
    let mock = Mock::new([]);
    let backup = Backup {
        wire: &Stall,
        ..mock.backup()
    };
    let root = tempfile::tempdir().unwrap();
    let dest = root.path().join("file");
    let input = source(None);
    {
        let download = backup.download(&input, &dest);
        tokio::pin!(download);
        tokio::select! {
            biased;
            _ = &mut download => panic!("stalled transfer finished"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn replies_and_rich_messages_keep_companion_tables() {
    let mock = Mock::new([
        messages(vec![service(chat(), 4)]),
        messages(vec![service(chat(), 2)]),
    ]);
    let request = messages::GetReplies {
        peer: chat().into(),
        msg_id: 2,
        offset_id: 5,
        offset_date: 0,
        add_offset: 0,
        limit: 3,
        max_id: 5,
        min_id: 2,
        hash: 0,
    };
    let backup = mock.backup();
    let Messages::Messages(replies) = backup.replies(&request).await.unwrap() else {
        panic!()
    };
    assert_eq!(replies.topics.len(), 1);
    assert_eq!(replies.messages[0].id(), 4);
    let Messages::Messages(rich) = backup.rich_message(chat(), 2).await.unwrap() else {
        panic!()
    };
    assert_eq!(rich.topics.len(), 1);
    assert_eq!(mock.request::<messages::GetReplies>(0).offset_id, 5);
    assert_eq!(mock.request::<messages::GetRichMessage>(1).id, 2);
}

/// Answers after the other tasks had a turn, as a network does.
struct Slow(Mock);

impl Wire for Slow {
    fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, Response> {
        let reply = self.0.send(dc, body);
        Box::pin(async {
            tokio::task::yield_now().await;
            reply.await
        })
    }
}

/// The listener and a sweep read through handles of one account
/// (telegram_backup.py:801-825).
#[tokio::test(start_paused = true)]
async fn a_wait_for_rich_messages_holds_for_every_reader_of_the_account() {
    let account = crate::account::tests::offline();
    let wires = [(); 2].map(|()| Slow(Mock::new([rpc(420, "FLOOD_WAIT_60")])));
    let ask = async |reader: usize| {
        let backup = Backup {
            wire: &wires[reader],
            ..account.backup().with_retry(Retry::ONCE)
        };
        backup.rich_message(chat(), 2).await
    };
    let asked = || [0, 1].map(|i: usize| wires[i].0.sent.lock().unwrap().len());
    let unknown = async || {
        let chat = PeerId::channel(4711).unwrap();
        account.backup().rich_message_in(chat, 2).await
    };
    let log = ta_say::capture();
    let lines = |seconds: &[u32]| {
        let line = |s| {
            format!(
                "WARNING - telegram_archive.telegram_backup - Partial rich messages stay partial for {s}s after a FloodWait"
            )
        };
        let expected: Vec<String> = seconds.iter().map(line).collect();
        assert_eq!(log.take(), expected);
    };
    let silent = |answer| matches!(answer, Ok(Messages::NotModified(_)));
    for (first, second, sent) in [(0, 1, [1, 0]), (1, 0, [1, 1])] {
        let answer = ask(first).await;
        assert!(matches!(answer, Err(Error::Flood { seconds: 60, .. })));
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(silent(ask(second).await) && silent(ask(first).await));
        // The listener does not even look for the chat.
        assert!(silent(unknown().await));
        assert_eq!(asked(), sent);
        // One line for the answer, and none for a request that was not sent.
        lines(&[60]);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(
            unknown().await,
            Err(Error::Invalid("unknown peer"))
        ));
    }
    // Two requests at once: the later end counts, in either order of answers.
    let mut order = vec![];
    for long in [0, 1] {
        for (reader, wait) in [(long, "FLOOD_WAIT_600"), (1 - long, "FLOOD_WAIT_5")] {
            *wires[reader].0.replies.lock().unwrap() = [rpc(420, wait), messages(vec![])].into();
        }
        let answers = tokio::join!(ask(0), ask(1));
        assert!(matches!(
            answers,
            (Err(Error::Flood { .. }), Err(Error::Flood { .. }))
        ));
        // Each line has the time until the later end.
        order.push(log.take());
        tokio::time::advance(Duration::from_secs(599)).await;
        assert!(silent(ask(0).await) && silent(ask(1).await));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(ask(long).await, Ok(Messages::Messages(_))));
        lines(&[]);
    }
    order.sort();
    let seconds = order.concat();
    let seconds: Vec<_> = seconds.iter().map(|l| l.split(' ').nth(10)).collect();
    assert_eq!(seconds, ["5s", "600s", "600s", "600s"].map(Some));
}

#[tokio::test]
async fn inexact_or_incomplete_channel_reply_cannot_delete() {
    let peer = PeerId::channel(1).unwrap().to_ambient_ref();
    for (inexact, count) in [(true, 1), (false, 2)] {
        let reply = Messages::ChannelMessages(t::messages::ChannelMessages {
            inexact,
            count,
            pts: 2,
            offset_id_offset: None,
            messages: vec![empty(1)],
            topics: vec![],
            chats: vec![],
            users: vec![],
        });
        let mock = Mock::new([Ok(reply.to_bytes())]);
        let lookup = mock.backup().lookup(peer, &[1]).await.unwrap();
        assert!(matches!(
            lookup.observations().next(),
            Some((1, Observation::Unknown))
        ));
    }
}

#[test]
fn service_edits_pins_reactions_and_polls_keep_raw_fields() {
    let service = service(chat(), 1);
    let new = t::UpdateNewMessage {
        message: service.clone(),
        pts: 2,
        pts_count: 1,
    };
    assert!(matches!(classify(&new.into()), Event::Service(m) if m.id == 1));
    let edit = t::UpdateEditChannelMessage {
        message: service,
        pts: 3,
        pts_count: 1,
    };
    assert!(matches!(classify(&edit.into()), Event::Edit(m) if m.id() == 1));
    let pins = t::UpdatePinnedMessages {
        pinned: false,
        peer: chat().id.into(),
        messages: vec![2],
        pts: 4,
        pts_count: 1,
    };
    assert!(
        matches!(classify(&pins.into()), Event::Pins { pinned: false, peer, ids: [2] } if peer == chat().id)
    );
    let reactions = t::UpdateMessageReactions {
        peer: chat().id.into(),
        msg_id: 1,
        top_msg_id: Some(2),
        saved_peer_id: None,
        reactions: t::MessageReactions {
            min: true,
            can_see_list: false,
            reactions_as_tags: false,
            results: vec![],
            recent_reactions: None,
            top_reactors: None,
        }
        .into(),
    };
    assert!(matches!(classify(&reactions.into()), Event::Reactions(r) if r.top_msg_id == Some(2)));
    let poll = t::UpdateMessagePoll {
        peer: None,
        msg_id: None,
        top_msg_id: None,
        poll_id: 1,
        poll: None,
        results: t::PollResults {
            min: false,
            has_unread_votes: false,
            can_view_stats: false,
            results: None,
            total_voters: Some(3),
            recent_voters: None,
            solution: None,
            solution_entities: None,
            solution_media: None,
        }
        .into(),
    };
    assert!(
        matches!(classify(&poll.into()), Event::Poll(p) if p.poll_id == 1 && p.msg_id.is_none())
    );
}

#[tokio::test]
async fn progressive_photo_uses_last_size_and_webfile_checks_length() {
    let photo = t::Photo {
        has_stickers: false,
        id: 1,
        access_hash: 0,
        file_reference: vec![],
        date: 1,
        sizes: vec![
            t::PhotoSizeProgressive {
                r#type: "p".into(),
                w: 2,
                h: 2,
                sizes: vec![1, 3],
            }
            .into(),
        ],
        video_sizes: None,
        dc_id: 2,
    };
    let source = Download::photo(&photo, 10).unwrap();
    assert_eq!(source.expected_bytes, Some(3));
    assert_eq!(source.dc, Some(2));
    let location = t::InputWebFileGeoPointLocation {
        geo_point: t::InputGeoPoint {
            lat: 0.0,
            long: 0.0,
            accuracy_radius: None,
        }
        .into(),
        access_hash: 0,
        w: 320,
        h: 240,
        zoom: 15,
        scale: 2,
    };
    let web = |size| {
        Ok(enums::upload::WebFile::File(t::upload::WebFile {
            size,
            mime_type: "image/png".into(),
            file_type: enums::storage::FileType::FilePng,
            mtime: 0,
            bytes: vec![1, 2],
        })
        .to_bytes())
    };
    let mock = Mock::new([web(2), web(3)]);
    assert_eq!(
        mock.backup()
            .map_chunk(2, &location, 0)
            .await
            .unwrap()
            .bytes,
        [1, 2]
    );
    assert!(matches!(
        mock.backup().map_chunk(2, &location, 0).await,
        Err(Error::Size)
    ));
    assert_eq!(mock.request::<upload::GetWebFile>(0).limit, 512 * 1024);
}

#[tokio::test]
async fn malformed_transport_and_lost_authorization_are_terminal() {
    let mock = Mock::new([Ok(vec![0]), rpc(401, "SESSION_REVOKED")]);
    assert!(matches!(
        mock.backup().dialog_filters().await,
        Err(Error::Protocol)
    ));
    assert!(matches!(
        mock.backup().dialog_filters().await,
        Err(Error::Unauthorized)
    ));
}

#[tokio::test(start_paused = true)]
async fn short_floods_are_local_to_one_reader_and_obey_retry_limits() {
    let mock = Mock::new([
        rpc(420, "FLOOD_WAIT_1"),
        rpc(420, "FLOOD_WAIT_1"),
        messages(vec![]),
        rpc(420, "FLOOD_WAIT_1"),
        messages(vec![]),
        rpc(420, "FLOOD_WAIT_3"),
    ]);
    let ordinary = mock.backup();
    let start = tokio::time::Instant::now();
    ordinary
        .with_short_floods(1)
        .history(chat(), 3, None, 10)
        .await
        .unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    ordinary.history(chat(), 3, None, 10).await.unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(4));
    assert!(matches!(
        ordinary
            .with_retry(Retry::ONCE)
            .with_short_floods(5)
            .history(chat(), 3, None, 10)
            .await,
        Err(Error::Flood { seconds: 3, .. })
    ));
    assert_eq!(start.elapsed(), Duration::from_secs(4));
}

fn sender_user(id: i64) -> t::User {
    // Flags (access_hash, first_name), flags2, id, hash and the name.
    let mut bytes = 3_i32.to_bytes();
    bytes.extend(0_i32.to_bytes());
    bytes.extend(id.to_bytes());
    bytes.extend(77_i64.to_bytes());
    bytes.extend("Test User".to_owned().to_bytes());
    t::User::from_bytes(&bytes).unwrap()
}

// 9.x's Telethon asks users.getUsers when it holds the access hash
// (sendergetter.py `get_sender`), once per lookup.
#[tokio::test]
async fn a_sender_with_a_known_access_hash_is_fetched_by_id() {
    let mock = Mock::new([Ok(vec![enums::User::from(sender_user(5))].to_bytes())]);
    cache(&*mock.session, &[sender_user(5).into()], &[])
        .await
        .unwrap();
    let user = mock.backup().sender(chat().id, 8, 5).await.unwrap();
    assert_eq!(user.unwrap().first_name.as_deref(), Some("Test User"));
    let request: tl::functions::users::GetUsers = mock.request(0);
    let expected = t::InputUser {
        user_id: 5,
        access_hash: 77,
    };
    assert_eq!(request.id, [expected.into()]);
    assert_eq!(mock.sent.lock().unwrap().len(), 1);
}

// Without the hash, also when only a min constructor was seen, Telethon reads
// the message again and takes the sender from that reply (message.py
// `_refetch_sender`). The reply may itself hold a min sender.
#[tokio::test]
async fn a_sender_without_an_access_hash_is_read_from_its_message() {
    let mut min = sender_user(5);
    min.min = true;
    let reply = Messages::Messages(t::messages::Messages {
        messages: vec![service(chat(), 8)],
        topics: vec![],
        chats: vec![],
        users: vec![sender_user(6).into(), min.clone().into()],
    });
    let mock = Mock::new([Ok(reply.to_bytes())]);
    cache(&*mock.session, &[min.clone().into()], &[])
        .await
        .unwrap();
    let user = mock.backup().sender(chat().id, 8, 5).await.unwrap();
    assert_eq!(user, Some(min));
    let request: messages::GetMessages = mock.request(0);
    assert_eq!(request.id, [t::InputMessageId { id: 8 }.into()]);
    assert_eq!(mock.sent.lock().unwrap().len(), 1);
}

// A missing name must not cost more requests than in 9.x, so a lookup is one
// attempt. The caller decides what a flood wait or an interruption means.
#[tokio::test(start_paused = true)]
async fn a_sender_request_is_sent_once() {
    let failures = || {
        [
            rpc(420, "FLOOD_WAIT_9"),
            Err(InvocationError::Io(io::ErrorKind::ConnectionReset.into())),
            rpc(500, "INTERNAL"),
        ]
    };
    // By id, and through the message.
    for known in [true, false] {
        for (i, failure) in failures().into_iter().enumerate() {
            let mock = Mock::new([failure]);
            if known {
                cache(&*mock.session, &[sender_user(5).into()], &[])
                    .await
                    .unwrap();
            }
            let start = tokio::time::Instant::now();
            let error = mock.backup().sender(chat().id, 8, 5).await.unwrap_err();
            assert_eq!(matches!(error, Error::Flood { seconds: 9, .. }), i == 0);
            assert_eq!(start.elapsed(), Duration::ZERO);
            assert_eq!(mock.sent.lock().unwrap().len(), 1);
        }
    }
}

// The lookup shares the account's connection. While its request is open, and
// after Telegram refused it with a flood wait, history goes on at once.
#[tokio::test(start_paused = true)]
async fn a_sender_request_delays_no_other_read() {
    struct Busy(Mock);
    impl Wire for Busy {
        fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, Response> {
            let users = tl::functions::users::GetUsers::CONSTRUCTOR_ID;
            if body[..4] == users.to_le_bytes() {
                // Telegram answers this one only after a while.
                return Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    rpc(420, "FLOOD_WAIT_3000")
                });
            }
            self.0.send(dc, body)
        }
    }
    let busy = Busy(Mock::new([messages(vec![]), messages(vec![])]));
    cache(&*busy.0.session, &[sender_user(5).into()], &[])
        .await
        .unwrap();
    let backup = Backup {
        wire: &busy,
        ..busy.0.backup()
    };
    let start = tokio::time::Instant::now();
    let lookup = backup.sender(chat().id, 8, 5);
    tokio::pin!(lookup);
    tokio::select! {
        biased;
        _ = &mut lookup => unreachable!(),
        page = backup.history(chat(), 3, None, 10) => drop(page.unwrap()),
    }
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert!(matches!(lookup.await, Err(Error::Flood { .. })));
    let refused = start.elapsed();
    backup.history(chat(), 3, None, 10).await.unwrap();
    assert_eq!(start.elapsed(), refused);
}

// Telethon reads a message outside a channel by its id alone
// (`get_messages(None, ids=...)`), so a short update, which carries no peers,
// is enough. A channel needs its own access hash.
#[tokio::test]
async fn only_a_channel_must_be_known_to_read_the_sender_from_a_message() {
    let reply = Messages::Messages(t::messages::Messages {
        messages: vec![],
        topics: vec![],
        chats: vec![],
        users: vec![sender_user(5).into()],
    });
    let mock = Mock::new([Ok(reply.to_bytes())]);
    let private = PeerId::user(9).unwrap();
    let user = mock.backup().sender(private, 8, 5).await.unwrap();
    assert_eq!(user.map(|u| u.id), Some(5));
    let request: messages::GetMessages = mock.request(0);
    assert_eq!(request.id, [t::InputMessageId { id: 8 }.into()]);

    let mock = Mock::new([]);
    let channel = PeerId::channel(2).unwrap();
    assert_eq!(mock.backup().sender(channel, 8, 5).await.unwrap(), None);
    assert!(mock.sent.lock().unwrap().is_empty());
}

// A message sent as a channel names only its id. Telethon asks
// channels.getChannels with the stored access hash.
#[tokio::test]
async fn a_channels_title_is_fetched_once_with_its_access_hash() {
    let channel = |id: i64| -> enums::Chat {
        // Flags (access_hash), flags2, id, hash, title, photo and date.
        let mut bytes = (1_i32 << 13).to_bytes();
        bytes.extend(0_i32.to_bytes());
        bytes.extend(id.to_bytes());
        bytes.extend(77_i64.to_bytes());
        bytes.extend("Demo News".to_owned().to_bytes());
        bytes.extend(enums::ChatPhoto::Empty.to_bytes());
        bytes.extend(40_i32.to_bytes());
        t::Channel::from_bytes(&bytes).unwrap().into()
    };
    let reply = |chats| -> Response {
        Ok(enums::messages::Chats::Chats(t::messages::Chats { chats }).to_bytes())
    };
    let forbidden = t::ChannelForbidden {
        broadcast: true,
        megagroup: false,
        monoforum: false,
        id: 12,
        access_hash: 77,
        title: "Closed News".into(),
        until_date: None,
    };
    let marked = -1_000_000_000_012;
    let mock = Mock::new([
        reply(vec![channel(12)]),
        reply(vec![]),
        rpc(400, "CHANNEL_PRIVATE"),
        rpc(420, "FLOOD_WAIT_9"),
        reply(vec![forbidden.into()]),
    ]);
    // Without an access hash no request goes out.
    assert_eq!(mock.backup().title(marked).await.unwrap(), None);
    assert!(mock.sent.lock().unwrap().is_empty());
    cache(&*mock.session, &[], &[channel(12)]).await.unwrap();
    let title = mock.backup().title(marked).await.unwrap();
    assert_eq!(title.as_deref(), Some("Demo News"));
    let request: tl::functions::channels::GetChannels = mock.request(0);
    let expected = t::InputChannel {
        channel_id: 12,
        access_hash: 77,
    };
    assert_eq!(request.id, [expected.into()]);
    for sent in 2..=4 {
        let error = mock.backup().title(marked).await.unwrap_err();
        assert!(match sent {
            2 => matches!(error, Error::Reply(_)),
            3 => matches!(error, Error::Rpc { code: 400, .. }),
            _ => matches!(error, Error::Flood { seconds: 9, .. }),
        });
        assert_eq!(mock.sent.lock().unwrap().len(), sent);
    }
    // As in 9.x, a channel that is closed to the account still has its title.
    let title = mock.backup().title(marked).await.unwrap();
    assert_eq!(title.as_deref(), Some("Closed News"));
}

/// The numbers of a wait are random. Compare the words around them.
fn without_times(lines: Vec<String>) -> Vec<String> {
    let number = |c: char| c.is_ascii_digit() || c == '.';
    let word = |word: &str| match word.split_once("jitter=") {
        Some((start, _)) => format!("{start}jitter=#s)"),
        None if word.ends_with('s') && word[..word.len() - 1].chars().all(number) => "#s".into(),
        None => word.to_owned(),
    };
    let line = |line: String| line.split(' ').map(word).collect::<Vec<_>>().join(" ");
    lines.into_iter().map(line).collect()
}

fn lost() -> Response {
    Err(InvocationError::Io(std::io::Error::other("10.0.0.1:443")))
}

// 9.x: telegram_backup.py:517-548.
#[tokio::test(start_paused = true)]
async fn each_flood_wait_of_a_call_is_logged_with_its_end() {
    let log = ta_say::capture();
    let mock = Mock::new([
        rpc(420, "FLOOD_WAIT_1"),
        rpc(420, "FLOOD_WAIT_7"),
        rpc(420, "FLOOD_WAIT_7"),
        rpc(420, "FLOOD_WAIT_3601"),
    ]);
    let policy = Retry {
        retries: 2,
        ..Default::default()
    };
    let backup = mock.backup().with_retry(policy);
    assert!(backup.dialog_filters().await.is_err());
    assert!(backup.dialog_filters().await.is_err());
    let expected = [
        "WARNING - telegram_archive.telegram_backup - FloodWait: sleeping 2.00s (wait=1s, backoff=2s, jitter=0.00s) before retrying get_dialog_filters (retry=1/2)",
        "WARNING - telegram_archive.telegram_backup - FloodWait: sleeping 7.00s (wait=7s, backoff=4s, jitter=0.00s) before retrying get_dialog_filters (retry=2/2)",
        "ERROR - telegram_archive.telegram_backup - FloodWait: exceeded 2 retries on get_dialog_filters, giving up",
        "ERROR - telegram_archive.telegram_backup - FloodWait: required wait 3601s exceeds MAX_FLOOD_WAIT_SECONDS=3600 on get_dialog_filters",
    ];
    assert_eq!(log.take(), expected);
}

// 9.x: telegram_backup.py:478-482, 579-601. No line carries the address.
#[tokio::test(start_paused = true)]
async fn a_lost_connection_is_logged_once_and_so_is_its_return() {
    let log = ta_say::capture();
    let mock = Mock::new([
        lost(),
        lost(),
        Ok(t::messages::DialogFilters {
            tags_enabled: false,
            filters: vec![],
        }
        .into())
        .map(|r: enums::messages::DialogFilters| r.to_bytes()),
        rpc(500, "RPC_CALL_FAIL"),
        lost(),
    ]);
    let policy = Retry {
        retries: 2,
        ..Default::default()
    };
    mock.backup()
        .with_retry(policy)
        .dialog_filters()
        .await
        .unwrap();
    let expected = [
        "WARNING - telegram_archive.telegram_backup - Transient Error (ConnectionError): sleeping 2.00s before retrying get_dialog_filters (retry=1/2): Telegram connection interrupted",
        "WARNING - telegram_archive.telegram_backup - Connection is down — reconnecting before retrying get_dialog_filters",
        "WARNING - telegram_archive.telegram_backup - Transient Error (ConnectionError): sleeping 4.00s before retrying get_dialog_filters (retry=2/2): Telegram connection interrupted",
        "INFO - telegram_archive.telegram_backup - Reconnected to Telegram before retrying get_dialog_filters",
    ];
    assert_eq!(log.take(), expected);
    let policy = Retry {
        retries: 1,
        ..policy
    };
    let failed = mock.backup().with_retry(policy).dialog_filters().await;
    assert!(failed.is_err());
    let expected = [
        "WARNING - telegram_archive.telegram_backup - Transient Error (ServerError): sleeping 2.00s before retrying get_dialog_filters (retry=1/1): Telegram RPC 500: RPC_CALL_FAIL",
        "ERROR - telegram_archive.telegram_backup - Transient Error: exceeded 1 retries on get_dialog_filters, giving up: Telegram connection interrupted",
    ];
    assert_eq!(log.take(), expected);
}

// 9.x: telegram_backup.py:726-782.
#[tokio::test(start_paused = true)]
async fn the_history_hides_only_a_first_short_wait() {
    let log = ta_say::capture();
    let mock = Mock::new([
        rpc(420, "FLOOD_WAIT_9"),
        rpc(420, "FLOOD_WAIT_9"),
        messages(vec![]),
        rpc(420, "FLOOD_WAIT_10"),
        lost(),
        rpc(420, "FLOOD_WAIT_3601"),
        rpc(420, "FLOOD_WAIT_9"),
    ]);
    let policy = Retry {
        retries: 3,
        ..Default::default()
    };
    let backup = mock.backup().with_retry(policy);
    backup.history(chat(), 41, None, 10).await.unwrap();
    assert!(backup.history(chat(), 41, None, 10).await.is_err());
    let none = Retry {
        retries: 0,
        ..Default::default()
    };
    let backup = mock.backup().with_retry(none);
    assert!(backup.history(chat(), 41, None, 10).await.is_err());
    let expected = [
        "WARNING - telegram_archive.telegram_backup - FloodWait: sleeping 9.00s (wait=9s, backoff=4s, jitter=0.00s) before resuming (last_msg_id=41, retry=2/3)",
        "WARNING - telegram_archive.telegram_backup - FloodWait: sleeping 10.00s (wait=10s, backoff=2s, jitter=0.00s) before resuming (last_msg_id=41, retry=1/3)",
        "WARNING - telegram_archive.telegram_backup - Transient Error (ConnectionError): sleeping 4.00s before resuming iteration (retry=2/3): Telegram connection interrupted",
        "WARNING - telegram_archive.telegram_backup - Connection is down — reconnecting before retrying iter_messages",
        "ERROR - telegram_archive.telegram_backup - FloodWait: required wait 3601s exceeds MAX_FLOOD_WAIT_SECONDS=3600; aborting (last_msg_id=41)",
        "ERROR - telegram_archive.telegram_backup - FloodWait: exceeded 0 retries without progress, giving up (last_msg_id=41)",
    ];
    assert_eq!(log.take(), expected);
}

/// connection.py:454 and telegram_backup.py:5120.
#[tokio::test(start_paused = true)]
async fn the_self_lookup_and_a_transfer_have_the_logger_and_name_of_9x() {
    let log = ta_say::capture();
    let own = Ok(vec![enums::User::from(sender_user(5))].to_bytes());
    let flood = || rpc(420, "FLOOD_WAIT_5");
    let mock = Mock::new([flood(), own, flood(), rpc(400, "X"), flood(), rpc(400, "X")]);
    assert_eq!(mock.backup().get_me().await.unwrap().len(), 1);
    let part = tl::functions::upload::GetFile {
        precise: false,
        cdn_supported: false,
        location: enums::InputFileLocation::InputTakeoutFileLocation,
        offset: 0,
        limit: 4096,
    };
    assert!(mock.backup().read(&part).await.is_err());
    let media = mock.backup().with_short_floods(1);
    assert!(media.read(&part).await.is_err());
    let line = |logger, name| {
        format!(
            "WARNING - telegram_archive.{logger} - FloodWait: sleeping 5.00s (wait=5s, backoff=2s, jitter=0.00s) before retrying {name} (retry=1/5)"
        )
    };
    let expected = [
        line("connection", "get_me"),
        line("telegram_backup", "download_media"),
        line("telegram_backup", "_fetch_media_bytes_bounded"),
    ];
    assert_eq!(log.take(), expected);
}

// 9.x absorbs short waits inside Telethon, whose INFO lines are hidden. A
// single attempt is reported by its caller.
#[tokio::test(start_paused = true)]
async fn absorbed_waits_and_single_attempts_are_silent() {
    let log = ta_say::capture();
    let mock = Mock::new([
        rpc(420, "FLOOD_WAIT_60"),
        messages(vec![]),
        rpc(420, "FLOOD_WAIT_60"),
        rpc(420, "FLOOD_WAIT_61"),
    ]);
    let short = mock.backup().with_short_floods(60);
    short.history(chat(), 3, None, 10).await.unwrap();
    let once = mock.backup().with_retry(Retry::ONCE);
    assert!(once.dialog_filters().await.is_err());
    assert_eq!(log.take(), Vec::<String>::new());
    // A pass that leaves a long wait to a later run does not name the setting.
    let pass = mock.backup().with_retry(Retry {
        max_wait: Duration::from_secs(60),
        ..Default::default()
    });
    assert!(pass.dialog_filters().await.is_err());
    let expected = [
        "WARNING - telegram_archive.telegram_backup - FloodWait: required wait 61s exceeds the 60s that this pass waits on get_dialog_filters, leaving it for later",
    ];
    assert_eq!(log.take(), expected);
}

// Two to eight parts of one file wait at the same time.
#[tokio::test(start_paused = true)]
async fn parts_that_wait_together_log_one_wait() {
    let log = ta_say::capture();
    let mut replies: Vec<_> = (0..4).map(|_| rpc(420, "FLOOD_WAIT_30")).collect();
    replies.extend((0..4).map(|_| lost()));
    let mock = Mock::new(replies);
    let backup = mock.backup().with_retry(Retry {
        retries: 1,
        ..Default::default()
    });
    let read = || backup.dialog_filters();
    let parts = crate::retry::together(async { tokio::join!(read(), read(), read(), read()) });
    let (a, b, c, d) = parts.await;
    assert!([a, b, c, d].iter().all(Result::is_err));
    let lines = without_times(log.take());
    let waits = lines.iter().filter(|l| l.contains("sleeping")).count();
    assert_eq!(waits, 1, "{lines:?}");
}

// A wait without a line, or with one of another kind, hides no lost connection.
#[tokio::test(start_paused = true)]
async fn a_flood_wait_of_one_part_hides_no_lost_connection_of_another() {
    let answer = || {
        let filters = t::messages::DialogFilters {
            tags_enabled: false,
            filters: vec![],
        };
        Ok(enums::messages::DialogFilters::from(filters).to_bytes())
    };
    for (flood, own_line) in [("FLOOD_WAIT_5", 0), ("FLOOD_WAIT_30", 1)] {
        let log = ta_say::capture();
        let mock = Mock::new([rpc(420, flood), lost(), answer(), answer()]);
        let backup = mock.backup().with_short_floods(10);
        let read = || backup.dialog_filters();
        let (a, b) = crate::retry::together(async { tokio::join!(read(), read()) }).await;
        assert!(a.is_ok() && b.is_ok());
        let mut lines = log.take();
        let floods = lines.iter().filter(|l| l.contains("FloodWait")).count();
        assert_eq!(floods, own_line, "{lines:?}");
        lines.retain(|l| !l.contains("FloodWait"));
        let expected = [
            "WARNING - telegram_archive.telegram_backup - Transient Error (ConnectionError): sleeping 2.00s before retrying get_dialog_filters (retry=1/5): Telegram connection interrupted",
            "WARNING - telegram_archive.telegram_backup - Connection is down — reconnecting before retrying get_dialog_filters",
            "INFO - telegram_archive.telegram_backup - Reconnected to Telegram before retrying get_dialog_filters",
        ];
        assert_eq!(lines, expected, "{flood}");
    }
}

/// The text for a log names no path and no words that Telegram chose.
#[test]
fn a_described_error_holds_no_path_and_no_text_of_telegram() {
    let held = || Error::StoreHeld("/home/secret/one.session".into());
    let rpc = |name: &str| Error::Rpc {
        code: 400,
        name: name.into(),
        value: None,
    };
    let candidate = |source| Error::SessionCandidate {
        path: "/home/secret/one.session".into(),
        source: Box::new(source),
    };
    for (error, expected) in [
        (held(), "the session file is in use"),
        (candidate(held()), "the session file is in use"),
        (candidate(Error::MissingStore), "no account store found"),
        (
            Error::File(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "/home/secret",
            )),
            "I/O error (NotFound)",
        ),
        (rpc("PEER_ID_INVALID"), "Telegram RPC 400: PEER_ID_INVALID"),
        (rpc("EXAMPLE_PERSON"), "Telegram RPC 400"),
        (rpc("PEER_ID"), "Telegram RPC 400"),
        (rpc("secret words"), "Telegram RPC 400"),
    ] {
        assert_eq!(error.describe(), expected);
    }
}
