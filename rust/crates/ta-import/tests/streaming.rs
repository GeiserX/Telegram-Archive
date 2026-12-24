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
    media_reads: Vec<(ChatKey, i64)>,
    backup_path: Option<&'static str>,
    fail_publication: bool,
    reclassify_on_refresh: bool,
    requeue_on_refresh: bool,
    replace_on_refresh: bool,
    delete_on_refresh: bool,
    change_export: Option<(std::path::PathBuf, String)>,
}

impl Storage for Faults {
    fn metadata(&mut self, k: &str) -> Result<Option<String>> {
        self.reads += 1;
        if let Some((path, data)) = self.change_export.take() {
            fs::write(path, data)?;
        }
        self.db.metadata(k)
    }
    fn set_metadata(&mut self, k: &str, v: &str) -> Result<()> {
        if self.fail_after_sync && self.db.sync.len() == 2 {
            return Err(Error::Storage("interrupted checkpoint".into()));
        }
        self.db.set_metadata(k, v)
    }
    fn message_count(&mut self, k: ChatKey) -> Result<i64> {
        self.db.message_count(k)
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
    fn upsert_messages(&mut self, k: ChatKey, m: Vec<Message>) -> Result<Vec<i64>> {
        self.batches += 1;
        if self.batches == self.fail_batch {
            return Err(Error::Storage("interrupted batch".into()));
        }
        self.db.upsert_messages(k, m)
    }
    fn media_rows(&mut self, k: ChatKey, id: i64) -> Result<Vec<Media>> {
        self.media_reads.push((k, id));
        self.db.media_rows(k, id)
    }
    fn upsert_media(&mut self, k: ChatKey, m: Media) -> Result<()> {
        self.db.upsert_media(k, m)
    }
    fn publish_media(&mut self, k: ChatKey, m: Media) -> Result<bool> {
        if self.fail_publication {
            return Err(Error::Storage("interrupted publication".into()));
        }
        if let Some(path) = self.backup_path {
            let mut competing = m.clone();
            competing.id = "backup".into();
            competing.file_path = path.into();
            self.db.upsert_media(k, competing)?;
        }
        self.db.publish_media(k, m)
    }
    fn refresh_media(&mut self, k: ChatKey, m: Media) -> Result<bool> {
        if self.reclassify_on_refresh {
            let mut moved = m.clone();
            moved.kind = "document".into();
            moved.file_path = "elsewhere/item.bin".into();
            self.db.upsert_media(k, moved)?;
        }
        if self.delete_on_refresh {
            // Cleanup removes the row and its file after verification.
            for rows in self.db.media.values_mut() {
                rows.retain(|row| row.id != m.id);
            }
        }
        if self.replace_on_refresh {
            // A verification repair commits new bytes at the same path.
            self.db.upsert_media(
                k,
                Media {
                    file_size: m.file_size + 5,
                    content_hash: Some("replaced".into()),
                    ..m.clone()
                },
            )?;
        }
        if self.requeue_on_refresh {
            // A repair marks the file for refetch and keeps type and path.
            self.db.upsert_media(
                k,
                Media {
                    downloaded: false,
                    ..m.clone()
                },
            )?;
        }
        self.db.refresh_media(k, m)
    }
    fn advance_sync(&mut self, k: ChatKey, s: i64) -> Result<()> {
        self.db.advance_sync(k, s)
    }
}

#[test]
fn refresh_keeps_a_reclassification_made_after_verification() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut opts = setup(root);
    let media = root.join("media");
    let mut faults = Faults::default();
    import(&mut faults, root, &media, &opts).unwrap();
    opts.merge = true;
    faults.reclassify_on_refresh = true;
    import(&mut faults, root, &media, &opts).unwrap();
    let rows: Vec<_> = faults.db.media.values().flatten().collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].kind.as_str(), rows[0].file_path.as_str()),
        ("document", "elsewhere/item.bin")
    );
}

#[test]
fn refresh_keeps_a_replacement_committed_after_verification() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut opts = setup(root);
    let media = root.join("media");
    let mut faults = Faults::default();
    import(&mut faults, root, &media, &opts).unwrap();
    let size = faults.db.media.values().flatten().next().unwrap().file_size;
    opts.merge = true;
    faults.replace_on_refresh = true;
    import(&mut faults, root, &media, &opts).unwrap();
    let rows: Vec<_> = faults.db.media.values().flatten().collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].file_size, rows[0].content_hash.as_deref()),
        (size + 5, Some("replaced"))
    );
}

#[test]
fn refresh_does_not_recreate_a_row_removed_after_verification() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut opts = setup(root);
    let media = root.join("media");
    let mut faults = Faults::default();
    import(&mut faults, root, &media, &opts).unwrap();
    opts.merge = true;
    faults.delete_on_refresh = true;
    import(&mut faults, root, &media, &opts).unwrap();
    assert!(faults.db.media.values().all(Vec::is_empty));
}

