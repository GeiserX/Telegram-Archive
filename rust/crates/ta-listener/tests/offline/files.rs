// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use ta_listener::Files;
use ta_telegram::Download;

fn photo(id: i64, size: i32) -> e::Photo {
    t::Photo {
        id,
        has_stickers: false,
        access_hash: 0,
        file_reference: vec![],
        date: 0,
        dc_id: 1,
        video_sizes: None,
        sizes: vec![
            t::PhotoSize {
                r#type: "x".into(),
                w: 4,
                h: 2,
                size,
            }
            .into(),
        ],
    }
    .into()
}

pub(super) fn preview(
    id: i32,
    photo: Option<e::Photo>,
    document: Option<i64>,
    url: &str,
) -> t::Message {
    use ta_telegram::tl::{Deserializable, Serializable};
    let mut bytes = vec![0; 12];
    bytes.extend(url.to_string().to_bytes());
    bytes.extend(url.to_string().to_bytes());
    bytes.extend(0_i32.to_bytes());
    let mut page = t::WebPage::from_bytes(&bytes).unwrap();
    page.photo = photo;
    page.document = document.map(|id| {
        let Some(e::MessageMedia::Document(d)) = doc(id).media else {
            unreachable!()
        };
        let Some(e::Document::Document(mut d)) = d.document else {
            unreachable!()
        };
        d.mime_type = "video/mp4".into();
        let mut video = t::DocumentAttributeVideo::from_bytes(&[0; 20]).unwrap();
        (video.w, video.h, video.duration) = (640, 360, 9.0);
        d.attributes = vec![video.into()];
        d.into()
    });
    let mut m = msg(7, id, "link");
    m.media = Some(
        t::MessageMediaWebPage {
            force_large_media: false,
            force_small_media: false,
            manual: false,
            safe: false,
            webpage: page.into(),
        }
        .into(),
    );
    m
}

// The same choice as the backup: the video of a preview that also has a
// cover photo, under the photo's id. The offline client serves documents only.
#[tokio::test]
async fn a_live_preview_with_a_cover_photo_and_a_video_stores_the_video() {
    let temp = tempfile::tempdir().unwrap();
    for (url, youtube, stored) in [
        ("https://example.invalid/clip", "false", 1),
        ("https://youtu.be/sample", "true", 1),
        ("https://youtu.be/sample", "false", 0),
    ] {
        let cfg = config(&[
            ("BACKUP_PATH", temp.path().to_str().unwrap()),
            ("DOWNLOAD_YOUTUBE_VIDEOS", youtube),
        ]);
        let (mut l, p) = setup(&cfg).await;
        let m = preview(2, Some(photo(12345, 2)), Some(40), url);
        l.apply(&mut Offline, &batch(vec![new(m)])).await.unwrap();
        let rows: Vec<(String, Option<String>, i64, i32, i32, String)> = sqlx::query_as(
            "SELECT telegram_file_id,mime_type,file_size,width,duration,file_name
             FROM media WHERE type='webpage' AND downloaded=1",
        )
        .fetch_all(&p)
        .await
        .unwrap();
        let video = Some("video/mp4".to_owned());
        let expected = ("12345".to_owned(), video, 3, 640, 9, "12345.mp4".to_owned());
        assert_eq!(rows, vec![expected; stored], "{url} {youtube}");
    }
}

/// Keeps every envelope until its ack. When none is left it waits, as an open
/// connection does.
pub(super) struct Open {
    queue: VecDeque<UpdateAndPeers>,
    held: Option<u64>,
}
impl Open {
    pub(super) fn new(queue: impl IntoIterator<Item = Vec<e::Update>>) -> Self {
        Self {
            queue: queue.into_iter().map(batch).collect(),
            held: None,
        }
    }
}
impl Source for Open {
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        match self.queue.front() {
            Some(envelope) => {
                self.held.get_or_insert_with(ta_telegram::envelope_id);
                Ok(envelope)
            }
            None => pending().await,
        }
    }
    fn pending_id(&self) -> u64 {
        self.held.unwrap_or(0)
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.queue.pop_front();
        self.held = None;
        Ok(())
    }
}

fn plain(id: i32, text: &str) -> t::Message {
    msg(7, id, text)
}

