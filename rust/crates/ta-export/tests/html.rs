use serde_json::json;
use std::{
    cell::Cell,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    rc::Rc,
};
use ta_export::{html::*, media::*, *};

struct Source {
    rows: Vec<Value>,
    released: Rc<Cell<bool>>,
    fail: bool,
}
struct Snapshot(Rc<Cell<bool>>);
impl Drop for Snapshot {
    fn drop(&mut self) {
        self.0.set(true)
    }
}
impl ChatSource for Source {
    fn messages(&mut self, q: ChatQuery, render: bool) -> io::Result<Rows<'_>> {
        assert!(render);
        assert_eq!((q.account_id, q.chat_id), (1, -3));
        let guard = Snapshot(self.released.clone());
        let iter = self.rows.drain(..).map(move |v| {
            let _ = &guard;
            Ok(v)
        });
        let failure = self.fail.then(|| Err(io::Error::other("fixture")));
        Ok(Box::new(iter.chain(failure)))
    }
}
struct Sink {
    released: Rc<Cell<bool>>,
    bytes: Vec<u8>,
    largest: usize,
}
impl Write for Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        assert!(self.released.get(), "database still held");
        assert!(data.len() <= CHUNK);
        self.largest = self.largest.max(data.len());
        self.bytes.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn write(
    rows: Vec<Value>,
    fail: bool,
    options: &HtmlExportOptions,
    media: &mut dyn MediaSource,
) -> (io::Result<Summary>, Sink) {
    let mut db = Source {
        rows,
        released: Rc::default(),
        fail,
    };
    let mut sink = Sink {
        released: db.released.clone(),
        bytes: vec![],
        largest: 0,
    };
    let mut html = HtmlExport {
        options,
        media,
        timezone: export_timezone(Some("Europe/Madrid")),
        version: "fixture",
    };
    let result = html.write(
        &mut db,
        &json!({"account_id":1,"id":-3,"title":"A & B"}),
        &parse_export_window(None, None, Some("2025-01-01")).unwrap(),
        &mut sink,
    );
    (result, sink)
}

// Use an independent reader for CRC, descriptors, compression and names.
struct Archive(Vec<u8>);
impl Archive {
    fn open(sink: Sink) -> Self {
        let mut zip = zip::ZipArchive::new(io::Cursor::new(&sink.bytes)).unwrap();
        for i in 0..zip.len() {
            // Reading an entry to its end checks its CRC.
            let mut entry = zip.by_index(i).unwrap();
            io::copy(&mut entry, &mut io::sink()).unwrap();
        }
        Self(sink.bytes)
    }
    fn read(&self, name: &str) -> Vec<u8> {
        let mut zip = zip::ZipArchive::new(io::Cursor::new(&self.0)).unwrap();
        let mut entry = zip
            .by_name(&format!("ChatExport_A  B/{name}"))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut out = Vec::new();
        io::Read::read_to_end(&mut entry, &mut out).unwrap();
        out
    }
    fn text(&self, name: &str) -> String {
        String::from_utf8(self.read(name)).unwrap()
    }
}
fn options() -> HtmlExportOptions {
    HtmlExportOptions {
        media: MEDIA_KINDS.into_iter().collect(),
        ..Default::default()
    }
}

#[test]
fn offline_page_matches_reference() {
    let rows = serde_json::from_str(include_str!("fixtures/rows.json")).unwrap();
    let (stats, sink) = write(rows, false, &Default::default(), &mut LocalMedia(None));
    assert_eq!(stats.unwrap().skipped[&Skip::NotIncluded], 1);
    let archive = Archive::open(sink);
    assert_eq!(
        archive.text("messages.html"),
        include_str!("fixtures/messages.html")
    );
    assert_eq!(
        archive.text("css/style.css"),
        include_str!("../../../../telegram_archive/web/static/export/style.css")
    );
    let index = archive.text("index.html");
    assert!(index.contains(
        "Filtered export, not the full history.</strong> changed_since: 2025-01-01T00:00:00"
    ));
    assert!(index.contains("none (text only)") && !index.contains("MB"));
    assert!(index.contains("01.07.2026 11:00 to 02.07.2026 05:00, 4 messages"));
}
#[test]
fn empty_and_failed_spools() {
    let (stats, sink) = write(vec![], false, &options(), &mut LocalMedia(None));
    assert_eq!(stats.unwrap().pages[0].count, 0);
    let a = Archive::open(sink);
    assert!(a.text("index.html").contains("no messages in this export"));
    assert!(a.text("messages.html").contains("script-src 'none'"));
    let (err, sink) = write(
        vec![json!({"id":1})],
        true,
        &options(),
        &mut LocalMedia(None),
    );
    assert!(err.is_err() && sink.released.get() && sink.bytes.is_empty());
}