#[test]
fn a_replacement_copy_does_not_keep_the_old_hash() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut opts = setup(root);
    let media = root.join("media");
    let mut db = MemoryStore::default();
    import(&mut db, root, &media, &opts).unwrap();
    // The archived file is gone; its row still names the old bytes.
    let row = db.media.values_mut().flatten().next().unwrap();
    row.content_hash = Some("old bytes".into());
    fs::remove_file(media.join(&row.file_path)).unwrap();
    opts.merge = true;
    import(&mut db, root, &media, &opts).unwrap();
    let row = db.media.values().flatten().next().unwrap();
    assert!(media.join(&row.file_path).is_file());
    assert_eq!(row.content_hash, None);
}

#[test]
fn refresh_leaves_a_repair_requeue_pending() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut opts = setup(root);
    let media = root.join("media");
    let mut faults = Faults::default();
    import(&mut faults, root, &media, &opts).unwrap();
    opts.merge = true;
    faults.requeue_on_refresh = true;
    let summary = import(&mut faults, root, &media, &opts).unwrap();
    assert_eq!(summary.total_media, 0);
    let rows: Vec<_> = faults.db.media.values().flatten().collect();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].downloaded);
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
            serde_json::from_str(&db.metadata["import_progress_v10_account_2"]).unwrap();
        assert_eq!(marker["started"], -5);
        assert_eq!(marker["completed"], json!([4]));
        assert!(!db.metadata.contains_key("import_progress_v10"));
        assert!(!db.metadata.contains_key(PYTHON_KEY));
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
fn a_changed_export_is_refused_without_writing_names_or_progress() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let options = setup(root);
    let mut db = MemoryStore::default();
    import(&mut db, root, &media, &options).unwrap();
    let path = root.join("result.json");
    let changed = fs::read_to_string(&path)
        .unwrap()
        .replace("Private", "Changed");
    fs::write(&path, changed).unwrap();
    let before = db.metadata.clone();
    assert!(matches!(
        import(&mut db, root, &media, &options),
        Err(Error::AlreadyImported { .. })
    ));
    assert_eq!(db.metadata, before);
    assert_eq!(db.chats[&key(4)].1.first_name.as_deref(), Some("Private"));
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
                Err(Error::AlreadyImported { .. })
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
    assert_eq!(marker_key(1), "import_progress_v10");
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
    assert!(db.sync.is_empty());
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
        Err(Error::MissingExport(_))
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
            Event::End(_) => ']',
            Event::Owner(_) => 'o',
            Event::NoOwner => 'n',
            Event::Message(_) => 'm',
        });
        Ok(())
    })
    .unwrap();
    assert_eq!(events, "[mm][]");
}

