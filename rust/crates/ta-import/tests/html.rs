use std::fs;
use ta_import::{media::Media, *};
use tempfile::tempdir;

const KEY: ChatKey = ChatKey {
    account_id: 2,
    chat_id: -7,
};
const HEADER: &str = r#"<div class="page_header"><div class="text bold">Café</div></div>"#;
const PHOTO: &str = r#"<a class="photo_wrap" href="photo.gif"><img width="80"></a>"#;

fn options() -> Options {
    Options {
        account_id: KEY.account_id,
        chat_id_override: Some(KEY.chat_id),
        batch_size: 2,
        ..Default::default()
    }
}

fn message(id: i64, content: &str) -> String {
    format!(
        r#"<div class="message default" id="message{id}"><div class="body">
        <div class="date" title="15.01.2024 10:00:00 UTC+02:00"></div>
        {content}</div></div>"#
    )
}

#[test]
fn json_wins_even_when_invalid_and_needs_no_html_override() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut db = MemoryStore::default();
    fs::write(root.join("messages.html"), message(1, "")).unwrap();
    fs::write(root.join("result.json"), "{").unwrap();
    assert!(matches!(
        import(&mut db, root, root, &options()),
        Err(Error::Json(_))
    ));
    assert!(db.chats.is_empty());
    fs::write(root.join("messages.html"), [0xff]).unwrap();
    fs::write(root.join("result.json"), r#"{"id":8,"messages":[]}"#).unwrap();
    let summary = import(&mut db, root, root, &Options::default()).unwrap();
    assert_eq!(summary.details[0].chat_id, 8);
}

#[test]
fn require_nonzero_override_before_decoding_and_report_unreadable_pages() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut db = MemoryStore::default();
    // Desktop never writes messages1.html, so it is not a page.
    fs::write(root.join("messages1.html"), HEADER).unwrap();
    fs::write(root.join("messages3.html"), [0xff]).unwrap();
    assert!(matches!(
        import(&mut db, root, root, &options()),
        Err(Error::MissingExport)
    ));
    fs::write(root.join("messages2.html"), message(1, "")).unwrap();
    for dry_run in [false, true] {
        for chat_id_override in [None, Some(0)] {
            let opts = Options {
                dry_run,
                chat_id_override,
                ..options()
            };
            let error = import(&mut db, root, root, &opts).unwrap_err();
            assert!(matches!(error, Error::MissingId));
            assert!(error.to_string().contains("--chat-id"));
        }
    }
    assert!(db.chats.is_empty());
    let summary = import(&mut db, root, root, &options()).unwrap();
    assert_eq!(summary.total_messages, 1);
    assert_eq!(
        summary.warnings,
        [
            "messages.html is missing from the export",
            "messages3.html could not be read"
        ]
    );
    assert!(db.sync.is_empty());
    assert!(db.metadata.is_empty());
}

#[test]
fn page_two_can_start_a_chat_and_later_pages_still_count() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut db = MemoryStore::default();
    fs::create_dir(root.join("result.json")).unwrap();
    fs::write(root.join("messages1.html"), [0xff]).unwrap();
    fs::write(root.join("messages2.html"), HEADER).unwrap();
    fs::write(root.join("messages4.html"), [0xff]).unwrap();
    let summary = import(&mut db, root, root, &options()).unwrap();
    assert_eq!((summary.chats_imported, summary.total_messages), (1, 0));
    assert_eq!(summary.details[0].skipped_messages, 3);
    assert_eq!(
        summary.warnings,
        [
            "messages.html is missing from the export",
            "messages3.html is missing from the export",
            "messages4.html could not be read"
        ]
    );
    assert_eq!(summary.details[0].chat_id, KEY.chat_id);
    assert_eq!(db.chats[&KEY].0, None);
    assert_eq!(db.chats[&KEY].1.title.as_deref(), Some("Café"));
    assert!(db.sync.is_empty());
    assert!(db.metadata.is_empty());
}

