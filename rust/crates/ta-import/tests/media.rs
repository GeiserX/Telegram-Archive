use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use ta_import::{media::*, *};
use tempfile::tempdir;

fn key() -> ChatKey {
    ChatKey {
        account_id: 1,
        chat_id: 4,
    }
}

fn write(root: &Path, messages: Vec<Value>) {
    fs::write(
        root.join("result.json"),
        format!(
            r#"{{"type":"personal_chat","id":4,"messages":{}}}"#,
            Value::Array(messages)
        ),
    )
    .unwrap();
    fs::create_dir_all(root.join("files")).unwrap();
    fs::write(root.join("files/item.bin"), b"test").unwrap();
}

fn row(id: i64) -> Value {
    json!({"id":id,"date_unixtime":0,"file":"files/item.bin","media_type":"video_file"})
}

#[test]
fn file_type_name_and_photo_precedence() {
    for (value, expected) in [
        ("animation", "animation"),
        ("video_file", "video"),
        ("video_message", "video_note"),
        ("voice_message", "voice"),
        ("audio_file", "audio"),
        ("sticker", "sticker"),
        ("other", "document"),
    ] {
        assert_eq!(
            detect_media(&json!({"file":"files/a","file_name":"b","media_type":value})),
            Some((expected, "files/a", "b"))
        );
    }
    assert_eq!(
        detect_media(&json!({"photo":"images/x","file":"files/a","file_name":"b"})),
        Some(("photo", "images/x", "x"))
    );
    assert_eq!(detect_media(&json!({"photo":true,"file":false})), None);
    assert_eq!(
        detect_media(&json!({"file":"files/a","file_name":2,"media_type":{}})),
        Some(("document", "files/a", "a"))
    );
}

#[test]
fn filename_budget_is_utf8_safe_and_deterministic() {
    assert_eq!(sanitize_media_filename(r"..\dir/COM¹.txt. "), "_COM¹.txt");
    assert_eq!(sanitize_media_filename("a\n:b*?"), "a__b__");
    assert_eq!(sanitize_media_filename(".."), "_");
    let name = format!("../../{}.txt", "界".repeat(100));
    let out = build_media_filename("import_4_1", &name, 143);
    assert!(out.len() <= 103 && out.starts_with("import_4_1_界") && out.ends_with(".txt"));
    assert_eq!(build_media_filename("id", "abc", 12), "id_a9993e36");
    assert_eq!(build_media_filename("id", "abc.txt", 6), "id.txt");
    assert_eq!(build_media_filename("id", "abc.txt", 2), "id");
}

#[test]
fn imported_bytes_natural_keys_and_adoption_are_scoped() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    write(root, vec![row(1)]);
    let mut db = MemoryStore::default();
    import(&mut db, root, &media, &Options::default()).unwrap();
    let file = lookup(&mut db, key(), "1_video").unwrap().unwrap();
    assert_eq!(file.id, "import_4_1");
    assert_eq!(file.viewer_key().as_deref(), Some("1_video"));
    assert_eq!(file.file_path, "account_1_4/import_4_1_item.bin");
    let abs = media.join(&file.file_path);
    assert_eq!(fs::read(&abs).unwrap(), b"test");
    assert!(file.reusable(&media));
    assert_eq!(
        resolve_stored_media_path(root, abs.to_str().unwrap()),
        Some(abs.clone())
    );
    for bad in ["../x", "4/../../x", "..\\x", ""] {
        assert_eq!(resolve_stored_media_path(root, bad), None);
    }
    for wrong in ["1_photo", "1_", "import_4_1"] {
        assert_eq!(lookup(&mut db, key(), wrong).unwrap(), None);
    }
    for wrong in [
        ChatKey {
            account_id: 2,
            ..key()
        },
        ChatKey {
            chat_id: 5,
            ..key()
        },
    ] {
        assert_eq!(lookup(&mut db, wrong, "1_video").unwrap(), None);
        assert_eq!(reconcile(&mut db, wrong, 1, "photo").unwrap(), None);
    }
    let mut other = file.clone();
    other.id = "4_1_video".to_owned();
    other.downloaded = false;
    db.upsert_media(key(), other.clone()).unwrap();
    assert_eq!(
        lookup(&mut db, key(), "1_video").unwrap(),
        Some(file.clone())
    );
    other.downloaded = true;
    db.upsert_media(key(), other.clone()).unwrap();
    assert_eq!(
        lookup(&mut db, key(), "1_video").unwrap(),
        Some(other.clone())
    );
    let adopted = reconcile(&mut db, key(), 1, "video_note").unwrap().unwrap();
    assert_eq!(adopted.id, other.id);
    assert_eq!(
        lookup(&mut db, key(), "1_video_note").unwrap(),
        Some(adopted)
    );
    fs::write(&abs, b"x").unwrap();
    assert!(!file.reusable(&media));
    fs::remove_file(abs).unwrap();
    assert!(!file.reusable(&media));
    db.media.get_mut(&(key(), 1)).unwrap().remove(0);
    let opts = Options {
        merge: true,
        ..Default::default()
    };
    let replay = import(&mut db, root, &media, &opts).unwrap();
    assert_eq!(replay.total_media, 0);
    assert_eq!(db.media[&(key(), 1)].len(), 1);
}