/// 9.x reads a chat without a `name` as "Unknown" (telegram_import.py:1082).
/// Desktop writes none for Saved Messages. A null name is no name.
#[test]
fn a_chat_without_a_name_key_gets_a_title() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let text = message(1);
    let chats = [
        r#""id":11,"type":"saved_messages""#,
        r#""id":12,"type":"replies""#,
        r#""id":13,"type":"private_group""#,
        r#""id":14,"type":"personal_chat""#,
        r#""id":15,"name":null,"type":"saved_messages""#,
        r#""id":16,"name":null,"type":"private_group""#,
    ]
    .map(|fields| format!(r#"{{{fields},"messages":[{text}]}}"#));
    // These names come after the messages, or there is no type.
    let late = [
        format!(r#"{{"id":17,"type":"private_group","messages":[{text}],"name":"Late"}}"#),
        format!(r#"{{"id":18,"messages":[{text}]}}"#),
        format!(r#"{{"id":19,"type":"personal_chat","messages":[{text}],"name":null}}"#),
    ];
    let list = [&chats[..], &late[..]].concat().join(",");
    fs::write(
        root.join("result.json"),
        format!(r#"{{"chats":{{"list":[{list}]}}}}"#),
    )
    .unwrap();
    let expected = [
        Some("Saved Messages"),
        Some("Unknown"),
        Some("Unknown"),
        Some("Unknown"),
        None,
        None,
        Some("Late"),
        Some("Unknown"),
        None,
    ];
    for dry_run in [true, false] {
        let mut db = MemoryStore::default();
        let options = Options {
            account_id: 2,
            dry_run,
            ..Default::default()
        };
        let summary = import(&mut db, root, &root.join("media"), &options).unwrap();
        let names: Vec<_> = summary
            .details
            .iter()
            .map(|chat| chat.chat_name.as_deref())
            .collect();
        assert_eq!(names, expected);
        if dry_run {
            continue;
        }
        let stored: Vec<_> = summary
            .details
            .iter()
            .map(|chat| {
                let names = db.chat_names(key(chat.chat_id)).unwrap().unwrap();
                names.title.or(names.first_name)
            })
            .collect();
        assert_eq!(stored, expected.map(|name| name.map(str::to_owned)));
    }
}

/// Our own "Unknown" gives way to the name of a later export. A name never
/// gives way to it, or to another export's name for a person.
#[test]
fn a_later_name_replaces_only_our_own_placeholder() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut db = MemoryStore::default();
    let options = Options {
        account_id: 2,
        merge: true,
        ..Default::default()
    };
    for (n, (name, stored)) in [
        ("", "Unknown"),
        (r#""name":"  ","#, "Unknown"),
        (r#""name":null,"#, "Unknown"),
        (r#""name":"Real","#, "Real"),
        ("", "Real"),
        (r#""name":"Other","#, "Real"),
    ]
    .into_iter()
    .enumerate()
    {
        let text = message(1 + n as i64);
        fs::write(
            root.join("result.json"),
            format!(r#"{{{name}"id":14,"type":"personal_chat","messages":[{text}]}}"#),
        )
        .unwrap();
        import(&mut db, root, &root.join("media"), &options).unwrap();
        let names = db.chat_names(key(14)).unwrap().unwrap();
        assert_eq!(names.first_name.as_deref(), Some(stored), "{name}");
        assert_eq!(names.title, None);
    }
}

/// The text of 9.x (telegram_import.py:910), with the folder of the user.
#[test]
fn a_folder_without_an_export_is_named() {
    let tmp = tempdir().unwrap();
    let file = tmp.path().join("file");
    fs::write(&file, "").unwrap();
    for folder in [tmp.path().to_owned(), tmp.path().join("absent"), file] {
        let error = import(
            &mut MemoryStore::default(),
            &folder,
            &tmp.path().join("media"),
            &Options {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "No result.json or messages.html found in {}. Expected a Telegram Desktop export directory.",
                folder.display()
            )
        );
    }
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
fn fingerprint_hashes_the_whole_file_and_rewinds() {
    use std::io::Seek;
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("result.json");
    fs::write(&path, b"abc").unwrap();
    let mut file = fs::File::open(&path).unwrap();
    assert_eq!(
        fingerprint(&mut file).unwrap(),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(file.stream_position().unwrap(), 0);
    let mut bytes = vec![0; 1024 * 1024 + 1];
    fs::write(&path, &bytes).unwrap();
    let start = fingerprint(&mut file).unwrap();
    *bytes.last_mut().unwrap() = 1;
    fs::write(&path, &bytes).unwrap();
    let tail_only = fingerprint(&mut file).unwrap();
    assert_ne!(tail_only, start);
    bytes[0] = 1;
    fs::write(&path, &bytes).unwrap();
    assert_ne!(fingerprint(&mut file).unwrap(), tail_only);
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

#[test]
fn overlap_recounts_rows_and_invalid_middle_message_keeps_previous_cursor() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let opts = Options {
        account_id: 2,
        merge: true,
        ..Default::default()
    };
    let mut db = MemoryStore::default();
    for (messages, last, count) in [
        (json!([message(1)]), 1, 1),
        (json!([message(1), {"id":2}, message(3)]), 1, 1),
        (json!([{"id":4}, message(1), message(2), message(3)]), 3, 3),
        (
            json!([message(1), message(2), message(3), message(3)]),
            3,
            3,
        ),
        (
            json!([message(1), message(2), message(3), message(4)]),
            4,
            4,
        ),
        (json!([message(1), message(7)]), 7, 5),
        (json!([message(1), message(5), message(7)]), 7, 6),
        (json!([message(1), message(6)]), 7, 7),
    ] {
        fs::write(
            root.join("result.json"),
            json!({"id":4,"messages":messages}).to_string(),
        )
        .unwrap();
        import(&mut db, root, root, &opts).unwrap();
        assert_eq!(
            db.sync[&key(4)],
            SyncStatus {
                last_message_id: last,
                message_count: count
            }
        );
    }
}

// As in 9.x (telegram_import.py:980), with the validation of a merge as well.
#[test]
fn an_entry_without_an_id_costs_only_itself() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let one = |id: i64| json!({"id": id, "type": "personal_chat", "messages": [message(1)]});
    fs::write(
        root.join("result.json"),
        json!({"chats": {"list": [
            one(4),
            {"type": "private_supergroup", "messages": [message(1)]},
            one(0),
            one(6)
        ]}})
        .to_string(),
    )
    .unwrap();
    for merge in [false, true] {
        let mut db = MemoryStore::default();
        let opts = Options {
            merge,
            ..Default::default()
        };
        let summary = import(&mut db, root, root, &opts).unwrap();
        assert_eq!((summary.total_messages, summary.details.len()), (2, 2));
        assert_eq!(db.chats.len(), 2);
    }
}

#[test]
fn omitted_and_late_names_and_missing_chat_id() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("result.json");
    let mut opts = Options {
        account_id: 2,
        merge: true,
        ..Default::default()
    };
    let mut db = MemoryStore::default();
    fs::write(&path, r#"{"messages":[{"id":1,"date_unixtime":0}]}"#).unwrap();
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::MissingId)
    ));
    assert!(db.metadata.is_empty() && db.chats.is_empty());
    opts.chat_id_override = Some(4);
    assert_eq!(
        import(&mut db, root, root, &opts).unwrap().total_messages,
        1
    );
    opts.chat_id_override = None;
    for (data, title, observed) in [
        (
            r#"{"id":5,"type":"private_group","name":"Existing","messages":[]}"#,
            "Existing",
            Some("Existing"),
        ),
        (
            r#"{"id":5,"type":"private_group","messages":[]}"#,
            "Existing",
            Some("Unknown"),
        ),
        (
            r#"{"id":5,"type":"private_group","messages":[
            {"id":1,"date_unixtime":0,"from_id":"user9"},
            {"id":2,"date_unixtime":1,"from_id":"user9","from":"  "},
            {"id":3,"date_unixtime":2,"from_id":"user9","from":" Later "},
            {"id":4,"date_unixtime":3,"from_id":"user9","from":"Other"}
        ],"name":"Late"}"#,
            "Late",
            Some("Late"),
        ),
    ] {
        fs::write(&path, data).unwrap();
        let summary = import(&mut db, root, root, &opts).unwrap();
        assert_eq!(summary.details[0].chat_name.as_deref(), observed);
        assert_eq!(db.chats[&key(-5)].1.title.as_deref(), Some(title));
    }
    assert_eq!(db.users[&9].first_name.as_deref(), Some("Later"));
}

#[test]
fn only_full_matching_staged_input_grants_resume() {
    use sha2::{Digest, Sha256};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("result.json");
    let data = format!(
        r#"{{"padding":"{}","id":4,"type":"personal_chat","messages":[
        {{"id":1,"date_unixtime":0,"edited_unixtime":5,"text":"first"}},
        {{"id":2,"date_unixtime":0,"text":"next"}}
    ]}}"#,
        "x".repeat(1024 * 1024)
    );
    let modified = data.replace("first", "other");
    fs::write(&path, &data).unwrap();
    let mut opts = Options {
        account_id: 2,
        batch_size: 1,
        ..Default::default()
    };
    let mut db = Faults {
        fail_batch: 2,
        ..Default::default()
    };
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::Storage(_))
    ));
    let marker = marker_key(2);
    let saved = db.db.metadata[&marker].clone();
    fs::write(&path, &modified).unwrap();
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::AlreadyImported { .. })
    ));
    assert_eq!(db.db.messages[&key(4)][&1].text, "first");
    let legacy = format!(
        "{}:{}",
        data.len(),
        hex::encode(Sha256::digest(&data.as_bytes()[..1024 * 1024]))
    );
    db.db
        .set_metadata(
            &marker,
            &json!({"started":4,"fingerprint":legacy}).to_string(),
        )
        .unwrap();
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::AlreadyImported { .. })
    ));

    db.db.set_metadata(&marker, &saved).unwrap();
    fs::write(&path, &data).unwrap();
    opts.chat_id_override = Some(4);
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::AlreadyImported { .. })
    ));
    opts.chat_id_override = None;
    db.change_export = Some((path, modified));
    assert_eq!(
        import(&mut db, root, root, &opts).unwrap().total_messages,
        2
    );
    assert_eq!(db.db.messages[&key(4)][&1].text, "first");
    opts.merge = true;
    import(&mut db, root, root, &opts).unwrap();
    assert_eq!(db.db.messages[&key(4)][&1].text, "other");
}