#[cfg(unix)]
#[test]
fn symlinked_pages_are_unreadable_and_later_pages_still_count() {
    use std::os::unix::fs::symlink;
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut db = MemoryStore::default();
    fs::write(root.join("other"), [0xff]).unwrap();
    for name in ["result.json", "messages.html", "messages3.html"] {
        symlink("other", root.join(name)).unwrap();
    }
    fs::write(root.join("messages4.html"), [0xff]).unwrap();
    assert!(matches!(
        import(&mut db, root, root, &options()),
        Err(Error::MissingExport)
    ));
    fs::write(root.join("messages2.html"), message(8, "")).unwrap();
    let summary = import(&mut db, root, root, &options()).unwrap();
    assert_eq!(summary.total_messages, 1);
    assert_eq!(summary.warnings.len(), 3);
    assert_eq!(summary.details[0].chat_name.as_deref(), Some("Unknown"));
    assert!(db.sync.is_empty());
}

// Fail on any JSON checkpoint access, including reads of unrelated keys.
// Leaving the archive absent also forbids all storage calls during preview.
#[derive(Default)]
struct HtmlStore {
    archive: Option<MemoryStore>,
    batches: Vec<Vec<i64>>,
    fail_batch: Option<usize>,
}

impl HtmlStore {
    fn db(&mut self) -> &mut MemoryStore {
        self.archive
            .as_mut()
            .expect("storage access during preview")
    }
}

impl Storage for HtmlStore {
    fn metadata(&mut self, _: &str) -> Result<Option<String>> {
        panic!("HTML read JSON progress")
    }
    fn set_metadata(&mut self, _: &str, _: &str) -> Result<()> {
        panic!("HTML wrote JSON progress")
    }
    fn has_messages(&mut self, key: ChatKey) -> Result<bool> {
        self.db().has_messages(key)
    }
    fn chat_names(&mut self, key: ChatKey) -> Result<Option<Names>> {
        self.db().chat_names(key)
    }
    fn upsert_chat(&mut self, key: ChatKey, patch: ChatPatch) -> Result<()> {
        self.db().upsert_chat(key, patch)
    }
    fn user_names(&mut self, _: i64) -> Result<Option<Names>> {
        panic!("HTML has no numeric sender IDs")
    }
    fn set_first_name(&mut self, _: i64, _: &str) -> Result<()> {
        panic!("HTML cannot supply user identities")
    }
    fn upsert_messages(&mut self, key: ChatKey, rows: Vec<Message>) -> Result<()> {
        self.batches.push(rows.iter().map(|row| row.id).collect());
        if self.fail_batch == Some(self.batches.len()) {
            return Err(Error::Storage("interrupted batch".into()));
        }
        self.db().upsert_messages(key, rows)
    }
    fn media_rows(&mut self, key: ChatKey, id: i64) -> Result<Vec<Media>> {
        self.db().media_rows(key, id)
    }
    fn upsert_media(&mut self, key: ChatKey, row: Media) -> Result<()> {
        self.db().upsert_media(key, row)
    }
    fn publish_media(&mut self, key: ChatKey, row: Media) -> Result<bool> {
        self.db().publish_media(key, row)
    }
    fn advance_sync(&mut self, key: ChatKey, id: i64) -> Result<()> {
        self.db().advance_sync(key, id)
    }
}

#[test]
fn pages_are_one_ordered_stream_of_batches_with_shared_sender_and_sync() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut store = HtmlStore {
        archive: Some(MemoryStore::default()),
        ..Default::default()
    };
    let first = message(
        1,
        r#"<div class="from_name">Sender</div><div class="text">Hi<br>there</div>"#,
    );
    fs::write(root.join("messages.html"), format!("{HEADER}{first}")).unwrap();
    for id in 2..=10 {
        fs::write(root.join(format!("messages{id}.html")), message(id, "")).unwrap();
    }
    let reply = message(
        11,
        r#"<div class="reply_to"><a href="messages.html#go_to_message1">reply</a></div>
        <div class="forwarded"><div class="from_name">Source</div></div>"#,
    );
    fs::write(root.join("messages11.html"), reply).unwrap();
    let summary = import(&mut store, root, root, &options()).unwrap();
    assert_eq!(
        store.batches,
        [
            vec![1, 2],
            vec![3, 4],
            vec![5, 6],
            vec![7, 8],
            vec![9, 10],
            vec![11]
        ]
    );
    assert_eq!((summary.chats_imported, summary.total_messages), (1, 11));
    assert_eq!(summary.details[0].chat_name.as_deref(), Some("Café"));
    let db = store.db();
    let first = &db.messages[&KEY][&1];
    assert_eq!(first.text, "Hi\nthere");
    assert_eq!(first.date.hour(), 8);
    let last = &db.messages[&KEY][&11];
    assert_eq!(last.sender_name.as_deref(), Some("Sender"));
    assert_eq!((last.sender_id, last.is_outgoing), (None, None));
    assert_eq!(last.reply_to_msg_id, Some(1));
    assert_eq!(last.raw_data["forward_from_name"], "Source");
    assert_eq!(db.sync[&KEY].last_message_id, 11);
}