#[test]
fn missing_unsafe_and_unwritable_files_leave_messages_intact() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let mut messages: Vec<_> = [
        "../item",
        "files/../files/item.bin",
        "/files/item.bin",
        "C:\\file",
        "missing",
        "files",
        "files\\item.bin",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, path)| json!({"id":i+1,"date_unixtime":1,"file":path}))
    .collect();
    messages
        .push(json!({"id":8,"date_unixtime":1,"file":"files/item.bin","file_name":"../CON.bin"}));
    write(root, messages);
    fs::create_dir_all(media.join("account_1_4")).unwrap();
    let existing = media.join("account_1_4/import_4_7_item.bin");
    fs::write(&existing, b"kept").unwrap();
    let mut db = MemoryStore::default();
    let summary = import(&mut db, root, &media, &Options::default()).unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (8, 1));
    assert_eq!(summary.details[0].skipped_media, 7);
    assert_eq!(fs::read(existing).unwrap(), b"kept");
    assert_eq!(db.media[&(key(), 8)][0].file_name, "import_4_8__CON.bin");
    let summary = import(
        &mut MemoryStore::default(),
        root,
        &root.join("result.json"),
        &Options::default(),
    )
    .unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (8, 0));
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_control_source_components_and_destination() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let outside = tempdir().unwrap();
    let mut db = MemoryStore::default();
    let options = Options::default();
    let control = root.join("result.json");
    fs::write(outside.path().join("export"), br#"{"id":4,"messages":[]}"#).unwrap();
    symlink(outside.path().join("export"), &control).unwrap();
    assert!(matches!(
        import(&mut db, root, &media, &options),
        Err(Error::MissingExport)
    ));
    fs::remove_file(control).unwrap();
    write(
        root,
        vec![
            row(1),
            json!({"id":2,"date_unixtime":0,"file":"link/item.bin"}),
            json!({"id":3,"date_unixtime":0,"file":"linked.bin"}),
        ],
    );
    symlink(root.join("files"), root.join("link")).unwrap();
    symlink(root.join("files/item.bin"), root.join("linked.bin")).unwrap();
    fs::create_dir(&media).unwrap();
    symlink(outside.path(), media.join("account_1_4")).unwrap();
    assert_eq!(
        import(&mut db, root, &media, &options).unwrap().total_media,
        0
    );
    assert!(!outside.path().join("import_4_1_item.bin").exists());
    fs::remove_file(media.join("account_1_4")).unwrap();
    fs::create_dir(media.join("account_1_4")).unwrap();
    symlink(
        outside.path().join("missing"),
        media.join("account_1_4/import_4_1_item.bin"),
    )
    .unwrap();
    assert_eq!(
        import(&mut MemoryStore::default(), root, &media, &options)
            .unwrap()
            .total_media,
        0
    );
    assert!(!outside.path().join("missing").exists());
    fs::remove_file(media.join("account_1_4/import_4_1_item.bin")).unwrap();
    assert_eq!(
        import(&mut MemoryStore::default(), root, &media, &options)
            .unwrap()
            .total_media,
        1
    );
}

