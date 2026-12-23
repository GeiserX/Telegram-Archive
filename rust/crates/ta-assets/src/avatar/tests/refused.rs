// SPDX-License-Identifier: GPL-3.0-or-later
//! A chat name with values that PostgreSQL refuses.
use super::*;
use crate::cluster::{Cluster, list, run, sqlite};

async fn each_value(db: Database) {
    let pg = db.is_postgres();
    run(
        &db,
        "UPDATE accounts SET telegram_user_id=101 WHERE id=1;
         INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES(-1000000000007,'r','group',1)",
    )
    .await;
    let mut channel: Vec<u8> = [1 << 6, 0]
        .iter()
        .flat_map(|v: &i32| v.to_bytes())
        .collect();
    channel.extend(7_i64.to_bytes());
    channel.extend(format!("t\0{}", "ñ".repeat(300)).to_bytes());
    channel.extend("name\0".to_owned().to_bytes());
    channel.extend(e::ChatPhoto::Empty.to_bytes());
    channel.extend(1_i32.to_bytes());
    let channel = t::Channel::from_bytes(&channel).unwrap();
    let mut service = vec![0; 4];
    service.extend(22_i32.to_bytes());
    service.extend(e::Peer::from(PeerId::channel(7).unwrap()).to_bytes());
    service.extend(1_i32.to_bytes());
    service.extend(e::MessageAction::ChatDeletePhoto.to_bytes());
    let service = t::MessageService::from_bytes(&service).unwrap();
    let cfg = Config::from_map([("DOWNLOAD_MEDIA", "false")]).unwrap();
    let scope = cfg.for_account(1).unwrap();
    let capture = Capture {
        db: &db,
        account: 1,
        owner: 101,
        scope: &scope,
    };
    let chats = async |_| Ok(vec![channel.clone().into()]);
    capture.refresh(&service, chats, unexpected).await.unwrap();
    let (mark, n) = if pg { ('\u{fffd}', 253) } else { ('\0', 300) };
    assert_eq!(
        list(&db, "SELECT title FROM chats").await,
        format!("t{mark}{}", "ñ".repeat(n))
    );
    assert_eq!(
        list(&db, "SELECT username FROM chats").await,
        format!("name{mark}")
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
    each_value(cluster.database("avatar").await).await;
}