#[test]
fn recover_only_failed_attachments_without_losing_the_next_started_chat() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    fs::write(root.join("ok.bin"), b"ok").unwrap();
    fs::write(root.join("result.json"), r#"{"chats":{"list":[
        {"id":4,"type":"personal_chat","messages":[
            {"id":1,"date_unixtime":0,"file":"lost.bin"},
            {"id":2,"date_unixtime":1,"file":"ok.bin"},
            {"id":3,"date_unixtime":2,"file":"../excluded"},
            {"id":4,"date_unixtime":3,"file":"(File not included. Change data exporting settings to download.)"}]},
        {"id":5,"type":"personal_chat","messages":[
            {"id":1,"date_unixtime":0},{"id":2,"date_unixtime":1},{"id":3,"date_unixtime":2}]}
    ]}}"#).unwrap();
    let opts = Options {
        account_id: 2,
        batch_size: 2,
        ..Default::default()
    };
    let mut db = Faults {
        fail_batch: 4,
        ..Default::default()
    };
    assert!(matches!(
        import(&mut db, root, &media, &opts),
        Err(Error::Storage(_))
    ));
    let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
    assert_eq!(marker["completed"], json!([4]));
    assert_eq!(marker["started"], 5);
    assert_eq!(marker["retry_media"], json!({"4":[1]}));
    assert_eq!(db.db.messages[&key(5)].len(), 2);
    db.media_reads.clear();
    fs::write(root.join("lost.bin"), b"found").unwrap();
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(
        (summary.total_messages, summary.total_media, db.batches),
        (3, 1, 6)
    );
    assert_eq!(db.media_reads, vec![(key(4), 1)]);
    assert_eq!(db.db.media[&(key(4), 1)][0].file_size, 5);
    assert_eq!(db.db.sync[&key(4)].message_count, 4);
    assert!(db.db.metadata[&marker_key(2)].is_empty());
}