#[test]
fn photo_dimensions_and_explicit_metadata() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        vec![
            json!({"id":1,"date_unixtime":1,"photo":"files/a.png"}),
            json!({"id":2,"date_unixtime":1,"photo":"files/a.png","width":10,"height":11}),
            json!({"id":3,"date_unixtime":1,"file":"files/item.bin","mime_type":"video/mp4","duration_seconds":12}),
        ],
    );
    fs::write(
        root.join("files/a.png"),
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x03\x00\x00\x00\x02",
    )
    .unwrap();
    let mut db = MemoryStore::default();
    import(&mut db, root, &root.join("media"), &Options::default()).unwrap();
    let file = |id| &db.media[&(key(), id)][0];
    assert_eq!((file(1).width, file(1).height), (Some(3), Some(2)));
    assert_eq!((file(2).width, file(2).height), (Some(10), Some(11)));
    assert_eq!(file(3).mime_type.as_deref(), Some("video/mp4"));
    assert_eq!(file(3).duration, Some(12));
}

#[test]
fn unpaired_surrogate_in_a_filename_does_not_lose_the_batch() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write(root, vec![]);
    fs::write(
        root.join("result.json"),
        br#"{"id":4,"type":"personal_chat","messages":[
        {"id":1,"date_unixtime":0,"file":"files/item.bin","file_name":"bad-\ud800.bin"},
        {"id":2,"date_unixtime":1,"file":"files/item.bin","file_name":"good-\ud83d\ude00.bin"}
    ]}"#,
    )
    .unwrap();
    let mut db = MemoryStore::default();
    let summary = import(&mut db, root, &root.join("media"), &Options::default()).unwrap();
    assert_eq!(summary.total_messages, 2);
    assert_eq!(db.media[&(key(), 2)][0].file_name, "import_4_2_good-😀.bin");
}

#[test]
fn shared_root_separates_accounts_and_keeps_legacy_paths() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let media = root.join("media");
    let mut db = MemoryStore::default();
    write(root, vec![row(1)]);
    let mut opts = Options {
        chat_id_override: Some(4),
        ..Default::default()
    };
    import(&mut db, root, &media, &opts).unwrap();
    let mut first = db.media[&(key(), 1)][0].clone();
    fs::write(root.join("files/item.bin"), b"second").unwrap();
    opts.account_id = 2;
    assert_eq!(import(&mut db, root, &media, &opts).unwrap().total_media, 1);
    let other = ChatKey {
        account_id: 2,
        ..key()
    };
    let second = db.media[&(other, 1)][0].clone();
    assert_eq!(first.id, second.id);
    assert_ne!(first.file_path, second.file_path);
    assert_eq!(fs::read(media.join(&first.file_path)).unwrap(), b"test");
    assert_eq!(fs::read(media.join(&second.file_path)).unwrap(), b"second");

    let legacy = format!("4/{}", first.file_name);
    fs::create_dir(media.join("4")).unwrap();
    fs::rename(media.join(&first.file_path), media.join(&legacy)).unwrap();
    first.file_path = legacy;
    db.upsert_media(key(), first.clone()).unwrap();
    opts.account_id = 1;
    opts.merge = true;
    assert_eq!(import(&mut db, root, &media, &opts).unwrap().total_media, 1);
    assert_eq!(db.media[&(key(), 1)][0], first);

    let moved = ChatKey {
        chat_id: 7,
        ..key()
    };
    first.message_id = 2;
    db.upsert_media(moved, first.clone()).unwrap();
    assert!(db.media_rows(key(), 1).unwrap().is_empty());
    assert_eq!(db.media_rows(moved, 2).unwrap(), vec![first]);
    assert_eq!(db.media_rows(other, 1).unwrap(), vec![second]);
}