#[test]
fn interrupted_html_requires_merge_and_preserves_captured_identity() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut store = HtmlStore {
        archive: Some(MemoryStore::default()),
        fail_batch: Some(2),
        ..Default::default()
    };
    let names = Names {
        first_name: Some("Captured".into()),
        ..Default::default()
    };
    store
        .db()
        .chats
        .insert(KEY, (Some("private"), names.clone()));
    let rows = [
        HEADER.to_owned(),
        message(1, ""),
        message(2, ""),
        message(3, ""),
    ];
    fs::write(root.join("messages.html"), rows.concat()).unwrap();
    let mut opts = options();
    assert!(matches!(
        import(&mut store, root, root, &opts),
        Err(Error::Storage(_))
    ));
    assert_eq!(store.db().messages[&KEY].len(), 2);
    assert!(store.db().sync.is_empty());
    let old = store
        .db()
        .messages
        .get_mut(&KEY)
        .unwrap()
        .get_mut(&1)
        .unwrap();
    old.is_outgoing = Some(true);
    old.sender_id = Some(4);
    old.text = "Captured text".into();
    for _ in 0..2 {
        assert!(matches!(
            import(&mut store, root, root, &opts),
            Err(Error::AlreadyImported)
        ));
    }
    opts.merge = true;
    let summary = import(&mut store, root, root, &opts).unwrap();
    assert_eq!(summary.total_messages, 3);
    let db = store.db();
    assert_eq!(db.chats[&KEY], (Some("private"), names));
    let merged = &db.messages[&KEY][&1];
    assert_eq!(merged.text, "Captured text");
    assert_eq!(
        (merged.is_outgoing, merged.sender_id),
        (Some(true), Some(4))
    );
    assert_eq!(db.sync[&KEY].message_count, 3);
}