#[test]
fn mismatched_transcript_aborts_before_zip_output() {
    let (result, sink) = write(
        vec![json!({"id":1,"transcripts":[{"account_id":2,"message_id":1}]})],
        false,
        &options(),
        &mut LocalMedia(None),
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(sink.released.get() && sink.bytes.is_empty());
}

#[test]
fn utf16_nesting_overlap_and_schemes() {
    for (ty, expected) in [
        ("bold", "<strong>x</strong>"),
        ("italic", "<em>x</em>"),
        ("underline", "<u>x</u>"),
        ("strikethrough", "<s>x</s>"),
        (
            "spoiler",
            r#"<span class="tg-spoiler" tabindex="0">x</span>"#,
        ),
        ("pre", r#"<pre class="tg-pre"><code>x</code></pre>"#),
        ("code", r#"<code class="tg-code">x</code>"#),
        (
            "blockquote",
            r#"<blockquote class="tg-blockquote">x</blockquote>"#,
        ),
        ("mention", r#"<span class="tg-mention">x</span>"#),
        ("mention_name", r#"<span class="tg-mention">x</span>"#),
        ("custom_emoji", "x"),
    ] {
        assert_eq!(
            render_text("👍 x", &json!([{"type":ty,"offset":3,"length":1}])),
            format!("👍 {expected}")
        );
    }
    assert_eq!(
        render_text("a👍b", &json!([{"type":"bold","offset":2,"length":2}])),
        "a<strong>👍b</strong>"
    );
    assert_eq!(
        render_text(
            "overlap here now",
            &json!([{"type":"italic","offset":5,"length":11},{"type":"bold","offset":0,"length":10}])
        ),
        "<strong>overl<em>ap he</em></strong>re now"
    );
    assert_eq!(
        render_text(
            "a <b>",
            &json!([{"type":"bold","offset":"0","length":true},null])
        ),
        "a &lt;b&gt;"
    );
    assert_eq!(
        render_text(
            "x",
            &json!([{"type":"text_url","offset":0,"length":1,"url":"tg://x?a&b"}])
        ),
        r#"<a href="tg://x?a&amp;b" target="_blank" rel="noopener noreferrer">x</a>"#
    );
    assert!(safe_href("tg://x", false).is_none());
    for url in [
        "//x",
        "\u{1}https://x",
        " javascript://x",
        "data:text/html",
        "JavaScript://x",
    ] {
        assert_eq!(
            render_text(
                "x",
                &json!([{"type":"text_url","url":url,"offset":0,"length":1}])
            ),
            "x"
        );
    }
    let link = render_text("go https://x & <script>", &Value::Null);
    assert_eq!(
        link,
        r#"go <a href="https://x" target="_blank" rel="noopener noreferrer">https://x</a> &amp; &lt;script&gt;"#
    );
    assert_eq!(
        render_text(
            "https://x",
            &json!([{"type":"code","offset":0,"length":99}])
        ),
        r#"<code class="tg-code">https://x</code>"#
    );
    assert_eq!(
        render_text("a@b.c", &json!([{"type":"email","offset":0,"length":5}])),
        r#"<a href="mailto:a@b.c">a@b.c</a>"#
    );
}

#[test]
fn names_and_containment() {
    assert_eq!(safe_top_name(&"Ф".repeat(200)), "Ф".repeat(50));
    assert_eq!(safe_top_name("../🎉"), "chat");
    assert_eq!(
        media_entry_name("files", 1, 2, r"..\..\a.PDF"),
        "files/1_2.PDF"
    );
    for bad in [
        ".pdf",
        "a.js",
        "a.SVG",
        "b.htm",
        "file.longextension",
        "x.xml",
        "x.a?b",
        "../../x",
    ] {
        assert_eq!(media_entry_name("files", 1, 2, bad), "files/1_2");
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("media");
    fs::create_dir_all(root.join("-7")).unwrap();
    fs::write(root.join("-7/pic"), "data").unwrap();
    fs::write(dir.path().join("outside"), "other").unwrap();
    for path in [
        "7/pic",
        "-7/pic",
        r"C:\moved\media\7\pic",
        "/moved/media/-7/pic",
    ] {
        assert_eq!(
            media_source(path, &root, -7, |_, _, _| false).unwrap(),
            root.join("-7/pic").canonicalize().unwrap()
        );
    }
    // The legacy fallback holds only for the exported chat's own two folders,
    // even when the owner check would confirm anything.
    for (path, chat) in [
        ("7/pic", 7),
        ("7/pic", -3),
        ("7/pic", -1_000_000_000_007),
        ("1000000000007/pic", -7),
    ] {
        assert!(
            media_source(path, &root, chat, |_, _, _| true).is_none(),
            "{path} {chat}"
        );
    }
    fs::create_dir_all(root.join("5")).unwrap();
    fs::write(root.join("5/old"), "data").unwrap();
    fs::write(root.join("5/unnamed"), "user chat 5").unwrap();
    // The shared old folder `5` serves only the row's own file, when the check
    // binds the real file there to the row that names it in the current
    // folder (migration 013 rewrote it there).
    let old = root.join("5/old").canonicalize().unwrap();
    for (path, chat) in [("-5/old", -5), ("-1000000000005/old", -1_000_000_000_005)] {
        assert!(media_source(path, &root, chat, |_, _, _| false).is_none());
        let bound = |stored: &str, fallback: &str, file: &Path| {
            stored == path && fallback == "5/old" && file == old
        };
        assert_eq!(media_source(path, &root, chat, bound).unwrap(), old);
        let unnamed = path.replace("old", "unnamed");
        assert!(media_source(&unnamed, &root, chat, bound).is_none());
    }
    // No check is asked for a file that is not there.
    assert!(media_source("-5/gone", &root, -5, |_, _, _| panic!("asked")).is_none());
    assert!(media_source("-6/old", &root, -6, |_, _, _| true).is_none());
    assert!(media_source("-5/old", &root, -6, |_, _, _| true).is_none());
    for bad in [
        "../outside",
        "/other/outside",
        "-7/../../outside",
        r"..\outside",
    ] {
        assert!(media_source(bad, &root, -7, |_, _, _| true).is_none());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.path().join("outside"), root.join("link")).unwrap();
        assert!(media_source("link", &root, -7, |_, _, _| true).is_none());
    }
}

// The backup and the listener write through a chat folder that is a link to
// another disk, as 9.x does, so the export reads those files too. A link to a
// file elsewhere, and a link deeper than the chat folder, stay refused.
#[cfg(unix)]
#[test]
fn a_linked_chat_folder_exports_its_files() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("media");
    let disk = dir.path().join("disk");
    fs::create_dir_all(disk.join("deeper")).unwrap();
    fs::create_dir_all(root.join("8")).unwrap();
    symlink(&disk, root.join("7")).unwrap();
    symlink(&disk, root.join("8/sub")).unwrap();
    symlink(&disk, root.join("avatars")).unwrap();
    fs::write(disk.join("pic"), "data").unwrap();
    fs::write(disk.join("deeper/pic"), "deep").unwrap();
    fs::write(dir.path().join("outside"), "other").unwrap();
    symlink(dir.path().join("outside"), disk.join("link")).unwrap();
    symlink(disk.join("pic"), disk.join("alias")).unwrap();
    let stored = root.join("7/pic");
    for path in ["7/pic", stored.to_str().unwrap()] {
        assert_eq!(
            media_source(path, &root, 7, |_, _, _| false).unwrap(),
            disk.join("pic").canonicalize().unwrap(),
            "{path}"
        );
    }
    for path in [
        "7/link",
        "7/alias",
        "7/deeper/pic",
        "8/sub/pic",
        "avatars/pic",
    ] {
        assert!(
            media_source(path, &root, 7, |_, _, _| true).is_none(),
            "{path}"
        );
    }
}

// Rows the archive holds: (account, chat, stored path, file size, content
// hash), as in media and media_versions. The two reads stand in for
// `LEGACY_ROWS` and `LEGACY_CLAIMS`; the LIKE narrowing is left out, since
// `confirm_legacy` matches every path exactly.
type Row<'a> = (i64, i64, &'a str, Option<i64>, Option<&'a str>);
struct Owned<'a> {
    root: &'a Path,
    rows: &'a [Row<'a>],
}
impl MediaSource for Owned<'_> {
    fn resolve(&self, stored: &str, account_id: i64, chat_id: i64) -> Option<PathBuf> {
        media_source(stored, self.root, chat_id, |stored, fallback, file| {
            self.confirms(account_id, chat_id, stored, fallback, file)
        })
    }
    fn confirms(
        &self,
        account_id: i64,
        chat_id: i64,
        stored: &str,
        fallback: &str,
        file: &Path,
    ) -> bool {
        let own = |account, chat| (account, chat) == (account_id, chat_id);
        confirm_legacy(
            self.root,
            stored,
            fallback,
            file,
            |_| {
                Some(
                    self.rows
                        .iter()
                        .filter(|&&(account, chat, ..)| own(account, chat))
                        .map(|&(_, _, path, size, hash)| {
                            (path.to_owned(), size, hash.map(str::to_owned))
                        })
                        .collect(),
                )
            },
            |chats, _| {
                Some(
                    self.rows
                        .iter()
                        .filter(|&&(account, chat, ..)| {
                            chats.contains(&chat) && !own(account, chat)
                        })
                        .map(|&(_, _, path, ..)| path.to_owned())
                        .collect(),
                )
            },
        )
    }
}

#[test]
fn legacy_folder_fallback_stays_inside_the_exported_chat() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("media");
    for (folder, name, data) in [
        ("3", "111111111111_own.bin", "own"),
        ("3", "222222222222_same.bin", "user"),
        ("3", "333333333333_size.bin", "own"),
        ("3", "444444444444_hash.bin", "shared"),
        ("3", "555555555555_bad.bin", "user"),
        ("3", "legacy.bin", "own"),
        ("3", "666666666666_alt.bin", "own"),
        ("4", "111111111111_own.bin", "other"),
    ] {
        fs::create_dir_all(root.join(folder)).unwrap();
        fs::write(root.join(folder).join(name), data).unwrap();
    }
    let sha = |data: &str| {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(data))
    };
    let (shared, own) = (sha("shared"), sha("own"));
    // The export is of chat -3 in account 1. Migration 013 rewrote its rows to
    // `-3/` and left the files in `3/`, which is also user chat 3's folder.
    let rows: [Row; 13] = [
        // 1: no other chat names the file, and its name and size match.
        (1, -3, "/old/media/-3/111111111111_own.bin", Some(3), None),
        // 2: user chat 3 has its own file of that name and size there.
        (1, -3, "-3/222222222222_same.bin", Some(4), None),
        (1, 3, "3/222222222222_same.bin", Some(4), None),
        // 3: the size differs from the one the row records.
        (1, -3, "-3/333333333333_size.bin", Some(99), None),
        // 4: the content hash binds it, even though user chat 3 names it.
        (
            1,
            -3,
            "-3/444444444444_hash.bin",
            Some(6),
            Some(shared.as_str()),
        ),
        (
            1,
            3,
            "3/444444444444_hash.bin",
            Some(6),
            Some(shared.as_str()),
        ),
        // 5: a recorded hash that differs refuses the file, whatever its size.
        (
            1,
            -3,
            "-3/555555555555_bad.bin",
            Some(4),
            Some(own.as_str()),
        ),
        // 6: a name without a Telegram file id binds only by hash.
        (1, -3, "-3/legacy.bin", Some(3), None),
        // 7: a row of -3 in another account naming the file is a claim too.
        (1, -3, "-3/666666666666_alt.bin", Some(3), None),
        (2, -3, "3/666666666666_alt.bin", Some(3), None),
        // 8: another chat's folder is never reached.
        (1, -3, "-4/111111111111_own.bin", Some(5), None),
        // Rows of chats that never wrote to `3/` claim nothing there.
        (1, -5, "3/111111111111_own.bin", Some(3), None),
        (1, 7, "3/111111111111_own.bin", Some(3), None),
    ];
    let (result, sink) = write(
        [
            "-3/111111111111_own.bin",
            "-3/222222222222_same.bin",
            "-3/333333333333_size.bin",
            "-3/444444444444_hash.bin",
            "-3/555555555555_bad.bin",
            "-3/legacy.bin",
            "-3/666666666666_alt.bin",
            "-4/111111111111_own.bin",
        ]
        .iter()
        .enumerate()
        .map(|(i, path)| row(i + 1, "document", path))
        .collect(),
        false,
        &options(),
        &mut Owned {
            root: &root,
            rows: &rows,
        },
    );
    let summary = result.unwrap();
    assert_eq!((summary.files, summary.skipped[&Skip::Missing]), (2, 6));
    let archive = Archive::open(sink);
    assert_eq!(archive.read("files/1_1.bin"), b"own");
    assert_eq!(archive.read("files/4_1.bin"), b"shared");
}