/// Waits until the query gives this number, at most a minute: a busy CI box is slow.
async fn reaches(pool: &SqlitePool, query: &'static str, wanted: i64) -> bool {
    for _ in 0..3000 {
        if scalar(pool, query).await == wanted {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// Telegram's side of the queue. A download ends only with a permit.
pub(super) struct Slow {
    pub(super) started: std::sync::Mutex<Vec<i64>>,
    pub(super) permits: tokio::sync::Semaphore,
    pub(super) texts: Vec<t::Message>,
    pub(super) fails: Option<fn() -> ta_telegram::Error>,
}
impl Slow {
    pub(super) fn new(permits: usize) -> Self {
        Self {
            started: Default::default(),
            permits: tokio::sync::Semaphore::new(permits),
            texts: vec![],
            fails: None,
        }
    }
    fn started(&self) -> usize {
        self.started.lock().unwrap().len()
    }
    pub(super) async fn starts(&self, files: usize) {
        while self.started() < files {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
}
impl Files for Slow {
    async fn file(
        &self,
        (_, message): (i64, i64),
        file: &Download,
        _: Option<&Document>,
        to: &std::path::Path,
    ) -> std::result::Result<(), ta_listener::DownloadFailure> {
        self.started.lock().unwrap().push(message);
        self.permits.acquire().await.unwrap().forget();
        if let Some(error) = self.fails {
            return Err(error().into());
        }
        std::fs::write(to, vec![1; file.expected_bytes.unwrap() as usize]).unwrap();
        Ok(())
    }
    async fn still(&self, _: (i64, i64), _: &Download, _: Option<&Document>) -> Option<Vec<u8>> {
        None
    }
    async fn whole(&self, (_, id): (i64, i64)) -> ta_telegram::Result<Option<t::Message>> {
        self.started.lock().unwrap().push(id);
        self.permits.acquire().await.unwrap().forget();
        if let Some(error) = self.fails {
            return Err(error());
        }
        Ok(self.texts.iter().find(|m| i64::from(m.id) == id).cloned())
    }
    fn maps(&self) -> Option<&impl ta_assets::map::Source> {
        Some(self)
    }
    async fn chat(&self, _: &ta_assets::avatar::Capture<'_>, event: &t::MessageService) {
        self.started.lock().unwrap().push(event.id.into());
        self.permits.acquire().await.unwrap().forget();
    }
}
impl ta_assets::map::Source for Slow {
    async fn dc(&self) -> ta_telegram::Result<i32> {
        Ok(4)
    }
    async fn chunk(
        &self,
        _: i32,
        _: &t::InputWebFileGeoPointLocation,
        _: i32,
    ) -> ta_telegram::Result<(i32, Vec<u8>)> {
        self.started.lock().unwrap().push(0);
        self.permits.acquire().await.unwrap().forget();
        Ok((4, b"\xff\xd8\xff\0".to_vec()))
    }
}

fn file(message: i32, id: i64) -> t::Message {
    let mut m = doc(id);
    m.id = message;
    m
}

/// The files of the chat, without links and unfinished downloads.
fn stored(root: &std::path::Path) -> usize {
    std::fs::read_dir(root.join("7")).map_or(0, Iterator::count)
}

/// Runs the listener and its downloads beside `checks`.
pub(super) async fn beside<T>(
    l: &mut Listener<'_>,
    files: &Slow,
    feed: impl IntoIterator<Item = Vec<e::Update>>,
    checks: impl Future<Output = T>,
) -> T {
    let downloads = l.file_downloads().unwrap();
    let (mut feed, mut client) = (Open::new(feed), Offline);
    let checks = tokio::time::timeout(std::time::Duration::from_secs(120), checks);
    tokio::select! {
        r = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {r:?}"),
        () = downloads.run(files) => unreachable!(),
        done = checks => done.expect("the checks end in time"),
    }
}

#[tokio::test]
async fn a_file_that_never_ends_holds_back_no_other_update() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", temp.path().to_str().unwrap()),
        ("LISTEN_DELETIONS", "true"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let feed = [
        vec![new(plain(3, "old")), new(plain(4, "gone"))],
        vec![new(doc(12345))],
        vec![new(plain(5, "later"))],
        vec![edit(plain(3, "changed"), 60)],
        vec![delete(&[4])],
    ];
    let missing = beside(&mut l, &Slow::new(0), feed, async {
        let checks = [
            (
                "the message with the file",
                "SELECT count(*) FROM messages WHERE id=2",
            ),
            ("a new message", "SELECT count(*) FROM messages WHERE id=5"),
            (
                "an edit",
                "SELECT count(*) FROM messages WHERE id=3 AND text='changed'",
            ),
            (
                "a deletion",
                "SELECT count(*) FROM messages WHERE id=4 AND is_deleted=1",
            ),
        ];
        let mut missing = vec![];
        for (what, query) in checks {
            if !reaches(&p, query, 1).await {
                missing.push(what);
            }
        }
        missing
    })
    .await;
    assert_eq!(missing, Vec::<&str>::new());
}

#[tokio::test]
async fn a_stop_does_not_wait_for_a_file() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    let mut feed = Open::new([vec![new(doc(12345))]]);
    let (files, mut client) = (Slow::new(0), Offline);
    let downloads = l.file_downloads().unwrap();
    let limit = std::time::Duration::from_secs(5);
    tokio::select! {
        r = tokio::time::timeout(limit, l.drive(&mut feed, &mut client, files.starts(1))) => {
            r.expect("the stop waited for the file").unwrap();
        }
        () = downloads.run(&files) => unreachable!(),
    }
    // The file is pending for the backup's retry pass, with all it needs.
    let row = "SELECT count(*) FROM media WHERE message_id=2 AND downloaded=0 AND telegram_file_id='12345'
               AND file_size=3 AND mime_type='application/octet-stream' AND file_path IS NULL";
    assert_eq!(scalar(&p, row).await, 1);
    assert_eq!(stored(&cfg.media_path), 0);
}

/// The row stays pending for the backup, and the log says why, once.
#[tokio::test]
async fn a_file_that_the_queue_cannot_save_is_one_line_with_its_cause() {
    let refused = "ERROR - telegram_archive.listener - Error downloading media: ";
    let unstored = "WARNING - telegram_archive.listener - Could not confirm recording the downloaded file for message 2, DatabaseError";
    type Fails = Option<fn() -> ta_telegram::Error>;
    let cases: [(Fails, Option<&str>); 6] = [
        (Some(|| rpc(400, "FILE_REFERENCE_EXPIRED")), Some(refused)),
        // Another data center can refuse one file while the updates go on, so
        // nothing else reports these two.
        (Some(|| ta_telegram::Error::Unauthorized), Some(refused)),
        (Some(|| ta_telegram::Error::Store), Some(refused)),
        (None, Some(unstored)),
        // The request itself has the line of a FloodWait.
        (Some(flood), None),
        (Some(|| ta_telegram::Error::Stopped), None),
    ];
    for (fails, start) in cases {
        let temp = tempfile::tempdir().unwrap();
        let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
        let (mut l, p) = setup(&cfg).await;
        sqlx::query(
            "CREATE TRIGGER refuse BEFORE UPDATE ON media BEGIN SELECT RAISE(ABORT,'secret'); END",
        )
        .execute(&p)
        .await
        .unwrap();
        let mut files = Slow::new(1);
        files.fails = fails;
        let log = ta_say::capture();
        let feed = [vec![new(doc(12345))]];
        let said = beside(&mut l, &files, feed, async {
            files.starts(1).await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            log::problems(&log)
        })
        .await;
        assert_eq!(said.len(), usize::from(start.is_some()), "{said:?}");
        for (line, start) in said.iter().zip(start) {
            assert!(line.starts_with(start), "{line}");
            assert!(!line.contains("secret"), "{line}");
        }
        assert_eq!(scalar(&p, DONE).await, 0);
    }
}

#[tokio::test]
async fn a_map_picture_that_the_archive_refuses_is_one_line() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    sqlx::query(
        "CREATE TRIGGER refuse BEFORE INSERT ON media BEGIN SELECT RAISE(ABORT,'secret'); END",
    )
    .execute(&p)
    .await
    .unwrap();
    let files = Slow::new(1);
    let log = ta_say::capture();
    let said = beside(&mut l, &files, [vec![place(2, 1.0)]], async {
        files.starts(1).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        log::problems(&log)
    })
    .await;
    assert_eq!(said.len(), 1, "{said:?}");
    let start = "WARNING - telegram_archive.listener - Could not store a map picture (";
    assert!(said[0].starts_with(start), "{said:?}");
    assert!(!said[0].contains("secret"), "{said:?}");
}

const DONE: &str = "SELECT count(*) FROM media WHERE downloaded=1";

#[tokio::test]
async fn a_fourth_file_waits_for_a_place() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    let files = Slow::new(0);
    let feed = (1..=4).map(|n| vec![new(file(n, 100 + i64::from(n)))]);
    beside(&mut l, &files, feed, async {
        assert!(reaches(&p, "SELECT count(*) FROM media WHERE downloaded=0", 4).await);
        files.starts(3).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(files.started(), 3);
        files.permits.add_permits(1);
        files.starts(4).await;
        assert!(reaches(&p, DONE, 1).await);
        files.permits.add_permits(3);
        assert!(reaches(&p, DONE, 4).await);
    })
    .await;
    assert_eq!(stored(&cfg.media_path), 4);
}

// More files than the queue holds: the rest are pending rows only, and the
// updates go on.
#[tokio::test]
async fn a_full_queue_holds_back_no_update() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    let files = Slow::new(0);
    let feed = [
        (1..=600)
            .map(|n| new(file(n, 1000 + i64::from(n))))
            .collect(),
        vec![new(plain(601, "later"))],
    ];
    beside(&mut l, &files, feed, async {
        assert!(reaches(&p, "SELECT count(*) FROM messages WHERE id=601", 1).await);
        files.permits.add_permits(1000);
        assert!(reaches(&p, DONE, 512).await);
    })
    .await;
    let left = "SELECT count(*) FROM media WHERE downloaded=0";
    assert_eq!((files.started(), scalar(&p, left).await), (512, 88));
}

// An edit that replaces the file is stored at once, whether the old file
// downloads or still waits for a place. Both files are kept, as in 9.x: the
// old one with the version before the edit.
#[tokio::test]
async fn an_edit_that_replaces_a_queued_file_keeps_both_files() {
    for waiting in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
        let (mut l, p) = setup(&cfg).await;
        let files = Slow::new(0);
        let others = if waiting { 3 } else { 0 };
        let mut feed: Vec<_> = (0..others)
            .map(|n| vec![new(file(10 + n, 500 + i64::from(n)))])
            .collect();
        feed.push(vec![new(file(2, 100))]);
        feed.push(vec![edit(file(2, 200), 60)]);
        beside(&mut l, &files, feed, async {
            let version =
                "SELECT count(*) FROM media_versions WHERE telegram_file_id='100' AND downloaded=0";
            assert!(reaches(&p, version, 1).await, "{waiting}");
            files.starts(others as usize + usize::from(!waiting)).await;
            assert_eq!(files.started.lock().unwrap().contains(&2), !waiting);
            files.permits.add_permits(9);
            let kept =
                "SELECT count(*) FROM media_versions WHERE telegram_file_id='100' AND downloaded=1
                        AND file_path LIKE '%_7_100_%' AND content_hash IS NOT NULL";
            assert!(reaches(&p, kept, 1).await, "{waiting}");
            let new = "SELECT count(*) FROM media WHERE telegram_file_id='200' AND downloaded=1";
            assert!(reaches(&p, new, 1).await, "{waiting}");
        })
        .await;
        assert_eq!(stored(&cfg.media_path), 2 + others as usize);
        assert_eq!(
            scalar(&p, "SELECT count(*) FROM media WHERE message_id=2").await,
            1
        );
    }
}