#[test]
fn preview_skip_and_real_copy_share_validation_and_keep_accounts_separate() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let media = root.join("media");
    let mut store = HtmlStore::default();
    let rows = [
        message(1, PHOTO),
        message(2, r#"<a class="photo_wrap" href="missing.gif"></a>"#),
        message(3, r#"<a class="photo_wrap" href="../outside.gif"></a>"#),
        message(4, PHOTO).replace("15.01.2024", "31.02.2024"),
    ];
    fs::write(root.join("messages.html"), rows.concat()).unwrap();
    let bytes = b"GIF89a\x02\x00\x03\x00";
    fs::write(root.join("photo.gif"), bytes).unwrap();
    let mut opts = Options {
        dry_run: true,
        ..options()
    };
    let preview = import(&mut store, root, &media, &opts).unwrap();
    assert_eq!((preview.total_messages, preview.total_media), (3, 1));
    assert_eq!(preview.details[0].skipped_messages, 1);
    assert_eq!(preview.details[0].skipped_media, 2);
    assert!(!media.exists());

    store.archive = Some(MemoryStore::default());
    opts.dry_run = false;
    opts.skip_media = true;
    let skipped = import(&mut store, root, &media, &opts).unwrap();
    assert_eq!((skipped.total_messages, skipped.total_media), (3, 0));
    assert_eq!(skipped.details[0].skipped_media, 0);
    assert!(!media.exists());
    opts.skip_media = false;
    opts.merge = true;
    assert_eq!(import(&mut store, root, &media, &opts).unwrap(), preview);
    let photo = store.db().media[&(KEY, 1)][0].clone();
    assert_eq!((photo.width, photo.height), (Some(2), Some(3)));
    assert_eq!(photo.kind, "photo");
    assert_eq!(photo.id, "import_-7_1");
    assert_eq!(fs::read(media.join(&photo.file_path)).unwrap(), bytes);

    let other = ChatKey {
        account_id: DEFAULT_ACCOUNT_ID,
        ..KEY
    };
    fs::write(root.join("photo.gif"), b"different").unwrap();
    opts.account_id = other.account_id;
    opts.merge = false;
    assert_eq!(import(&mut store, root, &media, &opts).unwrap(), preview);
    let db = store.db();
    let other_photo = &db.media[&(other, 1)][0];
    assert_ne!(other_photo.file_path, photo.file_path);
    assert_eq!(
        fs::read(media.join(&other_photo.file_path)).unwrap(),
        b"different"
    );
    assert_eq!(fs::read(media.join(&photo.file_path)).unwrap(), bytes);
    assert_eq!(db.messages.len(), 2);
    assert_eq!(db.sync.len(), 2);
}

#[test]
fn html_merge_leaves_pending_json_media_replay_intact() {
    let json = tempdir().unwrap();
    let html = tempdir().unwrap();
    let media = json.path().join("media");
    let mut db = MemoryStore::default();
    let opts = Options {
        chat_id_override: Some(9),
        ..options()
    };
    // The name rule can also occur in JSON. Only the selected control
    // determines which imports may use the account's recovery marker.
    fs::write(
        json.path().join("result.json"),
        r#"{"id":9,"type":"html_export","messages":[{"id":1,"date_unixtime":0,"file":"later.bin"}]}"#,
    ).unwrap();
    import(&mut db, json.path(), &media, &opts).unwrap();
    let pending = db.metadata.clone();
    assert!(!pending[&marker_key(opts.account_id)].is_empty());

    fs::write(html.path().join("messages.html"), message(2, PHOTO)).unwrap();
    let merge = Options {
        merge: true,
        ..opts.clone()
    };
    let summary = import(&mut db, html.path(), &media, &merge).unwrap();
    assert_eq!(summary.total_messages, 1);
    assert_eq!(summary.details[0].skipped_media, 1);
    assert_eq!(db.metadata, pending);

    fs::write(json.path().join("later.bin"), b"ready").unwrap();
    let retry = import(&mut db, json.path(), &media, &opts).unwrap();
    assert_eq!((retry.total_messages, retry.total_media), (0, 1));
    assert!(db.metadata[&marker_key(opts.account_id)].is_empty());
}

#[test]
fn day_separators_and_non_positive_ids_do_not_block_the_cursor() {
    // Desktop puts an undated service row with a negative ID before each day.
    let separator = |id: i64| {
        format!(
            r#"<div class="message service" id="message-{id}">
            <div class="body details">15 January 2024</div></div>"#
        )
    };
    let dated = r#"<div class="message service" id="message-3"><div class="body details">
        <div class="date" title="15.01.2024 09:00:00"></div>Day</div></div>"#;
    let invalid = message(2, "").replace("15.01.2024", "31.02.2024");
    // A separator is never a message, even with a body and a valid date.
    for (rows, accepted, skipped, cursor) in [
        (
            vec![
                separator(1),
                message(1, ""),
                message(2, ""),
                separator(2),
                dated.to_owned(),
                message(3, ""),
            ],
            3,
            0,
            Some(3),
        ),
        // A rejected positive ID inside the range still holds the cursor.
        (
            vec![separator(1), message(1, ""), invalid, message(3, "")],
            2,
            1,
            None,
        ),
        // A dated non-positive row does not prove that the head is present.
        (
            vec![dated.to_owned(), message(2, ""), message(3, "")],
            2,
            0,
            None,
        ),
    ] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut store = HtmlStore {
            archive: Some(MemoryStore::default()),
            ..Default::default()
        };
        fs::write(
            root.join("messages.html"),
            format!("{HEADER}{}", rows.concat()),
        )
        .unwrap();
        let summary = import(&mut store, root, root, &options()).unwrap();
        assert_eq!(summary.total_messages, accepted);
        assert_eq!(summary.details[0].skipped_messages, skipped);
        let db = store.db();
        assert_eq!(db.messages[&KEY].len(), accepted);
        assert!(db.messages[&KEY].keys().all(|id| *id > 0));
        match cursor {
            Some(last) => assert_eq!(
                db.sync[&KEY],
                SyncStatus {
                    last_message_id: last,
                    message_count: accepted
                }
            ),
            None => assert!(db.sync.is_empty()),
        }
    }
}