fn row(id: usize, ty: &str, name: &str) -> Value {
    json!({"id":id,"media":[{"media_id":id,"file_name":name,"file_path":name,"type":ty,"downloaded":true,"duration":75}]})
}
struct Posters<'a> {
    root: &'a Path,
    calls: usize,
}
impl MediaSource for Posters<'_> {
    fn resolve(&self, path: &str, _: i64, chat_id: i64) -> Option<PathBuf> {
        media_source(path, self.root, chat_id, |_, _, _| false)
    }
    fn poster(&mut self, _: &Value, _: &Path, may_generate: bool) -> io::Result<Option<Vec<u8>>> {
        assert!(may_generate);
        self.calls += 1;
        Ok(Some(b"still".to_vec()))
    }
}

#[test]
fn every_kind_posters_shared_files_and_players() {
    let dir = tempfile::tempdir().unwrap();
    let mut media = Posters {
        root: dir.path(),
        calls: 0,
    };
    let mut rows = vec![];
    let files = [
        ("photo", "p.jpg", "photos/1_1.jpg"),
        ("video", "v.mp4", "video_files/2_1.mp4"),
        ("voice", "v.ogg", "voice_messages/3_1.ogg"),
        ("video_note", "r.mp4", "round_video_messages/4_1.mp4"),
        ("animation", "a.mp4", "animations/5_1.mp4"),
        ("sticker", "s.webp", "stickers/6_1.webp"),
        ("document", "report.PDF", "files/7_1.PDF"),
        ("audio", "music.mp3", "files/8_1.mp3"),
        ("sticker", "s.tgs", "stickers/9_1.tgs"),
        ("photo", "p.svg", "photos/10_1"),
    ];
    for (i, (ty, name, _)) in files.iter().enumerate() {
        fs::write(dir.path().join(name), name).unwrap();
        rows.push(row(i + 1, ty, name));
    }
    rows.push(row(11, "video", "v.mp4"));
    let (stats, sink) = write(rows.clone(), false, &options(), &mut media);
    assert_eq!(stats.unwrap().files, 10);
    assert_eq!(media.calls, 2);
    let arc = Archive::open(sink);
    let html = arc.text("messages.html");
    for (_, name, entry) in files {
        assert_eq!(arc.read(entry), name.as_bytes());
        assert!(html.contains(&format!(r#"href="{entry}""#)));
    }
    assert_eq!(arc.text("video_files/2_1_thumb.webp"), "still");
    assert_eq!(
        html.matches(r#"poster="video_files/2_1_thumb.webp""#)
            .count(),
        2
    );
    assert_eq!(html.matches("<video").count(), 4);
    assert_eq!(html.matches("<audio").count(), 2);
    assert_eq!(html.matches("<img").count(), 2);
    for fragment in [
        "Animated sticker",
        "1:15",
        "loop muted playsinline controls",
        "class=\"round\"",
        "photo_wrap",
    ] {
        assert!(html.contains(fragment));
    }
    assert!(!html.contains("autoplay"));
    let mut opts = options();
    opts.players = false;
    let (result, sink) = write(rows, false, &opts, &mut media);
    result.unwrap();
    let off = Archive::open(sink).text("messages.html");
    assert!(!off.contains("<video") && !off.contains("<audio") && off.contains("photo_wrap"));
    assert_eq!(media.calls, 2);
}

/// 9.x draws a player for each of them, whatever the archive stores as type.
#[test]
fn phone_recordings_sent_as_files_get_an_audio_player() {
    let dir = tempfile::tempdir().unwrap();
    let mut media = Posters {
        root: dir.path(),
        calls: 0,
    };
    let names = [
        ("document", "a.3gp"),
        ("document", "b.3GPP"),
        ("document", "c.3g2"),
        ("document", "d.amr"),
        ("audio", "e.amr"),
        ("voice", "f.3gp"),
        // A video keeps its own player, and other files have none.
        ("video", "g.3gp"),
        ("document", "h.pdf"),
    ];
    let mut rows = vec![];
    for (i, (ty, name)) in names.iter().enumerate() {
        fs::write(dir.path().join(name), name).unwrap();
        rows.push(row(i + 1, ty, name));
    }
    let (result, sink) = write(rows, false, &options(), &mut media);
    result.unwrap();
    let html = Archive::open(sink).text("messages.html");
    assert_eq!(html.matches("<audio").count(), 6);
    assert_eq!(html.matches("<video").count(), 1);
}

#[test]
fn skips_and_escaping() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("big.mp4"), "large").unwrap();
    let mut pending = row(2, "video", "pending.mp4");
    pending["media"][0]["downloaded"] = json!(false);
    let rows = vec![
        row(1, "photo", "<script>.jpg"),
        pending,
        row(3, "video", "gone.mp4"),
        row(4, "video", "big.mp4"),
    ];
    let mut opts = options();
    opts.media = parse_media_kinds(Some("video")).unwrap();
    opts.max_file_bytes = 2;
    let (stats, sink) = write(rows, false, &opts, &mut LocalMedia(Some(dir.path())));
    let skipped = stats.unwrap().skipped;
    assert_eq!(skipped.len(), 4);
    assert!(skipped.values().all(|&n| n == 1));
    let arc = Archive::open(sink);
    let html = arc.text("messages.html");
    assert!(!html.contains("<script") && !html.contains("media_link"));
    assert!(html.contains("&lt;script&gt;.jpg"));
    let index = arc.text("index.html");
    for text in [
        "Not included in this export: 1",
        "Not downloaded to the archive: 1",
        "storage: 1",
        "Larger than the 0 MB limit",
    ] {
        assert!(index.contains(text));
    }
}
#[test]
fn page_boundaries_and_replies() {
    let mut rows: Vec<_> = (1..=MAX_MESSAGES_PER_PAGE)
        .map(|id| json!({"id":id}))
        .collect();
    rows.push(json!({"id":1002,"reply_to":1}));
    rows.push(json!({"id":1003,"reply_to":1001}));
    let (result, sink) = write(rows, false, &options(), &mut LocalMedia(None));
    assert_eq!(result.unwrap().pages.len(), 2);
    let arc = Archive::open(sink);
    assert!(arc.text("messages.html").contains("Next page"));
    let next = arc.text("messages2.html");
    assert!(
        next.contains("Previous page")
            && next.contains("messages.html#go_to_message1")
            && next.contains("a message outside this export")
    );
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("video.mp4"), "bytes").unwrap();
    let (result, _) = write(
        (1..=41).map(|i| row(i, "video", "video.mp4")).collect(),
        false,
        &options(),
        &mut LocalMedia(Some(dir.path())),
    );
    let summary = result.unwrap();
    assert_eq!(
        (
            summary.pages[0].count,
            summary.pages[1].count,
            summary.files
        ),
        (40, 1, 1)
    );
}

#[test]
fn bounded_media_writes() {
    let dir = tempfile::tempdir().unwrap();
    let data = vec![42; CHUNK * 3 + 7];
    fs::write(dir.path().join("big.bin"), &data).unwrap();
    let (result, sink) = write(
        vec![row(1, "document", "big.bin")],
        false,
        &options(),
        &mut LocalMedia(Some(dir.path())),
    );
    assert_eq!(result.unwrap().files, 1);
    assert_eq!(sink.largest, CHUNK);
    assert_eq!(Archive::open(sink).read("files/1_1.bin"), data);
}

#[test]
fn current_and_unambiguous_legacy_poster_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cache = root.join(".thumbs");
    fs::create_dir_all(root.join("chat")).unwrap();
    fs::create_dir_all(cache.join("400/chat")).unwrap();
    fs::write(root.join("chat/v.mp4"), "video").unwrap();
    fs::write(cache.join("400/chat/v.webp"), "legacy").unwrap();
    let export = || {
        let (result, sink) = write(
            vec![row(1, "video", "chat/v.mp4")],
            false,
            &options(),
            &mut LocalMedia(Some(root)),
        );
        result.unwrap();
        Archive::open(sink)
    };
    let name = "video_files/1_1_thumb.webp";
    assert_eq!(export().text(name), "legacy");
    fs::write(root.join("chat/v.jpg"), "other").unwrap();
    assert!(!export().text("messages.html").contains("poster="));
    fs::create_dir_all(cache.join("320/chat")).unwrap();
    fs::write(cache.join("320/chat/v.mp4.webp"), "current").unwrap();
    assert_eq!(export().text(name), "current");
}