#[test]
fn pending_copies_survive_other_exports_and_resume_independently() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let path = root.join("result.json");
    let opts = Options {
        account_id: 2,
        ..Default::default()
    };
    let mut db = Faults::default();
    let first = r#"{"id":4,"messages":[{"id":1,"date_unixtime":0,"file":"a.bin"}]}"#;
    let second = r#"{"id":5,"messages":[{"id":1,"date_unixtime":0},{"id":2,"date_unixtime":0,"file":"b.bin"}]}"#;
    let complete = r#"{"id":6,"messages":[{"id":1,"date_unixtime":0}]}"#;
    for (data, count) in [(first, 1), (complete, 1), (second, 2)] {
        fs::write(&path, data).unwrap();
        let summary = import(&mut db, root, &media, &opts).unwrap();
        assert_eq!((summary.total_messages, summary.total_media), (count, 0));
    }
    let batches = db.batches;
    for (data, file, chat, message) in [(first, "a.bin", 4, 1), (second, "b.bin", 5, 2)] {
        fs::write(&path, data).unwrap();
        fs::write(root.join(file), b"found").unwrap();
        db.media_reads.clear();
        let summary = import(&mut db, root, &media, &opts).unwrap();
        assert_eq!((summary.total_messages, summary.total_media), (0, 1));
        assert_eq!(db.media_reads, vec![(key(chat), message)]);
        assert_eq!(db.batches, batches);
    }
    assert!(db.db.metadata.values().all(String::is_empty));
}

#[test]
fn backup_winning_during_copy_does_not_publish_count_or_retry() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let opts = setup(root);
    let mut db = Faults {
        backup_path: Some("backup.bin"),
        ..Default::default()
    };
    let media = root.join("media");
    let file = media.join("account_2_-5/import_-5_2_sample.bin");
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert!(!file.exists());
    assert_eq!(
        (summary.total_media, summary.details[1].skipped_media),
        (0, 1)
    );
    let rows = db.db.media_rows(key(-5), 2).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "backup");
    assert!(db.db.metadata[&marker_key(2)].is_empty());

    // A competing row can also adopt the newly published path.
    let mut adopted = Faults {
        backup_path: Some("account_2_-5/import_-5_2_sample.bin"),
        ..Default::default()
    };
    import(&mut adopted, root, &media, &opts).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"synthetic");

    // A previous interrupted attempt may already have published the bytes.
    let mut retry = Faults {
        backup_path: Some("backup.bin"),
        ..Default::default()
    };
    let summary = import(&mut retry, root, &media, &opts).unwrap();
    assert_eq!(summary.total_media, 0);
    assert_eq!(fs::read(&file).unwrap(), b"synthetic");
}

#[test]
fn replay_checks_the_entire_staged_input_before_any_writes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("result.json");
    let mut opts = Options {
        account_id: 2,
        batch_size: 1,
        ..Default::default()
    };
    fs::write(&path, r#"{"id":4,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0,"text":"initial"},"#).unwrap();
    let mut db = Faults::default();
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::Json(_))
    ));
    assert_eq!(db.batches, 1);
    let marker = db.db.metadata[&marker_key(2)].clone();
    for merge in [false, true] {
        opts.merge = merge;
        assert!(matches!(
            import(&mut db, root, root, &opts),
            Err(Error::Json(_))
        ));
        assert_eq!(db.batches, 1);
        assert_eq!(db.db.metadata[&marker_key(2)], marker);
    }
    fs::write(&path, r#"{"id":4,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0,"edited_unixtime":4,"text":"changed"}]} garbage"#).unwrap();
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::Json(_))
    ));
    assert_eq!(db.batches, 1);
    assert_eq!(db.db.messages[&key(4)][&1].text, "initial");
}

#[test]
fn recovery_verifies_published_bytes_then_retries_only_the_missing_row() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let opts = setup(root);
    let media = root.join("media");
    let file = media.join("account_2_-5/import_-5_2_sample.bin");
    let mut db = Faults {
        fail_publication: true,
        ..Default::default()
    };
    assert!(matches!(
        import(&mut db, root, &media, &opts),
        Err(Error::Storage(_))
    ));
    assert_eq!(fs::read(&file).unwrap(), b"synthetic");
    assert!(db.db.media.is_empty());

    db.fail_publication = false;
    fs::write(root.join("sample.bin"), b"different").unwrap();
    let result = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(result.total_media, 0);
    assert!(db.db.media.is_empty());
    assert_eq!(fs::read(&file).unwrap(), b"synthetic");
    let batches = db.batches;
    fs::write(root.join("sample.bin"), b"synthetic").unwrap();
    let mut skip = opts.clone();
    skip.skip_media = true;
    assert_eq!(import(&mut db, root, &media, &skip).unwrap().total_media, 0);
    assert!(db.db.media.is_empty());
    let result = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(
        (result.total_messages, result.total_media, db.batches),
        (0, 1, batches)
    );
    assert!(db.db.media[&(key(-5), 2)][0].reusable(&media));
    assert!(db.db.metadata[&marker_key(2)].is_empty());
}

