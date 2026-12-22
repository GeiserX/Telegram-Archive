// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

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

fn preview(id: i32, photo: Option<e::Photo>, document: Option<i64>, url: &str) -> t::Message {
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
struct Open {
    queue: VecDeque<UpdateAndPeers>,
    held: Option<u64>,
}
impl Open {
    fn new(queue: impl IntoIterator<Item = Vec<e::Update>>) -> Self {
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

/// Waits until the query gives this number, at most 5 seconds.
async fn reaches(pool: &SqlitePool, query: &'static str, wanted: i64) -> bool {
    for _ in 0..250 {
        if scalar(pool, query).await == wanted {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test]
async fn a_file_that_never_ends_holds_back_no_other_update() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", temp.path().to_str().unwrap()),
        ("LISTEN_DELETIONS", "true"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let mut feed = Open::new([
        vec![new(plain(3, "old")), new(plain(4, "gone"))],
        vec![new(doc(12345))],
        vec![new(plain(5, "later"))],
        vec![edit(plain(3, "changed"), 60)],
        vec![delete(&[4])],
    ]);
    let mut client = Stalled(Default::default());
    let updates = async {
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
    };
    let missing = tokio::select! {
        r = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {r:?}"),
        missing = updates => missing,
    };
    assert_eq!(missing, Vec::<&str>::new());
}

#[tokio::test]
async fn a_stop_does_not_wait_for_a_file() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    let mut feed = Open::new([vec![new(doc(12345))]]);
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut client = Stalled(reached.clone());
    let stop = async {
        while !reached.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let stopped = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        l.drive(&mut feed, &mut client, stop),
    )
    .await;
    assert!(stopped.is_ok(), "the stop waited for the file");
    // The file is pending for the backup's retry pass.
    let row = "SELECT count(*) FROM media WHERE message_id=2 AND downloaded=0 AND telegram_file_id='12345'";
    assert_eq!(scalar(&p, row).await, 1);
}
