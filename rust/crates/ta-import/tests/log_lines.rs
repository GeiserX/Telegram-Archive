// SPDX-License-Identifier: GPL-3.0-or-later
//! The lines of an import, with 9.16.0's words. They name no chat, person or
//! file.
use serde_json::{Value, json};
use std::{fs, path::Path};
use ta_import::*;
use tempfile::tempdir;

fn message(id: i64) -> Value {
    json!({"id":id,"date_unixtime":0,"from":"Private Person","from_id":"user3","text":"private text"})
}

fn run(root: &Path, export: &str, options: &Options) -> Vec<String> {
    fs::write(root.join("result.json"), export).unwrap();
    let log = ta_say::capture();
    let done = import(
        &mut MemoryStore::default(),
        root,
        &root.join("media"),
        options,
    );
    let said = log.take();
    done.unwrap();
    assert!(
        !said.iter().any(|l| l.to_lowercase().contains("private p")
            || l.contains("private t")
            || l.contains(".bin")),
        "{said:?}"
    );
    said
}

fn options() -> Options {
    Options {
        account_id: 2,
        batch_size: 2,
        ..Default::default()
    }
}

#[test]
fn an_import_logs_its_chats_progress_and_totals() {
    let dir = tempdir().unwrap();
    let messages = json!([message(1), message(2), message(3)]);
    let export = format!(
        r#"{{"personal_information":{{"user_id":3}},"chats":{{"list":[
            {{"id":0,"name":"No id","type":"personal_chat","messages":[]}},
            {{"id":4,"name":"Private Person","type":"personal_chat","messages":{messages}}}]}}}}"#
    );
    assert_eq!(
        run(dir.path(), &export, &options()),
        [
            "INFO - telegram_archive.telegram_import - Reading result.json...",
            "WARNING - telegram_archive.telegram_import - Skipping a chat entry with no ID",
            "INFO - telegram_archive.telegram_import - Importing chat (type: personal_chat)",
            "INFO - telegram_archive.telegram_import -   Progress: 2 messages",
            "INFO - telegram_archive.telegram_import - Imported 3 messages and 0 media files",
        ]
    );
    let dry = Options {
        dry_run: true,
        ..options()
    };
    let said = run(dir.path(), &export, &dry);
    assert_eq!(
        said[said.len() - 2..],
        [
            "INFO - telegram_archive.telegram_import -   Progress: 2 messages",
            "INFO - telegram_archive.telegram_import - Would import 3 messages and 0 media files",
        ]
    );
}

#[test]
fn an_import_logs_what_it_leaves_out() {
    let dir = tempdir().unwrap();
    let messages = json!([
        message(8),
        {"id":9},
        {"date_unixtime":0},
        {"id":10,"date_unixtime":0,"from_id":"user3","file":"files/absent.bin"},
    ]);
    // The type is the export's word. Any other text stays out of the log.
    let export = format!(
        r#"{{"chats":{{"list":[{{"id":4,"name":"N","type":"Private Person","messages":{messages}}}]}}}}"#
    );
    assert_eq!(
        run(dir.path(), &export, &options()),
        [
            "INFO - telegram_archive.telegram_import - Reading result.json...",
            "WARNING - telegram_archive.telegram_import - personal_information not seen before chats \u{2014} messages will carry no is_outgoing flag",
            "INFO - telegram_archive.telegram_import - Importing chat (type: unknown)",
            "WARNING - telegram_archive.telegram_import - Skipping message 9: no valid date",
            "WARNING - telegram_archive.telegram_import - Skipping imported media outside the export root or missing from the export",
            "INFO - telegram_archive.telegram_import -   Progress: 2 messages",
            "WARNING - telegram_archive.telegram_import - Export starts at message id 8, not the chat head - sweep cursor left unchanged so the next backup run can still fetch the older history",
            "INFO - telegram_archive.telegram_import - Imported 2 messages and 0 media files",
        ]
    );
}

/// 9.x takes ids below 2^63 on both sides. The line does not hold the number.
#[test]
fn an_import_logs_an_id_out_of_range() {
    let dir = tempdir().unwrap();
    let line =
        "WARNING - telegram_archive.telegram_import - Skipping a message whose id is out of range";
    for (id, count) in [
        ("9223372036854775808", 1),
        ("-9223372036854775808", 1),
        ("99999999999999999999999", 1),
        ("9223372036854775807", 0),
        ("-9223372036854775807", 0),
        ("1.5", 0),
    ] {
        let export = format!(
            r#"{{"id":4,"type":"personal_chat","messages":[{{"id":{id},"date_unixtime":0,"text":""}}]}}"#
        );
        let said = run(dir.path(), &export, &options());
        let warned: Vec<_> = said.iter().filter(|l| l.contains("range")).collect();
        assert_eq!(warned, vec![line; count], "{id}: {said:?}");
        let digits = id.trim_start_matches('-');
        assert!(
            count == 0 || !said.iter().any(|l| l.contains(digits)),
            "{said:?}"
        );
    }
}