#[test]
fn finished_marker_with_pending_copy_still_restores_removed_or_merged_chats() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    fs::write(
        root.join("result.json"),
        r#"{"chats":{"list":[
        {"id":4,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0,"file":"lost.bin"}]},
        {"id":5,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0},{"id":2,"date_unixtime":1}]}
    ]}}"#,
    )
    .unwrap();
    let mut opts = Options {
        account_id: 2,
        ..Default::default()
    };
    let mut db = Faults::default();
    import(&mut db, root, &media, &opts).unwrap();
    let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
    assert_eq!(marker["retry_media"], json!({"4":[1]}));
    assert_eq!(marker["finished"], true);

    // Unchanged rows: only the pending attachment is retried.
    let batches = db.batches;
    db.media_reads.clear();
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!((summary.chats_skipped, summary.total_messages), (2, 0));
    assert_eq!(db.media_reads, vec![(key(4), 1)]);
    assert_eq!(db.batches, batches);

    // Removed rows come back, with or without --merge.
    for merge in [false, true] {
        db.db.messages.remove(&key(5));
        opts.merge = merge;
        let summary = import(&mut db, root, &media, &opts).unwrap();
        assert_eq!(db.db.messages[&key(5)].len(), 2);
        assert_eq!(summary.total_messages, if merge { 3 } else { 2 });
        let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
        assert_eq!(marker["retry_media"], json!({"4":[1]}));
    }

    opts.merge = false;
    fs::write(root.join("lost.bin"), b"found").unwrap();
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (0, 1));
    assert!(db.db.metadata[&marker_key(2)].is_empty());
}

#[test]
fn an_earlier_empty_chat_does_not_take_a_later_chats_resume() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    fs::write(
        root.join("result.json"),
        r#"{"chats":{"list":[
        {"id":4,"type":"personal_chat","messages":[]},
        {"id":5,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0,"file":"lost.bin"},{"id":2,"date_unixtime":1}]}
    ]}}"#,
    )
    .unwrap();
    let opts = Options {
        account_id: 2,
        batch_size: 1,
        ..Default::default()
    };
    let mut db = Faults::default();
    import(&mut db, root, &media, &opts).unwrap();
    // The pending attachment keeps a finished checkpoint. Chat 5 loses its
    // rows, and its replay stops after the first batch.
    db.db.messages.remove(&key(5));
    db.fail_batch = db.batches + 2;
    assert!(import(&mut db, root, &media, &opts).is_err());
    let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
    assert_eq!(marker["started"], 5);
    // Empty chat 4 waits; chat 5 keeps its permission and finishes.
    db.fail_batch = 0;
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(db.db.messages[&key(5)].len(), 2);
    assert_eq!(summary.chats_skipped, 1);
    let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
    assert_eq!(marker["started"], Value::Null);
}

#[test]
fn a_9x_checkpoint_over_one_mib_grants_nothing_and_is_kept() {
    use sha2::{Digest, Sha256};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("result.json");
    let data = format!(
        r#"{{"padding":"{}","chats":{{"list":[
        {{"id":101,"type":"personal_chat","messages":[{{"id":1,"date_unixtime":0}}]}},
        {{"id":5,"type":"private_group","messages":[
            {{"id":1,"date_unixtime":0}},{{"id":2,"date_unixtime":1}}]}}
    ]}}}}"#,
        "x".repeat(1024 * 1024)
    );
    fs::write(&path, &data).unwrap();
    let mut opts = Options {
        account_id: 2,
        ..Default::default()
    };
    let mut db = MemoryStore::default();
    import(&mut db, root, root, &opts).unwrap();
    let legacy = format!(
        "{}:{}",
        data.len(),
        hex::encode(Sha256::digest(&data.as_bytes()[..1024 * 1024]))
    );
    let python = json!({"fingerprint":legacy,"completed":[101],"started":-5}).to_string();
    db.set_metadata(PYTHON_KEY, &python).unwrap();

    // 9.x's resume point cannot vouch for chat 101: no skip, no replay.
    let before = db.metadata.clone();
    assert!(matches!(
        import(&mut db, root, root, &opts),
        Err(Error::AlreadyImported { .. })
    ));
    assert_eq!(db.metadata, before);

    // A --merge run walks the whole export and leaves 9.x's key as it was.
    opts.merge = true;
    let summary = import(&mut db, root, root, &opts).unwrap();
    assert_eq!((summary.chats_imported, summary.total_messages), (2, 3));
    assert_eq!(db.metadata[PYTHON_KEY], python);
    assert!(db.metadata[&marker_key(2)].is_empty());

    // So does a run that imports only the first chat into an explicit ID.
    opts.chat_id_override = Some(77);
    let summary = import(&mut db, root, root, &opts).unwrap();
    assert_eq!((summary.chats_imported, summary.total_messages), (1, 1));
    assert_eq!(db.metadata[PYTHON_KEY], python);
}