#[test]
fn desktop_5_attachments_keep_their_file_duration_and_round_video_kind() {
    // Telegram Desktop 5 writes the attachment link on the .media element
    // itself and the duration in its status line.
    let attachment = |kind: &str, href: &str, status: &str| {
        format!(
            r#"<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link {kind}" href="{href}">
            <div class="fill pull_left"></div><div class="body"><div class="title bold">Title</div>
            <div class="description">Performer</div><div class="status details">{status}</div></div></a></div>"#
        )
    };
    let rows = [
        message(
            1,
            &attachment(
                "media_voice_message",
                "voice_messages/audio_1.ogg",
                "00:07, 12.3 KB",
            ),
        ),
        message(
            2,
            &attachment("media_audio_file", "files/song.mp3", "03:25, 4.1 MB"),
        ),
        message(3, &attachment("media_file", "files/report.pdf", "12.3 KB")),
        message(
            4,
            &attachment(
                "media_video",
                "round_video_messages/file_1.mp4",
                "00:05, 300.0 KB",
            ),
        ),
    ];
    let dir = tempdir().unwrap();
    let root = dir.path();
    let media = root.join("media");
    fs::write(
        root.join("messages.html"),
        format!("{HEADER}{}", rows.concat()),
    )
    .unwrap();
    for path in [
        "voice_messages/audio_1.ogg",
        "files/song.mp3",
        "files/report.pdf",
        "round_video_messages/file_1.mp4",
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), path).unwrap();
    }
    let mut store = HtmlStore {
        archive: Some(MemoryStore::default()),
        ..Default::default()
    };
    let summary = import(&mut store, root, &media, &options()).unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (4, 4));
    let db = store.db();
    let row = |id: i64| {
        let row = &db.media[&(KEY, id)][0];
        (row.kind.as_str(), row.duration)
    };
    assert_eq!(row(1), ("voice", Some(7)));
    assert_eq!(row(2), ("audio", Some(205)));
    assert_eq!(row(3), ("document", None));
    assert_eq!(row(4), ("video_note", Some(5)));
}

#[test]
fn an_unreadable_message_block_holds_the_cursor() {
    let bodyless = r#"<div class="message default" id="message2"></div>"#;
    let unparsed = r#"<div class="message default" id="message2x"><div class="body">
        <div class="date" title="15.01.2024 10:00:00 UTC+02:00"></div></div></div>"#;
    // A day separator has a negative ID and still never holds the cursor.
    let separator = r#"<div class="message service" id="message-1"></div>"#;
    for (middle, skipped, cursor) in [
        (bodyless, 1, None),
        (unparsed, 1, None),
        (separator, 0, Some(3)),
    ] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let rows = [
            HEADER.to_owned(),
            message(1, ""),
            middle.to_owned(),
            message(3, ""),
        ];
        fs::write(root.join("messages.html"), rows.concat()).unwrap();
        let mut store = HtmlStore {
            archive: Some(MemoryStore::default()),
            ..Default::default()
        };
        let summary = import(&mut store, root, root, &options()).unwrap();
        assert_eq!(summary.total_messages, 2);
        assert_eq!(summary.details[0].skipped_messages, skipped);
        assert_eq!(store.db().sync.get(&KEY).map(|s| s.last_message_id), cursor);
    }
}

#[test]
fn every_page_after_a_gap_is_read_and_the_gap_holds_the_cursor() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("messages.html"),
        format!("{HEADER}{}", message(1, "")),
    )
    .unwrap();
    fs::write(root.join("messages3.html"), message(3, "")).unwrap();
    let mut store = HtmlStore {
        archive: Some(MemoryStore::default()),
        ..Default::default()
    };
    let summary = import(&mut store, root, root, &options()).unwrap();
    assert_eq!(summary.total_messages, 2);
    assert_eq!(summary.details[0].skipped_messages, 1);
    assert_eq!(summary.warnings.len(), 1);
    assert!(summary.warnings[0].contains("messages2.html"));
    let db = store.db();
    assert!(db.messages[&KEY].contains_key(&3));
    assert!(db.sync.is_empty());
}