// An edit of the text alone neither stops the file nor starts it again.
#[tokio::test]
async fn an_edit_that_keeps_the_file_leaves_its_download_alone() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    let files = Slow::new(0);
    let mut changed = file(2, 100);
    changed.message = "changed".into();
    let feed = [vec![new(file(2, 100))], vec![edit(changed, 60)]];
    beside(&mut l, &files, feed, async {
        let text = "SELECT count(*) FROM messages WHERE id=2 AND text='changed'";
        assert!(reaches(&p, text, 1).await);
        files.permits.add_permits(9);
        assert!(reaches(&p, DONE, 1).await);
    })
    .await;
    assert_eq!((files.started(), stored(&cfg.media_path)), (1, 1));
}

#[tokio::test]
async fn a_file_of_a_deleted_message_leaves_no_file_and_no_row() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", temp.path().to_str().unwrap()),
        ("LISTEN_DELETIONS", "true"),
        ("DELETION_MODE", "hard"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let files = Slow::new(0);
    let feed = [
        vec![new(file(2, 100))],
        vec![delete(&[2])],
        vec![new(file(3, 300))],
    ];
    beside(&mut l, &files, feed, async {
        assert!(reaches(&p, "SELECT count(*) FROM messages WHERE id=3", 1).await);
        assert_eq!(
            scalar(&p, "SELECT count(*) FROM messages WHERE id=2").await,
            0
        );
        files.permits.add_permits(9);
        assert!(reaches(&p, DONE, 1).await);
    })
    .await;
    assert_eq!(scalar(&p, "SELECT count(*) FROM media").await, 1);
    assert_eq!(stored(&cfg.media_path), 1);
}