/// The override takes the first chat. The others are said once.
#[test]
fn an_import_logs_that_the_override_takes_one_chat() {
    let dir = tempdir().unwrap();
    let line = "INFO - telegram_archive.telegram_import - --chat-id provided with multi-chat export; only importing first chat";
    let options = Options {
        chat_id_override: Some(4),
        ..options()
    };
    for (chats, count) in [(1, 0), (3, 1)] {
        let list: Vec<_> = (0..chats)
            .map(|n| json!({"id":n + 5,"type":"personal_chat","messages":[message(1)]}))
            .collect();
        let export = json!({"chats":{"list":list}}).to_string();
        let said = run(dir.path(), &export, &options);
        assert_eq!(
            said.iter().filter(|l| *l == line).count(),
            count,
            "{said:?}"
        );
    }
}

/// The folder of a chat that is a file or leads elsewhere takes no media.
#[cfg(unix)]
#[test]
fn an_import_logs_a_folder_it_cannot_use() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("files")).unwrap();
    fs::write(root.join("files/item.bin"), b"bytes").unwrap();
    fs::create_dir(root.join("media")).unwrap();
    fs::write(root.join("media/4"), b"").unwrap();
    std::os::unix::fs::symlink(root.join("files"), root.join("media/5")).unwrap();
    for (chat, line) in [
        (
            4,
            "WARNING - telegram_archive.telegram_import - Skipping imported media after a filesystem error (I/O error (AlreadyExists))",
        ),
        (
            5,
            "WARNING - telegram_archive.telegram_import - Skipping imported media with an unsafe destination",
        ),
    ] {
        let export = json!({"id":chat,"type":"personal_chat","messages":[
            {"id":1,"date_unixtime":0,"from_id":"user3","file":"files/item.bin"}
        ]});
        let said = run(root, &export.to_string(), &Options::default());
        let warned: Vec<_> = said
            .iter()
            .filter(|l| l.contains(" imported media "))
            .collect();
        assert_eq!(warned, [line], "{said:?}");
    }
}

#[test]
fn an_html_import_logs_the_number_of_files() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("messages.html"),
        r#"<div class="page_header"><div class="text bold">Private Person</div></div><div class="history"></div>"#,
    )
    .unwrap();
    let log = ta_say::capture();
    let options = Options {
        chat_id_override: Some(4),
        ..options()
    };
    let _ = import(
        &mut MemoryStore::default(),
        dir.path(),
        dir.path(),
        &options,
    );
    assert_eq!(
        log.take()[0],
        "INFO - telegram_archive.telegram_import - Detected HTML export format (1 file(s))"
    );
}

/// An import that goes on after an interruption counts the finished chats.
#[test]
fn a_resumed_import_logs_the_finished_chats() {
    let dir = tempdir().unwrap();
    let export = format!(
        r#"{{"chats":{{"list":[{{"id":4,"type":"personal_chat","messages":[{}]}},{{"id":5,"type":"personal_chat","messages":[{}]}}]}}}}"#,
        message(1),
        message(1)
    );
    fs::write(dir.path().join("result.json"), export).unwrap();
    let mut db = MemoryStore::default();
    let media = dir.path().join("media");
    assert!(import(&mut Interrupted(&mut db), dir.path(), &media, &options()).is_err());
    let log = ta_say::capture();
    import(&mut db, dir.path(), &media, &options()).unwrap();
    assert_eq!(
        log.take()[1],
        "INFO - telegram_archive.telegram_import - Resuming interrupted import: 1 chat(s) already complete"
    );
}

/// Fails the messages of the second chat.
struct Interrupted<'a>(&'a mut MemoryStore);

impl Storage for Interrupted<'_> {
    fn metadata(&mut self, k: &str) -> Result<Option<String>> {
        self.0.metadata(k)
    }
    fn set_metadata(&mut self, k: &str, v: &str) -> Result<()> {
        self.0.set_metadata(k, v)
    }
    fn message_count(&mut self, k: ChatKey) -> Result<i64> {
        self.0.message_count(k)
    }
    fn chat_names(&mut self, k: ChatKey) -> Result<Option<Names>> {
        self.0.chat_names(k)
    }
    fn upsert_chat(&mut self, k: ChatKey, p: ChatPatch) -> Result<()> {
        self.0.upsert_chat(k, p)
    }
    fn user_names(&mut self, id: i64) -> Result<Option<Names>> {
        self.0.user_names(id)
    }
    fn set_first_name(&mut self, id: i64, n: &str) -> Result<()> {
        self.0.set_first_name(id, n)
    }
    fn upsert_messages(&mut self, k: ChatKey, m: Vec<Message>) -> Result<Vec<i64>> {
        if self.0.messages.len() == 1 {
            return Err(Error::Storage("interrupted batch".into()));
        }
        self.0.upsert_messages(k, m)
    }
    fn media_rows(&mut self, k: ChatKey, id: i64) -> Result<Vec<media::Media>> {
        self.0.media_rows(k, id)
    }
    fn upsert_media(&mut self, k: ChatKey, m: media::Media) -> Result<()> {
        self.0.upsert_media(k, m)
    }
    fn publish_media(&mut self, k: ChatKey, m: media::Media) -> Result<bool> {
        self.0.publish_media(k, m)
    }
    fn refresh_media(&mut self, k: ChatKey, m: media::Media) -> Result<bool> {
        self.0.refresh_media(k, m)
    }
    fn advance_sync(&mut self, k: ChatKey, s: i64) -> Result<()> {
        self.0.advance_sync(k, s)
    }
}
