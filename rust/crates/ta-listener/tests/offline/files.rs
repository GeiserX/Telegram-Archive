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
