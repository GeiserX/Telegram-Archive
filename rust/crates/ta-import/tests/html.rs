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
        Err(Error::UnreadableExport)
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
        Err(Error::UnreadableExport)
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
    /// Rewrite this page right after the first batch commits.
    rewrite: Option<(std::path::PathBuf, String)>,
    /// Another writer sets this title right after the importer reads the
    /// names of the chat it created, or just before it replaces the
    /// placeholder title.
    rename: Option<&'static str>,
}

impl HtmlStore {
    fn rename_now(&mut self, key: ChatKey) {
        if let Some(title) = self.rename.take() {
            let patch = ChatPatch {
                title: Some(title.into()),
                ..Default::default()
            };
            self.db().upsert_chat(key, patch).unwrap();
        }
    }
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
    fn message_count(&mut self, key: ChatKey) -> Result<i64> {
        self.db().message_count(key)
    }
    fn chat_names(&mut self, key: ChatKey) -> Result<Option<Names>> {
        let names = self.db().chat_names(key)?;
        if names.is_some() {
            self.rename_now(key);
        }
        Ok(names)
    }
    fn upsert_chat(&mut self, key: ChatKey, patch: ChatPatch) -> Result<()> {
        self.db().upsert_chat(key, patch)
    }
    fn replace_placeholder_title(&mut self, key: ChatKey, old: &str, new: &str) -> Result<()> {
        // The other writer commits just before this step.
        self.rename_now(key);
        self.db().replace_placeholder_title(key, old, new)
    }
    fn user_names(&mut self, _: i64) -> Result<Option<Names>> {
        panic!("HTML has no numeric sender IDs")
    }
    fn set_first_name(&mut self, _: i64, _: &str) -> Result<()> {
        panic!("HTML cannot supply user identities")
    }
    fn upsert_messages(&mut self, key: ChatKey, rows: Vec<Message>) -> Result<Vec<i64>> {
        self.batches.push(rows.iter().map(|row| row.id).collect());
        if self.fail_batch == Some(self.batches.len()) {
            return Err(Error::Storage("interrupted batch".into()));
        }
        if let Some((path, page)) = self.rewrite.take() {
            fs::write(path, page).unwrap();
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
        <div class="forwarded body"><div class="from_name">Source</div></div>"#,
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
            Err(Error::AlreadyImported { .. })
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

// Markup below follows Telegram Desktop v5.0.0,
// Telegram/SourceFiles/export/output/export_output_html.cpp.

/// pushMessage (1374-1393): a message that starts a group carries the
/// userpic and a from_name line. A joined one has neither.
fn desktop(id: i64, sender: Option<&str>, inner: &str) -> String {
    let date = format!(
        r#"<div class="pull_right date details" title="15.01.2024 10:00:0{id} UTC+02:00">10:00</div>"#
    );
    let (class, userpic, name) = match sender {
        Some(name) => (
            "message default clearfix",
            r#"<div class="pull_left userpic_wrap"><div class="userpic userpic1" style="width: 42px; height: 42px"><div class="initials" style="line-height: 42px">A</div></div></div>"#,
            format!(r#"<div class="from_name">{name}</div>"#),
        ),
        None => ("message default clearfix joined", "", String::new()),
    };
    format!(
        r#"<div class="{class}" id="message{id}">{userpic}<div class="body">{date}{name}{inner}</div></div>"#
    )
}

/// pushGenericMedia (1574-1622).
fn generic(
    classes: &str,
    href: Option<&str>,
    title: &str,
    description: &str,
    status: &str,
) -> String {
    let open = match href {
        Some(href) => {
            format!(r#"<a class="media clearfix pull_left block_link {classes}" href="{href}">"#)
        }
        None => format!(r#"<div class="media clearfix pull_left {classes}">"#),
    };
    let close = if href.is_some() { "</a>" } else { "</div>" };
    let line = |class: &str, text: &str| {
        if text.is_empty() {
            String::new()
        } else {
            format!(r#"<div class="{class}">{text}</div>"#)
        }
    };
    format!(
        r#"<div class="media_wrap clearfix">{open}<div class="fill pull_left"></div><div class="body">{}{}{}</div>{close}</div>"#,
        line("title bold", title),
        line("description", description),
        line("status details", status),
    )
}

fn import_pages(pages: &[(&str, String)], files: &[&str]) -> (Summary, MemoryStore) {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for (name, body) in pages {
        fs::write(root.join(name), format!("{HEADER}{body}")).unwrap();
    }
    for path in files {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), path).unwrap();
    }
    let mut store = HtmlStore {
        archive: Some(MemoryStore::default()),
        ..Default::default()
    };
    let summary = import(&mut store, root, &root.join("media"), &options()).unwrap();
    (summary, store.archive.take().unwrap())
}

#[test]
fn desktop_5_forwards_keep_their_text_and_origin() {
    // 1403-1425: the forward's own userpic comes first, then
    // .forwarded.body with the origin, its date and via line, the reply,
    // the media and the text. A joined forward repeats no origin line.
    let first = desktop(
        1,
        Some("Ada"),
        r##"<div class="pull_left forwarded userpic_wrap"><div class="userpic userpic2"><div class="initials">N</div></div></div><div class="forwarded body"><div class="from_name">News <b>Desk</b> via @helperbot<span class="date details" title="01.01.2024 09:00:00 UTC+02:00"> 01.01.2024 09:00:00</span></div><div class="reply_to details">In reply to <a href="#go_to_message9" onclick="return GoToMessage(9)">this message</a></div><div class="text">Quoted <b>text</b></div></div>"##,
    );
    let joined = desktop(
        2,
        None,
        r#"<div class="forwarded body"><div class="text">More</div></div>"#,
    );
    let plain = desktop(3, None, r#"<div class="text">Own words</div>"#);
    let (_, db) = import_pages(&[("messages.html", [first, joined, plain].concat())], &[]);
    let rows = &db.messages[&KEY];
    assert_eq!(rows[&1].text, "Quoted text");
    assert_eq!(rows[&1].raw_data["forward_from_name"], "NewsDesk");
    assert_eq!(rows[&1].reply_to_msg_id, Some(9));
    assert_eq!(rows[&2].text, "More");
    assert_eq!(rows[&2].raw_data["forward_from_name"], "NewsDesk");
    assert_eq!(rows[&3].text, "Own words");
    assert!(rows[&3].raw_data.get("forward_from_name").is_none());
    for id in 1..=3 {
        assert_eq!(rows[&id].sender_name.as_deref(), Some("Ada"));
    }
}

#[test]
fn desktop_5_previews_and_fallbacks_keep_their_kind_and_duration() {
    let rows = [
        // pushAnimatedMedia (1703-1726). DocumentFolder puts a GIF that is
        // also a video file under video_files/.
        desktop(
            1,
            Some("Ada"),
            r#"<div class="media_wrap clearfix"><a class="animated_wrap clearfix pull_left" href="video_files/gif.mp4"><div class="video_play_bg"><div class="gif_play">GIF</div></div><img class="animated" style="width: 128px; height: 96px" src="video_files/gif.mp4_thumb.jpg"></a></div>"#,
        ),
        // pushVideoFileMedia (1760-1787).
        desktop(
            2,
            None,
            r#"<div class="media_wrap clearfix"><a class="video_file_wrap clearfix pull_left" href="video_files/clip.mp4"><div class="video_play_bg"><div class="video_play"></div></div><div class="video_duration">1:02</div><img class="video_file" style="width: 128px; height: 96px" src="video_files/clip.mp4_thumb.jpg"></a></div>"#,
        ),
        // pushStickerMedia's fallback (1638-1653) reuses media_photo.
        desktop(
            3,
            None,
            &generic(
                "media_photo",
                Some("stickers/sticker.webp"),
                "Sticker",
                "",
                "🙂",
            ),
        ),
        // pushStickerMedia (1655-1676).
        desktop(
            4,
            None,
            r#"<div class="media_wrap clearfix"><a class="sticker_wrap clearfix pull_left" href="stickers/other.webp"><img class="sticker" style="width: 128px; height: 128px" src="stickers/other.webp_thumb.png"></a></div>"#,
        ),
        // pushAnimatedMedia's fallback (1694-1701) under animations/.
        desktop(
            5,
            None,
            &generic(
                "media_video",
                Some("animations/loop.mp4"),
                "Animation",
                "",
                "1.2 MB",
            ),
        ),
        // prepareMediaData's video message (1995-2002).
        desktop(
            6,
            None,
            &generic(
                "media_video",
                Some("round_video_messages/r.mp4"),
                "Video message",
                "",
                "0:09",
            ),
        ),
        // pushPhotoMedia's fallback (1804-1816) stays a photo.
        desktop(
            7,
            None,
            &generic(
                "media_photo",
                Some("photos/photo.jpg"),
                "Photo",
                "",
                "1280x720",
            ),
        ),
    ];
    let (summary, db) = import_pages(
        &[("messages.html", rows.concat())],
        &[
            "video_files/gif.mp4",
            "video_files/clip.mp4",
            "stickers/sticker.webp",
            "stickers/other.webp",
            "animations/loop.mp4",
            "round_video_messages/r.mp4",
            "photos/photo.jpg",
        ],
    );
    assert_eq!(summary.total_media, 7);
    let row = |id: i64| {
        let row = &db.media[&(KEY, id)][0];
        (row.kind.as_str(), row.duration)
    };
    assert_eq!(row(1), ("animation", None));
    assert_eq!(row(2), ("video", Some(62)));
    assert_eq!(row(3), ("sticker", None));
    assert_eq!(row(4), ("sticker", None));
    assert_eq!(row(5), ("animation", None));
    assert_eq!(row(6), ("video_note", Some(9)));
    assert_eq!(row(7), ("photo", None));
}

#[test]
fn desktop_5_cards_keep_polls_places_contacts_and_calls() {
    let rows = [
        // pushPoll (1842-1888).
        desktop(
            1,
            Some("Ada"),
            r#"<div class="media_wrap clearfix"><div class="media_poll"><div class="question bold">Lunch?</div><div class="details">Final results</div><div class="answer">- Soup <span class="details">2 votes, chosen vote</span></div><div class="answer">- Salad <span class="details">1 vote</span></div><div class="answer">- None</div><div class="total details	">3 votes</div></div></div>"#,
        ),
        // prepareMediaData's location and live location (2039-2058).
        desktop(
            2,
            None,
            &generic(
                "media_location",
                Some("https://maps.google.com/maps?q=40.4,-3.7&ll=40.4,-3.7&z=16"),
                "Location",
                "",
                "40.4, -3.7",
            ),
        ),
        desktop(
            3,
            None,
            &generic("media_live_location", None, "Live location", "", ""),
        ),
        // The venue (2059-2072) keeps its coordinates only in the link.
        desktop(
            4,
            None,
            &generic(
                "media_venue",
                Some("https://maps.google.com/maps?q=28.1,-15.4&ll=28.1,-15.4&z=16"),
                "Museo",
                "Calle 1",
                "",
            ),
        ),
        // The contact (2031-2038). Its vCard is not an attachment.
        desktop(
            5,
            None,
            &generic(
                "media_contact",
                Some("contacts/contact_1.vcard"),
                "Bea Ruiz",
                "",
                "+34 600 000 000 - vCard",
            ),
        ),
        // The call (1944-1966) is a default message with a media_call card.
        desktop(
            6,
            None,
            &generic(
                "media_call success",
                None,
                "Ada",
                "",
                "Outgoing (12 seconds)",
            ),
        ),
        // A game (2073-2087) and an invoice (2088-2092) have no file.
        desktop(
            7,
            None,
            &generic(
                "media_game",
                Some("https://t.me/somebot?game=g"),
                "Game",
                "Play",
                "https://t.me/somebot?game=g",
            ),
        ),
        desktop(
            8,
            None,
            &generic("media_invoice", None, "Order", "Item", "€1.00"),
        ),
    ];
    let (summary, db) = import_pages(
        &[("messages.html", rows.concat())],
        &["contacts/contact_1.vcard"],
    );
    assert_eq!((summary.total_messages, summary.total_media), (8, 0));
    let rows = &db.messages[&KEY];
    let poll = &rows[&1].raw_data["poll"];
    assert_eq!(poll["question"], "Lunch?");
    assert_eq!(poll["closed"], true);
    assert_eq!(poll["answers"][0]["text"], "Soup");
    assert_eq!(poll["answers"][2]["text"], "None");
    assert_eq!(poll["results"]["total_voters"], 3);
    assert_eq!(poll["results"]["results"][0]["voters"], 2);
    assert_eq!(poll["results"]["results"][0]["chosen"], true);
    assert_eq!(poll["results"]["results"][1]["chosen"], false);
    assert_eq!(
        rows[&2].raw_data["geo"],
        serde_json::json!({"lat": 40.4, "long": -3.7})
    );
    assert_eq!(rows[&3].raw_data["geo"], serde_json::json!({}));
    assert_eq!(
        rows[&4].raw_data["venue"],
        serde_json::json!({"lat": 28.1, "long": -15.4, "title": "Museo", "address": "Calle 1"})
    );
    assert_eq!(
        rows[&5].raw_data["contact"],
        serde_json::json!({"first_name": "Bea Ruiz", "last_name": "", "phone_number": "+34 600 000 000"})
    );
    assert_eq!(rows[&6].text, "Ada made a phone call");
    assert!(rows[&6].raw_data.is_empty());
    assert!(db.media.is_empty());
}

#[test]
fn a_sender_is_not_carried_across_a_gap() {
    let first = desktop(1, Some("Ada"), "");
    let joined = desktop(3, None, r#"<div class="text">later</div>"#);
    let bodyless = r#"<div class="message default clearfix" id="message2"></div>"#;
    // A missing page, an unreadable page and an unreadable block may each
    // hide a new sender. Without a gap the joined message inherits.
    for (pages, inherits) in [
        (
            vec![
                ("messages.html", first.clone()),
                ("messages3.html", joined.clone()),
            ],
            false,
        ),
        (
            vec![
                ("messages.html", first.clone()),
                ("messages2.html", String::new()),
                ("messages3.html", joined.clone()),
            ],
            false,
        ),
        (
            vec![(
                "messages.html",
                [first.as_str(), bodyless, &joined].concat(),
            )],
            false,
        ),
        (
            vec![
                ("messages.html", first.clone()),
                ("messages2.html", joined.clone()),
            ],
            true,
        ),
    ] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        for (name, body) in &pages {
            if body.is_empty() {
                fs::write(root.join(name), [0xff]).unwrap();
            } else {
                fs::write(root.join(name), format!("{HEADER}{body}")).unwrap();
            }
        }
        let mut store = HtmlStore {
            archive: Some(MemoryStore::default()),
            ..Default::default()
        };
        import(&mut store, root, root, &options()).unwrap();
        let sender = store.db().messages[&KEY][&3].sender_name.clone();
        assert_eq!(sender.is_some(), inherits, "{pages:?}");
    }
}

#[test]
fn pages_are_read_one_at_a_time_after_earlier_batches_commit() {
    // Page 3 changes after the first batch commits. An importer that held
    // every page before writing would still import the old page 3.
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("messages.html"),
        format!("{HEADER}{}{}", message(1, ""), message(2, "")),
    )
    .unwrap();
    for page in 2..=6 {
        let first = 2 * page - 1;
        fs::write(
            root.join(format!("messages{page}.html")),
            format!("{}{}", message(first, ""), message(first + 1, "")),
        )
        .unwrap();
    }
    let mut store = HtmlStore {
        archive: Some(MemoryStore::default()),
        rewrite: Some((
            root.join("messages3.html"),
            format!("{}{}", message(5, ""), message(99, "")),
        )),
        ..Default::default()
    };
    let summary = import(&mut store, root, root, &options()).unwrap();
    assert!(summary.warnings.is_empty());
    assert_eq!(
        store.batches,
        [
            vec![1, 2],
            vec![3, 4],
            vec![5, 99],
            vec![7, 8],
            vec![9, 10],
            vec![11, 12]
        ]
    );
    assert!(!store.db().messages[&KEY].contains_key(&6));
}

#[test]
fn a_regular_message_without_an_id_holds_the_cursor_and_the_sender() {
    let rows = [
        desktop(1, Some("Ada"), ""),
        r#"<div class="message default clearfix joined"><div class="body"><div class="text">lost</div></div></div>"#.to_owned(),
        // An old day separator has no ID and is not a message.
        r#"<div class="message service"><div class="body details">15 January 2024</div></div>"#.to_owned(),
        desktop(3, None, r#"<div class="text">later</div>"#),
    ];
    let (summary, db) = import_pages(&[("messages.html", rows.concat())], &[]);
    assert_eq!(summary.details[0].skipped_messages, 1);
    assert!(db.sync.is_empty());
    assert!(db.messages[&KEY][&3].sender_name.is_none());
}

#[test]
fn a_missing_export_folder_is_a_missing_export() {
    let dir = tempdir().unwrap();
    let mut db = MemoryStore::default();
    assert!(matches!(
        import(&mut db, &dir.path().join("absent"), dir.path(), &options()),
        Err(Error::MissingExport(_))
    ));
}

#[test]
fn a_next_link_to_a_missing_last_page_holds_the_cursor() {
    // switchToNextChatFile links each page to the next one Desktop wrote.
    let next = r#"<a class="pagination block_link" href="messages2.html">Next messages</a>"#;
    for (link, warned) in [(next, true), ("", false)] {
        let (summary, db) = import_pages(
            &[(
                "messages.html",
                format!("{}{link}", desktop(1, Some("Ada"), "")),
            )],
            &[],
        );
        assert_eq!(
            summary.warnings,
            if warned {
                vec!["messages2.html is missing from the export".to_owned()]
            } else {
                vec![]
            }
        );
        assert_eq!(db.sync.is_empty(), warned);
    }
}

#[test]
fn the_largest_page_number_does_not_overflow() {
    let (summary, db) = import_pages(
        &[
            ("messages.html", desktop(1, Some("Ada"), "")),
            ("messages18446744073709551615.html", desktop(2, None, "")),
        ],
        &[],
    );
    assert_eq!(summary.warnings.len(), 1);
    assert!(db.messages[&KEY].contains_key(&2));
    assert!(db.sync.is_empty());
}

#[test]
fn a_page_without_desktop_content_is_unreadable() {
    // Every page Desktop writes has its header. A page with neither a
    // header nor a message block is not one Desktop wrote.
    let headerless = desktop(2, None, "");
    for (middle, warned) in [
        ("", true),
        (" \n\t", true),
        ("copy failed", true),
        (HEADER, false),
        (headerless.as_str(), false),
    ] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("messages.html"),
            format!("{HEADER}{}", desktop(1, Some("Ada"), "")),
        )
        .unwrap();
        fs::write(root.join("messages2.html"), middle).unwrap();
        fs::write(
            root.join("messages3.html"),
            format!("{HEADER}{}", desktop(3, None, "")),
        )
        .unwrap();
        let mut store = HtmlStore {
            archive: Some(MemoryStore::default()),
            ..Default::default()
        };
        let summary = import(&mut store, root, root, &options()).unwrap();
        assert_eq!(summary.warnings.len(), usize::from(warned), "{middle:?}");
        let db = store.db();
        assert_eq!(db.sync.is_empty(), warned, "{middle:?}");
        assert_eq!(db.messages[&KEY][&3].sender_name.is_none(), warned);
    }
}

#[test]
fn a_forward_without_its_own_date_is_rejected() {
    // 1385-1390 writes the message date as a direct child of .body. The
    // forward's own date (1418) sits inside its origin line.
    let forward = r#"<div class="message default clearfix" id="message1"><div class="body"><div class="from_name">Ada</div><div class="forwarded body"><div class="from_name">News<span class="date details" title="01.01.2024 09:00:00 UTC+02:00"> 01.01.2024 09:00:00</span></div><div class="text">Quoted</div></div></div></div>"#;
    let (summary, db) = import_pages(&[("messages.html", forward.to_owned())], &[]);
    assert_eq!(summary.details[0].skipped_messages, 1);
    assert!(db.messages.get(&KEY).is_none_or(|rows| rows.is_empty()));
    assert!(db.sync.is_empty());
}

#[test]
fn a_title_on_a_later_page_names_a_chat_this_import_created() {
    let room = r#"<div class="page_header"><div class="text bold">Room</div></div>"#;
    for existing in [None, Some("Kept")] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("messages.html"), desktop(1, Some("Ada"), "")).unwrap();
        fs::write(
            root.join("messages2.html"),
            format!("{room}{}", desktop(2, None, "")),
        )
        .unwrap();
        let mut db = MemoryStore::default();
        if let Some(name) = existing {
            let patch = ChatPatch {
                title: Some(name.into()),
                ..Default::default()
            };
            db.upsert_chat(KEY, patch).unwrap();
        }
        let summary = import(&mut db, root, root, &options()).unwrap();
        assert_eq!(summary.details[0].chat_name.as_deref(), Some("Room"));
        let title = db.chats[&KEY].1.title.clone();
        assert_eq!(title.as_deref(), Some(existing.unwrap_or("Room")));
    }
}

#[test]
fn a_duration_the_archive_cannot_store_is_left_out() {
    // 35791394:07 is i32::MAX seconds, the largest the archive stores.
    let song = |status| {
        generic(
            "media_audio_file",
            Some("files/song.mp3"),
            "Song",
            "",
            status,
        )
    };
    let rows = [
        desktop(1, Some("Ada"), &song("35791395:00")),
        desktop(2, None, &song("35791394:07")),
    ];
    let (summary, db) = import_pages(&[("messages.html", rows.concat())], &["files/song.mp3"]);
    assert_eq!(summary.total_media, 2);
    let duration = |id| db.media[&(KEY, id)][0].duration;
    assert_eq!((duration(1), duration(2)), (None, Some(2_147_483_647)));
}

#[test]
fn a_later_title_keeps_a_name_another_writer_set_in_between() {
    let room = r#"<div class="page_header"><div class="text bold">Room</div></div>"#;
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("messages.html"), desktop(1, Some("Ada"), "")).unwrap();
    fs::write(
        root.join("messages2.html"),
        format!("{room}{}", desktop(2, None, "")),
    )
    .unwrap();
    let mut store = HtmlStore {
        archive: Some(MemoryStore::default()),
        rename: Some("Renamed"),
        ..Default::default()
    };
    import(&mut store, root, root, &options()).unwrap();
    assert!(store.rename.is_none());
    let title = store.db().chats[&KEY].1.title.clone();
    assert_eq!(title.as_deref(), Some("Renamed"));
}