fn place(id: i32, lat: f64) -> e::Update {
    let mut m = plain(id, "");
    let geo = t::GeoPoint {
        long: 2.0,
        lat,
        access_hash: 11,
        accuracy_radius: None,
    };
    m.media = Some(t::MessageMediaGeo { geo: geo.into() }.into());
    new(m)
}

// The picture of a deleted message must not bring its row back.
#[tokio::test]
async fn a_map_picture_holds_back_no_update_and_skips_a_deleted_message() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", temp.path().to_str().unwrap()),
        ("LISTEN_DELETIONS", "true"),
        ("DELETION_MODE", "hard"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let files = Slow::new(0);
    let feed = [
        vec![place(2, 1.0)],
        vec![place(3, 1.5)],
        vec![delete(&[2])],
        vec![new(plain(4, "later"))],
    ];
    beside(&mut l, &files, feed, async {
        assert!(reaches(&p, "SELECT count(*) FROM messages WHERE id=4", 1).await);
        files.permits.add_permits(9);
        assert!(reaches(&p, DONE, 1).await);
    })
    .await;
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT message_id,type FROM media")
        .fetch_all(&p)
        .await
        .unwrap();
    assert_eq!(rows, [(3, "geo".to_owned())]);
}

// One refresh at a time, in the order of the events.
#[tokio::test]
async fn a_chat_refresh_holds_back_no_update_and_keeps_its_turn() {
    let cfg = config(&[("INCLUDE_CHAT_IDS", "-11,7")]);
    let (mut l, p) = setup(&cfg).await;
    let files = Slow::new(0);
    let mut again = rename_and_pin();
    let mut first = again.0[0].0.clone();
    if let e::Update::NewMessage(u) = &mut first
        && let e::Message::Service(m) = &mut u.message
    {
        m.id = 87;
    }
    again.0.truncate(1);
    let feed = [
        vec![first],
        again.0.into_iter().map(|(update, _)| update).collect(),
        vec![new(plain(4, "later"))],
    ];
    beside(&mut l, &files, feed, async {
        assert!(reaches(&p, "SELECT count(*) FROM messages WHERE id=4", 1).await);
        files.starts(1).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(*files.started.lock().unwrap(), [87]);
        files.permits.add_permits(2);
        files.starts(2).await;
    })
    .await;
    assert_eq!(*files.started.lock().unwrap(), [87, 88]);
}

