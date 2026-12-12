use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use ta_import::{media::Media, *};
use tempfile::tempdir;

fn key(chat_id: i64) -> ChatKey {
    ChatKey {
        account_id: 2,
        chat_id,
    }
}

fn message(id: i64) -> Value {
    json!({"id":id, "date_unixtime":0, "from":" Owner ", "from_id":"user3", "text":["test",{"text":"!"}]})
}

fn setup(root: &Path) -> Options {
    fs::write(root.join("sample.bin"), b"synthetic").unwrap();
    let first = json!([message(1), message(2)]);
    let second = json!([message(1),
        {"id":2,"date_unixtime":"1","from":"Other","from_id":"user6","file":"sample.bin"},
        message(3),message(4)]);
    // Preserve Desktop's field order regardless of serde_json features.
    let data = format!(
        r#"{{
        "personal_information":{{"user_id":"3"}},
        "chats":{{"list":[
            {{"id":4,"name":"Private","type":"personal_chat","messages":{first}}},
            {{"id":5,"name":"Group","type":"private_group","messages":{second}}}
        ]}}
    }}"#
    );
    fs::write(root.join("result.json"), data).unwrap();
    Options {
        account_id: 2,
        batch_size: 2,
        ..Default::default()
    }
}

#[derive(Default)]
struct Faults {
    db: MemoryStore,
    batches: usize,
    fail_batch: usize,
    fail_after_sync: bool,
    reads: usize,
}

impl Storage for Faults {
    fn metadata(&mut self, k: &str) -> Result<Option<String>> {
        self.reads += 1;
        self.db.metadata(k)
    }
    fn set_metadata(&mut self, k: &str, v: &str) -> Result<()> {
        if self.fail_after_sync && self.db.sync.len() == 2 {
            return Err(Error::Storage("interrupted checkpoint".into()));
        }
        self.db.set_metadata(k, v)
    }
    fn has_messages(&mut self, k: ChatKey) -> Result<bool> {
        self.db.has_messages(k)
    }
    fn chat_names(&mut self, k: ChatKey) -> Result<Option<Names>> {
        self.db.chat_names(k)
    }
    fn upsert_chat(&mut self, k: ChatKey, p: ChatPatch) -> Result<()> {
        self.db.upsert_chat(k, p)
    }
    fn user_names(&mut self, id: i64) -> Result<Option<Names>> {
        self.db.user_names(id)
    }
    fn set_first_name(&mut self, id: i64, n: &str) -> Result<()> {
        self.db.set_first_name(id, n)
    }
    fn upsert_messages(&mut self, k: ChatKey, m: Vec<Message>) -> Result<()> {
        self.batches += 1;
        if self.batches == self.fail_batch {
            return Err(Error::Storage("interrupted batch".into()));
        }
        self.db.upsert_messages(k, m)
    }
    fn media_rows(&mut self, k: ChatKey, id: i64) -> Result<Vec<Media>> {
        self.db.media_rows(k, id)
    }
    fn upsert_media(&mut self, k: ChatKey, m: Media) -> Result<()> {
        self.db.upsert_media(k, m)
    }
    fn advance_sync(&mut self, k: ChatKey, s: SyncStatus) -> Result<()> {
        self.db.advance_sync(k, s)
    }
}

#[test]
fn interrupted_batch_and_checkpoint_replay_converge() {
    for after_sync in [false, true] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let opts = setup(root);
        let media = root.join("media");
        let mut faults = Faults {
            fail_batch: if after_sync { 0 } else { 3 },
            fail_after_sync: after_sync,
            ..Default::default()
        };
        assert!(matches!(
            import(&mut faults, root, &media, &opts),
            Err(Error::Storage(_))
        ));
        let mut db = faults.db;
        assert_eq!(db.messages[&key(-5)].len(), if after_sync { 4 } else { 2 });
        let marker: Value =
            serde_json::from_str(&db.metadata["import_progress_account_2"]).unwrap();
        assert_eq!(marker["started"], -5);
        assert_eq!(marker["completed"], json!([4]));
        assert!(!db.metadata.contains_key("import_progress"));
        let adopted = media::reconcile(&mut db, key(-5), 2, "video")
            .unwrap()
            .unwrap();
        assert_eq!(adopted.id, "import_-5_2");
        assert!(adopted.reusable(&media));
        let summary = import(&mut db, root, &media, &opts).unwrap();
        assert_eq!(
            (
                summary.chats_imported,
                summary.chats_skipped,
                summary.total_messages
            ),
            (1, 1, 4)
        );
        assert_eq!(db.messages[&key(-5)].len(), 4);
        assert_eq!(
            db.sync[&key(4)],
            SyncStatus {
                last_message_id: 2,
                message_count: 2
            }
        );
        assert_eq!(
            db.sync[&key(-5)],
            SyncStatus {
                last_message_id: 4,
                message_count: 4
            }
        );
        assert_eq!(db.media[&(key(-5), 2)], vec![adopted]);
        assert!(db.metadata[&marker_key(2)].is_empty());
    }
}

