// SPDX-License-Identifier: GPL-3.0-or-later
//! The name of a forward's origin comes only from what this account knows.
use super::*;

fn forward(id: i32, from: Option<PeerId>, name: Option<&str>) -> e::Message {
    let mut header = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
    header.from_id = from.map(e::Peer::from);
    header.from_name = name.map(str::to_owned);
    let mut m = raw(id);
    m.fwd_from = Some(header.into());
    m.into()
}

pub(super) async fn scenario(db: &Database, root: &Path) {
    let open = async |owner: i64, index| {
        Archive::open(db.clone(), root.join("forwards"), owner, index, "Synthetic")
            .await
            .unwrap()
    };
    let own = open(OWNER + 10, 11).await;
    let other = open(OWNER + 11, 12).await;
    let (account, foreign) = (own.account_id(), other.account_id());
    let seed = format!(
        "INSERT INTO chats(account_id,id,ref,type,title,first_name,last_name,username,last_synced_message_id) VALUES
         ({account},21,'fwd-a','private',NULL,'Own','Contact','own_contact',0),
         ({account},24,'fwd-b','private',NULL,NULL,NULL,'only_username',0),
         ({account},-1000000000025,'fwd-c','channel','Own Channel',NULL,NULL,NULL,0),
         ({foreign},22,'fwd-d','private',NULL,'Foreign','Two',NULL,0),
         ({foreign},23,'fwd-e','private',NULL,'Foreign','Three',NULL,0),
         ({foreign},-1000000000026,'fwd-f','channel','Foreign Channel',NULL,NULL,NULL,0);
         INSERT INTO users(id,first_name,is_bot) VALUES (21,'Shared One',0),(22,'Shared Two',0),(23,'Shared Three',0);"
    );
    with_pool!(db, p, {
        sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
            .execute(p)
            .await
            .unwrap();
    });
    let user = PeerId::user;
    let channel = PeerId::channel;
    let source = Fake {
        session: [
            (21, "Session One".into()),
            (22, "Session Two".into()),
            (31, "Hidden In Session".into()),
        ]
        .into(),
        ..scripted(vec![
            // Named by the page, by the own private chat before the session,
            // and by the own session alone.
            forward(1, user(8), None),
            forward(2, user(21), None),
            forward(3, user(22), None),
            // Only the shared list and another account know this person.
            forward(4, user(23), None),
            // Hidden names: Telegram sends the text and no id.
            forward(5, None, Some("Hidden Person")),
            forward(6, user(21), Some("Name In Message")),
            forward(7, user(24), None),
            forward(8, channel(25), None),
            forward(9, channel(26), None),
        ])
    };
    let config = Config::from_map([("TELEGRAM_API_ID", "42")]).unwrap();
    let mut client = client(source, db, account, &config);
    assert_eq!(client.run(&own).await.unwrap().messages, 9);
    let rows: Vec<(i64, Option<i64>, String)> = with_pool!(
        db,
        p,
        sqlx::query_as(
            "SELECT id,forward_from_id,raw_data FROM messages WHERE account_id=$1 ORDER BY id"
        )
        .bind(account)
        .fetch_all(p)
        .await
        .unwrap()
    );
    let stored: Vec<_> = rows
        .iter()
        .map(|(id, from, raw)| {
            let raw: serde_json::Value = serde_json::from_str(raw).unwrap();
            let name = raw["forward_from_name"].as_str().map(str::to_owned);
            (*id, *from, name)
        })
        .collect();
    let expected = [
        (1, Some(8), Some("Test Author")),
        (2, Some(21), Some("Own Contact")),
        (3, Some(22), Some("Session Two")),
        (4, Some(23), None),
        (5, None, Some("Hidden Person")),
        (6, Some(21), Some("Name In Message")),
        (7, Some(24), Some("only_username")),
        (8, Some(-1_000_000_000_025), Some("Own Channel")),
        (9, Some(-1_000_000_000_026), None),
    ];
    assert_eq!(
        stored,
        expected.map(|(id, from, name)| (id, from, name.map(str::to_owned)))
    );
}

#[tokio::test]
async fn a_forward_takes_only_a_name_that_its_account_knows() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    scenario(&db, root.path()).await;
}

/// A closed chat still sends its title with the message.
#[test]
fn a_page_names_a_forbidden_chat() {
    let group = t::ChatForbidden {
        id: 9,
        title: "Closed Group".into(),
    };
    let channel = t::ChannelForbidden {
        broadcast: true,
        megagroup: false,
        monoforum: false,
        id: 25,
        access_hash: 1,
        title: "Closed Channel".into(),
        until_date: None,
    };
    let names = mapping::names(&[], &[group.into(), channel.into()]);
    assert_eq!(names[&-9], "Closed Group");
    assert_eq!(names[&-1_000_000_000_025], "Closed Channel");
}