pub(super) fn rich(id: i32, text: &str, part: bool, edited: Option<i32>) -> t::Message {
    let mut m = plain(id, "");
    m.edit_date = edited;
    let text = t::TextPlain { text: text.into() }.into();
    m.rich_message = Some(
        t::RichMessage {
            rtl: false,
            part,
            photos: vec![],
            documents: vec![],
            blocks: vec![t::PageBlockParagraph { text }.into()],
        }
        .into(),
    );
    m
}

const CUTS: &str = "SELECT count(*) FROM metadata WHERE key LIKE 'listener_rich:%'";

async fn texts(pool: &SqlitePool) -> Vec<(i64, String, i64)> {
    let query = "SELECT id,text,(SELECT count(*) FROM message_versions v WHERE v.message_id=m.id)
                 FROM messages m ORDER BY id";
    sqlx::query_as(query).fetch_all(pool).await.unwrap()
}

// Every update of the feed is stored before any whole text comes. The late
// texts then change neither a deleted message nor one with a later edit.
#[tokio::test]
async fn the_rest_of_a_long_text_comes_late_and_never_wins_over_newer_updates() {
    let cfg = config(&[("LISTEN_DELETIONS", "true"), ("DELETION_MODE", "hard")]);
    let (mut l, p) = setup(&cfg).await;
    let mut files = Slow::new(0);
    files.texts = vec![
        rich(2, "The north lot", false, None),
        rich(3, "The south lot", false, Some(60)),
        rich(4, "The west lot", false, None),
        rich(5, "Old words and more", false, Some(60)),
        rich(6, "Another text", false, Some(60)),
        rich(7, "The east lot", false, None),
    ];
    let feed = [
        vec![
            new(plain(3, "old")),
            new(plain(5, "Old words")),
            new(plain(6, "old")),
        ],
        vec![new(rich(2, "The north", true, None))],
        vec![edit(rich(3, "The south", true, None), 60)],
        vec![edit(plain(3, "newest"), 70)],
        vec![new(rich(4, "The west", true, None))],
        vec![delete(&[4])],
        vec![edit(rich(5, "Old", true, None), 60)],
        vec![edit(rich(6, "Another", true, None), 60)],
        vec![new(rich(7, "The east", true, None))],
        vec![edit(plain(7, ""), 70)],
        vec![new(plain(9, "later"))],
    ];
    beside(&mut l, &files, feed, async {
        assert!(reaches(&p, "SELECT count(*) FROM messages WHERE id=9", 1).await);
        // The deletion ended the request for its message.
        assert_eq!(scalar(&p, CUTS).await, 5);
        files.permits.add_permits(9);
        assert!(reaches(&p, CUTS, 0).await);
    })
    .await;
    let row = |id, text: &str, versions| (id, text.to_owned(), versions);
    assert_eq!(
        texts(&p).await,
        [
            row(2, "The north lot", 0),
            row(3, "newest", 2),
            row(5, "Old words and more", 1),
            row(6, "Another text", 1),
            // This edit removed the text.
            row(7, "", 1),
            row(9, "later", 0),
        ]
    );
    // The edit at 70 came before the rest of the text from 60, so the version
    // keeps the text that was stored then.
    let kept = "SELECT text FROM message_versions WHERE message_id=3 ORDER BY id";
    let kept: Vec<String> = sqlx::query_scalar(kept).fetch_all(&p).await.unwrap();
    assert_eq!(kept, ["old", "The south"]);
}