#[test]
fn fresh_merge_and_incomplete_or_stale_markers() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut opts = setup(root);
    let mut db = MemoryStore::default();
    db.users.insert(
        3,
        Names {
            last_name: Some("Archived".into()),
            ..Default::default()
        },
    );
    db.users.insert(
        6,
        Names {
            first_name: Some("  ".into()),
            ..Default::default()
        },
    );
    let media = root.join("media");
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(
        (
            summary.chats_imported,
            summary.total_messages,
            summary.total_media
        ),
        (2, 6, 1)
    );
    assert_eq!(db.messages[&key(4)][&1].is_outgoing, Some(true));
    assert_eq!(db.messages[&key(-5)][&2].is_outgoing, Some(false));
    assert_eq!(db.messages[&key(4)][&1].text, "test!");
    assert_eq!(db.users[&3].first_name, None);
    assert_eq!(db.users[&6].first_name.as_deref(), Some("Other"));
    assert_eq!(db.chats[&key(4)].1.first_name.as_deref(), Some("Private"));
    for raw in [
        "broken",
        "null",
        r#"{"fingerprint":"stale","completed":[4],"started":-5}"#,
    ] {
        db.set_metadata(&marker_key(2), raw).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                import(&mut db, root, &media, &opts),
                Err(Error::AlreadyImported)
            ));
        }
    }
    opts.merge = true;
    db.sync.get_mut(&key(4)).unwrap().last_message_id = 20;
    import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(
        db.sync[&key(4)],
        SyncStatus {
            last_message_id: 20,
            message_count: 2
        }
    );
    opts.account_id = 1;
    opts.merge = false;
    opts.skip_media = true;
    import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(db.chats.len(), 4);
    assert_eq!(marker_key(1), "import_progress");
}

#[test]
fn dry_run_ignores_storage_and_override_stops_after_first() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let mut opts = setup(root);
    opts.dry_run = true;
    let mut db = Faults::default();
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(
        (
            summary.chats_imported,
            summary.total_messages,
            summary.total_media
        ),
        (2, 6, 1)
    );
    assert_eq!((db.batches, db.reads), (0, 0));
    assert!(db.db.metadata.is_empty() && db.db.users.is_empty() && db.db.chats.is_empty());
    assert!(!media.exists());
    opts.chat_id_override = Some(-7);
    opts.dry_run = false;
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!((summary.chats_imported, summary.total_messages), (1, 2));
    assert_eq!(db.db.messages.len(), 1);
    assert!(db.db.messages.contains_key(&key(-7)));
}

#[test]
fn truncated_file_keeps_completed_marker_across_retries() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let opts = setup(root);
    let path = root.join("result.json");
    let data = fs::read_to_string(&path).unwrap();
    fs::write(path, &data[..data.rfind("test").unwrap()]).unwrap();
    let mut db = MemoryStore::default();
    for _ in 0..2 {
        assert!(matches!(
            import(&mut db, root, &root.join("media"), &opts),
            Err(Error::Json(_))
        ));
        let marker: Value = serde_json::from_str(&db.metadata[&marker_key(2)]).unwrap();
        assert_eq!(marker["completed"], json!([4]));
        assert_eq!(marker["started"], -5);
        assert_eq!(db.sync.len(), 1);
        assert_eq!(db.sync[&key(4)].message_count, 2);
    }
}

#[test]
fn single_chat_dates_cursor_and_unknown_direction() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut db = MemoryStore::default();
    let opts = Options {
        account_id: 2,
        ..Default::default()
    };
    for (id, first) in [(4, 1), (5, 8)] {
        let data = json!({"id":id,"messages":[message(first),{"id":30},{"date_unixtime":0},message(first+1)]});
        fs::write(root.join("result.json"), data.to_string()).unwrap();
        let summary = import(&mut db, root, root, &opts).unwrap();
        assert_eq!(summary.details[0].skipped_messages, 2);
        assert_eq!(summary.details[0].max_message_id, first + 1);
        assert_eq!(db.messages[&key(id)][&first].is_outgoing, None);
    }
    assert_eq!(db.sync.len(), 1);
    assert_eq!(db.sync[&key(4)].last_message_id, 2);
}