#[test]
fn short_exports_share_no_marker_with_python() {
    use sha2::{Digest, Sha256};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let options = setup(root);
    let data = fs::read(root.join("result.json")).unwrap();
    let python = format!("{}:{}", data.len(), hex::encode(Sha256::digest(&data)));

    // 9.14.2 would resume from a checkpoint with its own key and
    // fingerprint, without the override or pending attachments only 10.x
    // records. 10.x uses neither.
    let mut faults = Faults {
        fail_batch: 3,
        ..Default::default()
    };
    assert!(import(&mut faults, root, &media, &options).is_err());
    let saved: Value = serde_json::from_str(&faults.db.metadata[&marker_key(2)]).unwrap();
    assert_ne!(saved["fingerprint"], python.as_str());
    assert!(!faults.db.metadata.contains_key(PYTHON_KEY));

    // 9.x's checkpoint for the same short export grants 10.x nothing either.
    let mut db = MemoryStore::default();
    import(&mut db, root, &media, &options).unwrap();
    let python = json!({"fingerprint":python,"completed":[4],"started":-5}).to_string();
    db.set_metadata(PYTHON_KEY, &python).unwrap();
    assert!(matches!(
        import(&mut db, root, &media, &options),
        Err(Error::AlreadyImported { .. })
    ));
    assert_eq!(db.metadata[PYTHON_KEY], python);
}

// 9.14.2's own checkpoint key for account 2.
const PYTHON_KEY: &str = "import_progress_account_2";

#[test]
fn a_refused_import_writes_nothing_and_stays_refused() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let options = setup(root);
    let mut db = MemoryStore::default();
    import(&mut db, root, &media, &options).unwrap();
    let before = db.metadata.clone();
    // A populated chat needs --merge, on every retry of the same command.
    for _ in 0..2 {
        assert!(matches!(
            import(&mut db, root, &media, &options),
            Err(Error::AlreadyImported { .. })
        ));
        assert_eq!(db.metadata, before);
    }
}

#[test]
fn a_refused_export_leaves_another_exports_checkpoint() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let options = setup(root);
    let mut faults = Faults {
        fail_batch: 3,
        ..Default::default()
    };
    assert!(matches!(
        import(&mut faults, root, &media, &options),
        Err(Error::Storage(_))
    ));
    let saved = faults.db.metadata[&marker_key(2)].clone();
    let other = tempdir().unwrap();
    fs::write(
        other.path().join("result.json"),
        r#"{"id":4,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0,"text":"other"}]}"#,
    )
    .unwrap();
    faults.fail_batch = 0;
    assert!(matches!(
        import(&mut faults, other.path(), &media, &options),
        Err(Error::AlreadyImported { .. })
    ));
    assert_eq!(faults.db.metadata[&marker_key(2)], saved);
    let summary = import(&mut faults, root, &media, &options).unwrap();
    assert_eq!(summary.chats_skipped, 1);
    assert_eq!(faults.db.messages[&key(-5)].len(), 4);
}

#[test]
fn a_9x_checkpoint_is_never_written_or_cleared() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let options = setup(root);
    let mut db = MemoryStore::default();
    let python = json!({"fingerprint":"1:00","completed":[4],"started":-5}).to_string();
    db.set_metadata(PYTHON_KEY, &python).unwrap();
    import(&mut db, root, &media, &options).unwrap();
    assert_eq!(db.metadata[PYTHON_KEY], python);
}

#[test]
fn a_pending_checkpoint_survives_9x_writing_and_clearing_its_key() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    fs::write(
        root.join("result.json"),
        r#"{"id":4,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0,"file":"lost.bin"}]}"#,
    )
    .unwrap();
    let options = Options {
        account_id: 2,
        ..Default::default()
    };
    let mut db = MemoryStore::default();
    import(&mut db, root, &media, &options).unwrap();
    // 9.x imports another export, then clears its key when it finishes.
    db.set_metadata(
        PYTHON_KEY,
        r#"{"fingerprint":"1:00","completed":[],"started":7}"#,
    )
    .unwrap();
    db.set_metadata(PYTHON_KEY, "").unwrap();
    fs::write(root.join("lost.bin"), b"found").unwrap();
    let summary = import(&mut db, root, &media, &options).unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (0, 1));
}

/// Chat 4, then chat 5, with `lost.bin` missing. The first run finishes
/// with that attachment pending. Then chat 5 loses its rows and its
/// replay stops after one batch, so chat 5 holds the resume permission.
/// Last, chat 4 loses its rows and the attachment turns up.
fn removed_while_another_chat_replays(root: &Path, file_in_chat_4: bool) -> (Faults, Options) {
    let attachment = r#","file":"lost.bin""#;
    let (four, five) = if file_in_chat_4 {
        (attachment, "")
    } else {
        ("", attachment)
    };
    fs::write(
        root.join("result.json"),
        format!(
            r#"{{"chats":{{"list":[
        {{"id":4,"type":"personal_chat","messages":[{{"id":1,"date_unixtime":0{four}}},{{"id":2,"date_unixtime":1}}]}},
        {{"id":5,"type":"personal_chat","messages":[{{"id":1,"date_unixtime":0{five}}},{{"id":2,"date_unixtime":1}}]}}
    ]}}}}"#
        ),
    )
    .unwrap();
    let opts = Options {
        account_id: 2,
        batch_size: 1,
        ..Default::default()
    };
    let media = root.join("media");
    let mut db = Faults::default();
    import(&mut db, root, &media, &opts).unwrap();
    db.db.messages.remove(&key(5));
    db.fail_batch = db.batches + 2;
    assert!(import(&mut db, root, &media, &opts).is_err());
    let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
    assert_eq!(marker["started"], 5);
    db.fail_batch = 0;
    db.db.messages.remove(&key(4));
    fs::write(root.join("lost.bin"), b"found").unwrap();
    (db, opts)
}