// No backup fills in the text of a message that nobody edited.
#[tokio::test]
async fn a_restart_completes_a_text_that_a_stop_left_cut() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut files = Slow::new(0);
    files.texts = vec![rich(2, "The north lot", false, None)];
    let feed = [vec![new(rich(2, "The north", true, None))]];
    beside(&mut l, &files, feed, files.starts(1)).await;
    drop(l);
    assert_eq!(texts(&p).await, [(2, "The north".to_owned(), 0)]);
    assert_eq!(scalar(&p, CUTS).await, 1);
    files.permits.add_permits(1);
    let db = ta_db::Database::Sqlite(p.clone());
    let mut l = Listener::open(db, cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    beside(&mut l, &files, [], async {
        assert!(reaches(&p, CUTS, 0).await);
    })
    .await;
    assert_eq!(texts(&p).await, [(2, "The north lot".to_owned(), 0)]);
}

fn rpc(code: i32, name: &str) -> ta_telegram::Error {
    let (name, value) = (name.into(), None);
    ta_telegram::Error::Rpc { code, name, value }
}

fn flood() -> ta_telegram::Error {
    ta_telegram::Error::Flood {
        seconds: 60,
        premium: false,
    }
}

// Only what a later try can still bring stays for the next start.
#[tokio::test]
async fn a_text_that_telegram_refuses_is_not_asked_for_again() {
    let errors: [(fn() -> ta_telegram::Error, i64); 6] = [
        (|| ta_telegram::Error::Invalid("unresolved chat"), 0),
        (|| rpc(400, "MESSAGE_ID_INVALID"), 0),
        (|| rpc(406, "CHANNEL_PRIVATE"), 0),
        (|| rpc(500, "INTERNAL"), 1),
        (|| ta_telegram::Error::Disconnected, 1),
        (flood, 1),
    ];
    for (error, left) in errors {
        let cfg = config(&[]);
        let (mut l, p) = setup(&cfg).await;
        let mut files = Slow::new(1);
        files.fails = Some(error);
        let feed = [vec![new(rich(2, "The north", true, None))]];
        let log = ta_say::capture();
        beside(&mut l, &files, feed, async {
            files.starts(1).await;
            if left == 0 {
                assert!(reaches(&p, CUTS, 0).await, "{}", error());
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        })
        .await;
        assert_eq!(scalar(&p, CUTS).await, left, "{}", error());
        // The request itself has the line of a FloodWait.
        let said = log::problems(&log);
        let own = usize::from(!matches!(error(), ta_telegram::Error::Flood { .. }));
        assert_eq!(said.len(), own, "{said:?}");
        let start = "WARNING - telegram_archive.telegram_backup - Could not fetch the rest of a partial rich message: ";
        assert!(said.iter().all(|line| line.starts_with(start)), "{said:?}");
        assert_eq!(texts(&p).await, [(2, "The north".to_owned(), 0)]);
    }
}

// Three requests run at once. Their flood wait stops all that would follow.
#[tokio::test]
async fn a_flood_wait_ends_the_requests_for_long_texts() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut files = Slow::new(0);
    files.fails = Some(flood);
    let feed = (1..=8).map(|id| vec![new(rich(id, "The north", true, None))]);
    beside(&mut l, &files, feed, async {
        assert!(reaches(&p, CUTS, 8).await);
        files.starts(3).await;
        files.permits.add_permits(9);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    })
    .await;
    assert_eq!((files.started(), scalar(&p, CUTS).await), (3, 8));
}

