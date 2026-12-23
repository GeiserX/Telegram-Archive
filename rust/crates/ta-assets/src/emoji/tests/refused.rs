// SPDX-License-Identifier: GPL-3.0-or-later
//! An emoji file with values that PostgreSQL refuses.
use super::*;
use crate::cluster::{Cluster, list, run, sqlite};

fn emoji_file(alt: &str, mime: String) -> e::Document {
    let alt = t::DocumentAttributeCustomEmoji {
        free: true,
        text_color: false,
        alt: alt.into(),
        stickerset: e::InputStickerSet::Empty,
    };
    t::Document {
        id: 5,
        access_hash: 0,
        file_reference: vec![],
        date: 0,
        mime_type: mime,
        size: 3,
        thumbs: None,
        video_thumbs: None,
        dc_id: 2,
        attributes: vec![alt.into()],
    }
    .into()
}

async fn each_value(db: Database) {
    let pg = db.is_postgres();
    run(&db, "INSERT INTO custom_emoji(document_id) VALUES(5)").await;
    let root = tempfile::tempdir().unwrap();
    // An empty media folder counts as one that is not mounted.
    fs::create_dir(root.path().join("_emoji")).unwrap();
    let mime = format!("m\0{}", "x".repeat(200));
    let files = async |_| Ok(vec![emoji_file("a\0b", mime.clone())]);
    fetch(&db, root.path(), Pass::Backup, files, unexpected)
        .await
        .unwrap();
    let (mark, n) = if pg { ('\u{fffd}', 98) } else { ('\0', 200) };
    assert_eq!(
        list(&db, "SELECT alt FROM custom_emoji").await,
        format!("a{mark}b")
    );
    assert_eq!(
        list(&db, "SELECT mime_type FROM custom_emoji").await,
        format!("m{mark}{}", "x".repeat(n))
    );
}

#[tokio::test]
async fn sqlite_takes_each_value_as_it_is() {
    each_value(sqlite().await).await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn postgres_takes_each_value_as_9x_does() {
    let cluster = Cluster::new();
    each_value(cluster.database("emoji").await).await;
}