#[test]
fn missing_export_empty_zero_and_late_identity() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut db = MemoryStore::default();
    let opts = Options {
        batch_size: 1,
        ..Default::default()
    };
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::MissingExport)
    ));
    let path = root.join("result.json");
    fs::write(&path, r#"{"chats":{"list":[]}}"#).unwrap();
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::NoChats)
    ));
    fs::write(&path, r#"{"id":0,"messages":[]}"#).unwrap();
    assert_eq!(
        import(&mut db, root, root, &opts).unwrap(),
        Summary::default()
    );
    for data in [
        r#"{"id":4,"messages":[{"id":1,"date_unixtime":0}],"type":"private_group"}"#,
        r#"{"chats":{"list":[{"messages":[{"id":1,"date_unixtime":0}],"id":5,"type":"personal_chat"}]}}"#,
    ] {
        fs::write(&path, data).unwrap();
        assert!(matches!(
            import(&mut db, root, root, &opts),
            Err(Error::LateIdentity)
        ));
        assert!(db.chats.is_empty() && db.messages.is_empty());
    }
}

#[test]
fn nested_arrays_and_missing_or_late_owner() {
    let data = br#"{"personal_information":null,"ignored":{"messages":[1]},"chats":{"list":[
        {"id":1,"type":"bot_chat","messages":[{"text":[{"text":"a"}],"other":[[]]},{}],"trailing":{}},
        {"id":2,"type":"saved_messages","messages":[]}
    ]},"personal_information":{"user_id":1},"left_chats":{"list":[{}]}}"#;
    let mut events = String::new();
    stream_export(&data[..], |event| {
        events.push(match event {
            Event::Begin(_) => '[',
            Event::End => ']',
            Event::Owner(_) => 'o',
            Event::Message(_) => 'm',
        });
        Ok(())
    })
    .unwrap();
    assert_eq!(events, "[mm][]");
}

#[test]
fn callback_can_stop_before_next_read() {
    struct FirstChunk(bool);
    impl Read for FirstChunk {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(!self.0, "parser consumed beyond first message");
            self.0 = true;
            (&br#"{"id":4,"type":"bot_chat","messages":[{"id":1},{"id":"#[..]).read(buf)
        }
    }
    let result = stream_export(FirstChunk(false), |e| {
        if matches!(e, Event::Message(_)) {
            return Err(Error::Storage("stop".into()));
        }
        Ok(())
    });
    assert!(matches!(result, Err(Error::Storage(_))));
}

#[test]
fn fingerprint_matches_legacy_size_and_prefix_sha256_and_rewinds() {
    use std::io::Seek;
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("result.json");
    fs::write(&path, b"abc").unwrap();
    let mut file = fs::File::open(&path).unwrap();
    assert_eq!(
        fingerprint(&mut file).unwrap(),
        "3:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(file.stream_position().unwrap(), 0);
    let mut bytes = vec![0; 1024 * 1024 + 1];
    fs::write(&path, &bytes).unwrap();
    let start = fingerprint(&mut file).unwrap();
    *bytes.last_mut().unwrap() = 1;
    fs::write(&path, &bytes).unwrap();
    assert_eq!(fingerprint(&mut file).unwrap(), start);
    bytes[0] = 1;
    fs::write(&path, &bytes).unwrap();
    assert_ne!(fingerprint(&mut file).unwrap(), start);
}

#[test]
fn default_batch_flushes_before_a_truncated_tail() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut data = String::from(r#"{"id":4,"type":"personal_chat","messages":["#);
    for id in 1..=501 {
        data.push_str(&message(id).to_string());
        data.push(',');
    }
    fs::write(root.join("result.json"), data).unwrap();
    let mut faults = Faults::default();
    assert!(matches!(
        import(&mut faults, root, root, &Options::default()),
        Err(Error::Json(_))
    ));
    assert_eq!(faults.batches, 1);
    assert_eq!(faults.db.messages.values().next().unwrap().len(), 500);
    assert!(faults.db.sync.is_empty());
}