/// Gives each envelope after a permit.
struct Paced<'a>(Open, &'a tokio::sync::Semaphore);
impl Source for Paced<'_> {
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        if self.0.held.is_none() {
            self.1.acquire().await.unwrap().forget();
        }
        self.0.batch().await
    }
    fn pending_id(&self) -> u64 {
        self.0.pending_id()
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.0.ack().await
    }
}

#[tokio::test]
async fn long_texts_are_asked_for_again_after_the_flood_wait() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut files = Slow::new(9);
    files.fails = Some(|| ta_telegram::Error::Flood {
        seconds: 3,
        premium: false,
    });
    let feed = (1..=3).map(|id| vec![new(rich(id, "The north", true, None))]);
    let permits = tokio::sync::Semaphore::new(1);
    let mut feed = Paced(Open::new(feed), &permits);
    let (downloads, mut client) = (l.file_downloads().unwrap(), Offline);
    let wait = |ms| tokio::time::sleep(std::time::Duration::from_millis(ms));
    let checks = async {
        files.starts(1).await;
        wait(100).await;
        permits.add_permits(1);
        assert!(reaches(&p, CUTS, 2).await);
        wait(100).await;
        assert_eq!(*files.started.lock().unwrap(), [1]);
        wait(3000).await;
        permits.add_permits(1);
        files.starts(2).await;
    };
    let limit = std::time::Duration::from_secs(60);
    tokio::select! {
        r = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {r:?}"),
        () = downloads.run(&files) => unreachable!(),
        done = tokio::time::timeout(limit, checks) => done.expect("a later text is asked for"),
    }
    assert_eq!(*files.started.lock().unwrap(), [1, 3]);
}

#[tokio::test]
async fn a_cut_text_of_a_chat_excluded_since_is_forgotten_without_a_request() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let files = Slow::new(0);
    let feed = [vec![new(rich(2, "The north", true, None))]];
    beside(&mut l, &files, feed, files.starts(1)).await;
    drop(l);
    assert_eq!(scalar(&p, CUTS).await, 1);
    let cfg = config(&[("GLOBAL_EXCLUDE_CHAT_IDS", "7")]);
    let db = ta_db::Database::Sqlite(p.clone());
    let mut l = Listener::open(db, cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    beside(&mut l, &files, [], async {
        assert!(reaches(&p, CUTS, 0).await);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    })
    .await;
    assert_eq!(files.started(), 1);
}