#[test]
fn a_waiting_chat_does_not_retry_attachments_for_its_removed_rows() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let (mut db, opts) = removed_while_another_chat_replays(root, true);
    // Chat 5 finishes. Chat 4 waits, and its attachment is not published
    // while its message is gone.
    import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(db.db.messages[&key(5)].len(), 2);
    assert!(!db.db.messages.contains_key(&key(4)));
    assert!(!db.db.media.contains_key(&(key(4), 1)));
    let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
    assert_eq!(marker["retry_media"], json!({"4":[1]}));
    // The next run restores chat 4 and then its attachment.
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (2, 1));
    assert!(db.db.media.contains_key(&(key(4), 1)));
    assert!(db.db.metadata[&marker_key(2)].is_empty());
}

#[test]
fn a_waiting_chat_keeps_the_checkpoint_after_the_last_attachment_lands() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let (mut db, opts) = removed_while_another_chat_replays(root, false);
    // Chat 5's replay publishes the last pending attachment. Chat 4 still
    // waits, so the checkpoint stays.
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(summary.total_media, 1);
    assert!(!db.db.messages.contains_key(&key(4)));
    let marker: Value = serde_json::from_str(&db.db.metadata[&marker_key(2)]).unwrap();
    assert_eq!(marker["started"], Value::Null);
    // The next run restores chat 4 and skips the chat it just replayed.
    let summary = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(db.db.messages[&key(4)].len(), 2);
    assert_eq!((summary.chats_imported, summary.chats_skipped), (1, 1));
    assert!(db.db.metadata[&marker_key(2)].is_empty());
}

#[test]
fn attachment_sizes_the_archive_cannot_store_are_left_out() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("item.bin"), b"x").unwrap();
    fs::write(
        root.join("result.json"),
        r#"{"id":4,"type":"personal_chat","messages":[{"id":1,"date_unixtime":0,"file":"item.bin",
            "width":2147483648,"height":2147483647,"duration_seconds":4294967296}]}"#,
    )
    .unwrap();
    let opts = Options {
        account_id: 2,
        ..Default::default()
    };
    let mut db = MemoryStore::default();
    let summary = import(&mut db, root, &root.join("media"), &opts).unwrap();
    assert_eq!(summary.total_media, 1);
    let row = &db.media[&(key(4), 1)][0];
    assert_eq!(
        (row.width, row.height, row.duration),
        (None, Some(2_147_483_647), None)
    );
}

#[test]
fn refusal_identifies_the_populated_chat_and_count() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let messages = json!([message(1), message(2), message(3), message(4)]);
    fs::write(
        root.join("result.json"),
        format!(
            r#"{{"id":123456789,"type":"private_group","name":"Test Group","messages":{messages}}}"#
        ),
    )
    .unwrap();
    let mut db = MemoryStore::default();
    let options = Options::default();
    import(&mut db, root, &media, &options).unwrap();
    let error = import(&mut db, root, &media, &options)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("-123456789") && error.contains("4 messages") && error.contains("--merge"),
        "{error}"
    );
}

/// 9.x warns about each media file it cannot store and goes on.
#[test]
fn media_that_cannot_be_stored_is_a_warning() {
    let tmp = tempdir().unwrap();
    let (export, media) = (tmp.path().join("export"), tmp.path().join("media"));
    fs::create_dir(&export).unwrap();
    fs::create_dir(&media).unwrap();
    fs::write(export.join("a.bin"), b"synthetic").unwrap();
    // A file where the chat folder goes stops every copy.
    fs::write(media.join("4"), b"").unwrap();
    fs::write(
        export.join("result.json"),
        r#"{"id":4,"type":"personal_chat","messages":[
            {"id":1,"date_unixtime":0,"file":"a.bin"},
            {"id":2,"date_unixtime":0,"file":"gone.bin"},
            {"id":3,"date_unixtime":0,"file":"also-gone.bin"}]}"#,
    )
    .unwrap();
    let mut db = MemoryStore::default();
    let log = ta_say::capture();
    let summary = import(&mut db, &export, &media, &Options::default()).unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (3, 0));
    let said = log.take();
    let said: Vec<_> = said.iter().filter(|l| l.contains("Skipping")).collect();
    let missing = "WARNING - telegram_archive.telegram_import - Skipping imported media outside the export root or missing from the export";
    assert_eq!(
        said,
        [
            "WARNING - telegram_archive.telegram_import - Skipping imported media after a filesystem error (I/O error (AlreadyExists))",
            missing,
            missing,
        ]
    );
}
