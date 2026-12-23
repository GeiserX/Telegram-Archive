// SPDX-License-Identifier: GPL-3.0-or-later
//! Which stored sender details each login gets, asked of the real viewer
//! over HTTP. A name that only the shared `users` row holds starts with
//! "Common" and its photo file holds "common"; each account's own rows say
//! "Own". So one search per response shows which row it came from.
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use ta_db::Database;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
    time::timeout,
};

// Account 1 alone at first. Its private chat 101 recorded photo 551.
const FIRST: &str = "
INSERT INTO users(id,first_name,last_name,username,phone,is_bot) VALUES
 (101,'CommonA','CommonB','common_one','+10000000001',0),
 (102,'CommonC','CommonD','common_two','+10000000002',0),
 (103,'CommonE',NULL,'common_three','+10000000003',0),
 (104,NULL,NULL,'common_four',NULL,0);
UPDATE users SET account_deleted_at='2026-01-09 00:00:00';
INSERT INTO chats(account_id,id,ref,type,title,first_name,last_name,username,avatar_photo_id,last_synced_message_id) VALUES
 (1,-11,'group-1','group','Test Group',NULL,NULL,NULL,NULL,0),
 (1,101,'dm-1','private',NULL,'OwnOne',NULL,'own_one',551,0);
INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,reply_to_msg_id,is_outgoing,is_pinned,is_deleted,raw_data) VALUES
 (1,-11,1,101,NULL,'2026-01-01 10:01:00','needle #tagged',NULL,0,1,0,'{}'),
 (1,-11,2,102,NULL,'2026-01-01 10:02:00','needle',1,0,0,0,'{}'),
 (1,-11,3,102,NULL,'2026-01-01 10:03:00','needle',2,0,0,0,'{}'),
 (1,101,1,101,NULL,'2026-01-01 10:04:00','needle',NULL,0,0,0,'{}');
INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,file_path) VALUES
 (1,-11,2,'m1','photo',1,'-11/p.jpg');
";

// Account 2 holds a private chat with 102 only, account 3 one with 101.
const REST: &str = "
INSERT INTO accounts(id,label) VALUES(2,'second'),(3,'third');
INSERT INTO chats(account_id,id,ref,type,title,first_name,last_name,username,avatar_photo_id,account_deleted_at,last_synced_message_id) VALUES
 (2,-21,'group-2','group','Test Group Two',NULL,NULL,NULL,NULL,NULL,0),
 (2,-22,'other-2','group','Test Group Three',NULL,NULL,NULL,NULL,NULL,0),
 (2,102,'dm-2','private',NULL,'OwnTwo','OwnLast','own_two',NULL,'2026-01-08 00:00:00',0),
 (2,104,'empty-2','private',NULL,NULL,NULL,NULL,NULL,NULL,0),
 (3,-31,'group-3','group','Test Group Four',NULL,NULL,NULL,NULL,NULL,0),
 (3,101,'dm-3','private',NULL,'OwnThree',NULL,NULL,NULL,NULL,0);
INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at) VALUES(2,102,552,'2026-01-01 00:00:00');
INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,reply_to_msg_id,is_outgoing,is_pinned,is_deleted,raw_data) VALUES
 (2,-21,1,101,NULL,'2026-01-02 10:01:00','needle #tagged',NULL,0,1,0,'{}'),
 (2,-21,2,102,NULL,'2026-01-02 10:02:00','needle',1,0,0,0,'{}'),
 (2,-21,3,103,'OwnStored','2026-01-02 10:03:00','needle',2,0,0,0,'{}'),
 (2,-21,4,102,'','2026-01-02 10:04:00','needle',3,0,0,0,'{}'),
 (2,-21,5,101,NULL,'2026-01-02 10:05:00','needle',4,0,0,0,'{}'),
 (2,-22,1,103,'OwnStored','2026-01-02 10:06:00','needle',NULL,0,0,0,'{}'),
 (2,104,1,104,NULL,'2026-01-02 10:07:00','needle',NULL,0,0,0,'{}'),
 (3,-31,1,101,NULL,'2026-01-03 10:01:00','needle',NULL,0,1,0,'{}'),
 (3,-31,2,102,NULL,'2026-01-03 10:02:00','needle',1,0,0,0,'{}');
-- Two copies of one group: the same message ids in both accounts. Message 3
-- is the group posting as itself.
INSERT INTO chats(account_id,id,ref,type,title,first_name,username,last_synced_message_id) VALUES
 (1,-41,'both-1','group','Test Group Five','OwnGroup','own_group',0),
 (2,-41,'both-2','group','Test Group Five','OwnGroup','own_group',0);
INSERT INTO messages(account_id,chat_id,id,sender_id,date,text,reply_to_msg_id,is_outgoing,is_pinned,is_deleted,raw_data)
 SELECT account_id,-41,n,sender,'2026-01-04 10:00:00','needle',reply,0,0,0,'{}' FROM chats
 JOIN (SELECT 1 AS n,101 AS sender,NULL AS reply UNION ALL SELECT 2,102,1 UNION ALL SELECT 3,-41,2) m ON 1=1
 WHERE chats.id=-41;
INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,file_path) VALUES
 (2,-21,1,'m1','photo',1,'-21/p.jpg'),(2,-21,2,'m2','photo',1,'-21/p.jpg'),
 (2,-21,3,'m3','photo',1,'-21/p.jpg'),(3,-31,1,'m1','photo',1,'-31/p.jpg');
";

const REFS: [&str; 11] = [
    "both-1", "both-2", "group-1", "dm-1", "group-2", "other-2", "dm-2", "empty-2", "group-3",
    "dm-3", "absent",
];

async fn run(db: &Database, sql: &'static str) {
    match db {
        Database::Sqlite(pool) => sqlx::raw_sql(sql).execute(pool).await.map(drop),
        Database::Postgres(pool) => sqlx::raw_sql(sql).execute(pool).await.map(drop),
    }
    .unwrap();
}

fn files(media: &Path) {
    for dir in ["avatars/users", "avatars/chats", "-11", "-21", "-31"] {
        std::fs::create_dir_all(media.join(dir)).unwrap();
    }
    for (name, data) in [
        (
            "avatars/users/101_551.jpg",
            "own photo of account 1, common elsewhere",
        ),
        ("avatars/users/102_552.jpg", "own photo of account 2"),
        ("avatars/users/102_559.jpg", "common photo of 102"),
        ("avatars/users/103_553.jpg", "common photo of 103"),
        ("avatars/users/104.jpg", "common photo of 104"),
        ("avatars/chats/-21_554.jpg", "common photo of a group"),
        ("-11/p.jpg", "jpg"),
        ("-21/p.jpg", "jpg"),
        ("-31/p.jpg", "jpg"),
    ] {
        std::fs::write(media.join(name), data).unwrap();
    }
}

struct Viewer {
    _child: Child,
    port: u16,
}

struct Reply {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl Viewer {
    async fn start(root: &Path, url: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"));
        command.env_clear();
        for key in ["SystemRoot", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let mut child = command
            .env("PYTHON_DOTENV_DISABLED", "1")
            .env("VIEWER_PORT", "0")
            .env("BACKUP_PATH", root)
            .env("DATABASE_URL", url)
            .env("VIEWER_USERNAME", "operator")
            .env("VIEWER_PASSWORD", "synthetic")
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
        let port = timeout(Duration::from_secs(30), async {
            loop {
                let line = log.next_line().await.unwrap().expect("viewer exited");
                if let Some((_, address)) = line.split_once(" - Viewer listening on ") {
                    break address.rsplit(':').next().unwrap().parse().unwrap();
                }
            }
        })
        .await
        .unwrap();
        // Keep reading, so a full pipe never blocks the viewer.
        tokio::spawn(async move { while let Ok(Some(_)) = log.next_line().await {} });
        Self {
            _child: child,
            port,
        }
    }

    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: viewer.invalid\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        stream
            .write_all(format!("{request}\r\n{body}").as_bytes())
            .await
            .unwrap();
        let mut raw = Vec::new();
        timeout(Duration::from_secs(30), stream.read_to_end(&mut raw))
            .await
            .unwrap()
            .unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8(raw[..split].to_vec()).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap()[9..12].parse().unwrap();
        let headers: BTreeMap<_, _> = lines
            .filter_map(|l| l.split_once(": "))
            .map(|(k, v)| (k.to_lowercase(), v.to_owned()))
            // Signing in also clears other cookies; keep the session's own.
            .filter(|(k, v)| k != "set-cookie" || v.starts_with("viewer_auth="))
            .collect();
        let mut rest = &raw[split + 4..];
        let mut body = Vec::new();
        if headers
            .get("transfer-encoding")
            .is_some_and(|v| v == "chunked")
        {
            loop {
                let end = rest.windows(2).position(|w| w == b"\r\n").unwrap();
                let size = std::str::from_utf8(&rest[..end]).unwrap();
                let size = usize::from_str_radix(size, 16).unwrap();
                if size == 0 {
                    break;
                }
                body.extend_from_slice(&rest[end + 2..end + 2 + size]);
                rest = &rest[end + 4 + size..];
            }
        } else {
            body = rest.to_vec();
        }
        Reply {
            status,
            headers,
            body,
        }
    }

    async fn sign_in(&self, path: &str, body: Value) -> String {
        let reply = self.send("POST", path, &[], &body.to_string()).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        let cookie = &reply.headers["set-cookie"];
        cookie.split(';').next().unwrap().to_owned()
    }

    async fn get(&self, cookie: &str, path: &str) -> Reply {
        self.send("GET", path, &[("Cookie", cookie)], "").await
    }
}

/// Every read that can carry a sender's details, with its answer.
async fn everything(viewer: &Viewer, cookie: &str) -> BTreeMap<String, (u16, Vec<u8>)> {
    let mut paths: Vec<String> = [
        "/api/chats",
        "/api/chats?search=common",
        "/api/search/messages?q=needle",
        "/api/tags/%23tagged",
        "/api/changes",
        "/api/accounts",
        "/api/folders",
        "/api/stats",
    ]
    .map(str::to_owned)
    .into();
    for name in REFS {
        for tail in [
            "",
            "/messages",
            "/messages?search=needle",
            "/messages/by-date?date=2026-01-02",
            "/pinned",
            "/media",
            "/export",
            "/avatars",
            "/stats",
            "/topics",
        ] {
            paths.push(format!("/api/chats/{name}{tail}"));
        }
        paths.push(format!("/media/avatar/{name}"));
        for photo in [551, 552, 553, 554, 559] {
            paths.push(format!("/media/avatar/{name}?photo_id={photo}"));
        }
        for message in 1..=5 {
            paths.push(format!("/media/avatar/{name}/{message}"));
            paths.push(format!("/media/{name}/{message}_photo"));
        }
    }
    for guess in [
        "/media/avatars/users/102_559.jpg",
        "/media/avatars/users%2F102_559.jpg",
        "/media/users/102_559.jpg",
        "/media/avatar/102_559.jpg",
        "/media/avatar/users%2F102_559.jpg",
        "/media/thumb/320/avatars/users%2F102_559.jpg",
        "/media/thumb/320/group-2/..%2Favatars%2Fusers%2F102_559.jpg",
        "/media/group-2/..%2Favatars%2Fusers%2F102_559.jpg",
        "/static/../media/avatars/users/102_559.jpg",
    ] {
        paths.push(guess.to_owned());
    }
    let mut out = BTreeMap::new();
    for path in paths {
        let reply = viewer.get(cookie, &path).await;
        assert!(reply.status < 500, "{path} {}", reply.status);
        out.insert(path, (reply.status, reply.body));
    }
    out
}

/// The advertised avatar links that this login cannot open.
fn dead_links(answers: &BTreeMap<String, (u16, Vec<u8>)>) -> Vec<String> {
    fn walk(value: &Value, links: &mut Vec<String>) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if key.ends_with("avatar_url")
                        && let Some(link) = value.as_str()
                    {
                        links.push(link.to_owned());
                    }
                    walk(value, links);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, links)),
            _ => {}
        }
    }
    let mut dead = Vec::new();
    for (path, (_, body)) in answers {
        let mut links = Vec::new();
        if let Ok(value) = serde_json::from_slice(body) {
            walk(&value, &mut links);
        }
        links.retain(|link| answers[link].0 != 200);
        dead.extend(links.iter().map(|link| format!("{path} links {link}")));
    }
    dead
}

/// The reads whose answer holds a detail of the shared row.
fn common(answers: &BTreeMap<String, (u16, Vec<u8>)>) -> Vec<&str> {
    answers
        .iter()
        // The query text itself comes back in a search answer.
        .filter(|(path, _)| !path.contains("search=common"))
        .filter(|(_, (_, body))| {
            String::from_utf8_lossy(body)
                .to_lowercase()
                .contains("common")
        })
        .map(|(path, _)| path.as_str())
        .collect()
}

fn row(answers: &BTreeMap<String, (u16, Vec<u8>)>, path: &str, id: i64) -> Value {
    let body: Value = serde_json::from_slice(&answers[path].1).unwrap();
    let rows = if body.is_array() {
        &body
    } else {
        &body["items"]
    };
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id || row["message_id"] == id)
        .unwrap()
        .clone()
}

fn preview(answers: &BTreeMap<String, (u16, Vec<u8>)>, reference: &str) -> Value {
    let body: Value = serde_json::from_slice(&answers["/api/chats"].1).unwrap();
    body["chats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|chat| chat["ref"] == reference)
        .unwrap()["preview"]["sender"]
        .clone()
}

async fn check(root: &Path, url: &str) {
    let media = root.join("media");
    files(&media);
    let db = Database::connect(url).await.unwrap();
    db.migrate().await.unwrap();
    run(&db, FIRST).await;
    let viewer = Viewer::start(root, url).await;
    let master = viewer
        .sign_in(
            "/api/login",
            json!({"username":"operator","password":"synthetic"}),
        )
        .await;
    let login = async |name: &str, grant: Value| {
        let mut body = json!({"username":name,"password":"synthetic-pass"});
        for (key, value) in grant.as_object().unwrap() {
            body[key] = value.clone();
        }
        let reply = viewer
            .send(
                "POST",
                "/api/admin/viewers",
                &[("Cookie", &master)],
                &body.to_string(),
            )
            .await;
        assert_eq!(reply.status, 200, "{}", reply.text());
        viewer
            .sign_in(
                "/api/login",
                json!({"username":name,"password":"synthetic-pass"}),
            )
            .await
    };
    let full = login("full", json!({})).await;
    let one = login("one", json!({"allowed_accounts":[1]})).await;

    // One account: a grant leaves the sender details as they are.
    let all = everything(&viewer, &full).await;
    let limited = everything(&viewer, &one).await;
    for (path, answer) in &all {
        // Statistics count per grant, and a change cursor differs per answer.
        if !matches!(path.as_str(), "/api/stats" | "/api/changes") {
            assert_eq!(&limited[path], answer, "{path}");
        }
    }
    let path = "/api/chats/group-1/messages";
    assert_eq!(row(&all, path, 2)["first_name"], "CommonC");
    assert_eq!(
        row(&all, path, 2)["sender_avatar_url"],
        "/media/avatar/group-1/2"
    );
    assert_eq!(preview(&all, "group-1"), "CommonC");
    drop((all, limited));

    run(&db, REST).await;
    let two = login("two", json!({"allowed_accounts":[2]})).await;
    let chat = login("chat", json!({"allowed_chat_refs":["group-2"]})).await;
    let pair = login("pair", json!({"allowed_accounts":[1,2]})).await;
    let every = login("every", json!({"allowed_accounts":[1,2,3]})).await;
    let reply = viewer
        .send(
            "POST",
            "/api/admin/tokens",
            &[("Cookie", &master)],
            &json!({"label":"test link","allowed_chat_refs":["group-2"]}).to_string(),
        )
        .await;
    let link = viewer
        .sign_in("/auth/token", json!({"token":reply.json()["token"]}))
        .await;

    // Without a grant the shared row still fills each gap.
    for (name, cookie) in [("master", &master), ("full", &full)] {
        let answers = everything(&viewer, cookie).await;
        let found = common(&answers);
        assert_eq!(dead_links(&answers), Vec::<String>::new());
        for path in [
            "/api/chats",
            "/api/chats/group-2/messages",
            "/api/chats/group-2/messages?search=needle",
            "/api/chats/group-2/messages/by-date?date=2026-01-02",
            "/api/chats/group-2/pinned",
            "/api/chats/group-2/media",
            "/api/chats/group-2/export",
            "/media/avatar/group-2",
            "/media/avatar/group-2/1",
            "/media/avatar/group-2/3",
            "/media/avatar/empty-2",
        ] {
            assert!(found.contains(&path), "{name} {path}");
        }
        assert_eq!(preview(&answers, "group-2"), "CommonA");
        assert_eq!(preview(&answers, "other-2"), "CommonE");
    }

    let mut wrong = Vec::new();
    for (name, cookie) in [
        ("one", &one),
        ("two", &two),
        ("chat", &chat),
        ("link", &link),
        ("pair", &pair),
        ("every", &every),
    ] {
        let answers = everything(&viewer, cookie).await;
        wrong.extend(dead_links(&answers).iter().map(|l| format!("{name} {l}")));
        for path in common(&answers) {
            // The photo account 1 recorded is its own to show.
            let own = matches!(name, "one" | "pair" | "every")
                && (path.starts_with("/media/avatar/dm-1")
                    || path == "/media/avatar/group-1/1"
                    || path == "/media/avatar/both-1/1");
            if !own {
                wrong.push(format!("{name} {path}"));
            }
        }
        if name != "one" {
            let path = "/api/chats/group-2/messages";
            let own = row(&answers, path, 2);
            for (field, value) in [
                ("first_name", json!("OwnTwo")),
                ("last_name", json!("OwnLast")),
                ("username", json!("own_two")),
                ("sender_avatar_url", json!("/media/avatar/group-2/2")),
            ] {
                if own[field] != value {
                    wrong.push(format!("{name} {path} 2 {field} {}", own[field]));
                }
            }
            if !own["sender_account_deleted_at"]
                .as_str()
                .is_some_and(|date| date.starts_with("2026-01-08"))
            {
                wrong.push(format!("{name} deleted date"));
            }
            // A stored name stands alone: the account holds no row for 103.
            let stored = row(&answers, path, 3);
            for (field, value) in [
                ("sender_name", json!("OwnStored")),
                ("first_name", Value::Null),
                ("username", Value::Null),
                ("sender_account_deleted_at", Value::Null),
                ("sender_avatar_url", Value::Null),
                ("reply_to_sender_name", json!("OwnTwo OwnLast")),
            ] {
                if stored[field] != value {
                    wrong.push(format!("{name} {path} 3 {field} {}", stored[field]));
                }
            }
            for (path, id, value) in [
                ("/api/chats/group-2/media", 1, Value::Null),
                ("/api/chats/group-2/media", 2, json!("OwnTwo OwnLast")),
                ("/api/chats/group-2/media", 3, json!("OwnStored")),
            ] {
                let found = row(&answers, path, id)["sender_name"].clone();
                if found != value {
                    wrong.push(format!("{name} {path} {id} {found}"));
                }
            }
            if preview(&answers, "group-2") != Value::Null {
                wrong.push(format!("{name} chat list group-2"));
            }
            let export: Value =
                serde_json::from_slice(&answers["/api/chats/group-2/export"].1).unwrap();
            let names: Vec<_> = export["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["sender"]["name"].as_str().unwrap())
                .collect();
            if names
                != [
                    "Unknown",
                    "OwnTwo OwnLast",
                    "OwnStored",
                    "OwnTwo OwnLast",
                    "Unknown",
                ]
            {
                wrong.push(format!("{name} export {names:?}"));
            }
            if answers["/media/avatar/group-2/2"].1 != b"own photo of account 2" {
                wrong.push(format!("{name} own photo"));
            }
        }
        if matches!(name, "two" | "pair" | "every") && preview(&answers, "other-2") != "OwnStored" {
            wrong.push(format!("{name} chat list other-2"));
        }
        // The last message there is the group's own. A group is no sender.
        for (login, reference) in [("one", "both-1"), ("two", "both-2")] {
            if name == login && preview(&answers, reference) != Value::Null {
                wrong.push(format!("{name} chat list {reference}"));
            }
        }
        // Each message takes its own account's row, not another granted one's.
        for (reference, id, value) in [
            ("group-1", 1, json!("OwnOne")),
            ("group-1", 2, Value::Null),
            ("group-2", 1, Value::Null),
            ("group-3", 1, json!("OwnThree")),
            ("group-3", 2, Value::Null),
            ("both-1", 3, Value::Null),
            ("both-2", 3, Value::Null),
        ] {
            let path = format!("/api/chats/{reference}/messages");
            if answers[&path].0 == 200 {
                let found = row(&answers, &path, id)["first_name"].clone();
                if found != value {
                    wrong.push(format!("{name} {path} {id} {found}"));
                }
            }
        }
        // The two copies share their message ids, not their names.
        for (reference, id, value) in [
            ("both-1", 2, json!("OwnOne")),
            ("both-1", 3, Value::Null),
            ("both-2", 2, Value::Null),
            ("both-2", 3, json!("OwnTwo OwnLast")),
        ] {
            let path = format!("/api/chats/{reference}/messages");
            if answers[&path].0 == 200 {
                let found = row(&answers, &path, id);
                if found["reply_to_sender_name"] != value || !found["username"].is_null() && id == 3
                {
                    wrong.push(format!("{name} {path} {id} reply {found}"));
                }
            }
        }
        let seen = |r: &str| answers[&format!("/api/chats/{r}/messages")].0 == 200;
        assert_eq!(
            [
                seen("group-1"),
                seen("group-2"),
                seen("other-2"),
                seen("group-3")
            ],
            match name {
                "one" => [true, false, false, false],
                "two" => [false, true, true, false],
                "pair" => [true, true, true, false],
                "every" => [true, true, true, true],
                _ => [false, true, false, false],
            },
            "{name}"
        );
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );

    // Logins that share a browser or a proxy: an answer to one login, and its
    // validators, never stand for another login's answer.
    let photo = "/media/avatar/group-2/3";
    let before = viewer.get(&full, photo).await;
    assert_eq!(
        (before.status, before.body.as_slice()),
        (200, &b"common photo of 103"[..])
    );
    assert_eq!(before.headers["cache-control"], "private, no-cache");
    let validators = [
        ("If-None-Match", before.headers["etag"].as_str()),
        (
            "If-Modified-Since",
            before.headers["last-modified"].as_str(),
        ),
    ];
    for cookie in [&two, &link, &one] {
        for (name, value) in validators {
            let reply = viewer
                .send("GET", photo, &[("Cookie", cookie), (name, value)], "")
                .await;
            assert_eq!(reply.status, 404);
            assert!(!reply.headers.contains_key("etag"));
        }
    }
    let again = viewer
        .send("GET", photo, &[("Cookie", &full), validators[0]], "")
        .await;
    assert_eq!(again.status, 304);
    // The account then records a photo of the same time and size. The copy
    // another login left is not confirmed; the login's own copy is.
    let users = media.join("avatars/users");
    let kept = std::fs::metadata(users.join("103_553.jpg")).unwrap();
    let recorded = users.join("103_560.jpg");
    std::fs::write(&recorded, format!("{:<19}", "own photo of 103")).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&recorded)
        .unwrap()
        .set_modified(kept.modified().unwrap())
        .unwrap();
    assert_eq!(kept.len(), 19);
    run(
        &db,
        "INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at)
         VALUES(2,103,560,'2026-01-05 00:00:00')",
    )
    .await;
    let range = ("Range", "bytes=0-2");
    let ask = async |cookie: &str, method: &str, sent: &[(&str, &str)]| {
        let mut headers = vec![("Cookie", cookie)];
        headers.extend_from_slice(sent);
        viewer.send(method, photo, &headers, "").await
    };
    // Any time, however late, and any copy's tag: the file, whole.
    let future = "Fri, 01 Jan 2100 00:00:00 GMT";
    let mut tag = String::new();
    for method in ["GET", "HEAD"] {
        for sent in [
            &[][..],
            &validators[..],
            &validators[..1],
            &validators[1..],
            &[("If-Modified-Since", future)],
            &[range, ("If-Range", validators[0].1)],
            &[range, ("If-Range", validators[1].1)],
        ] {
            let reply = ask(&two, method, sent).await;
            assert_eq!(reply.status, 200, "{method} {sent:?}");
            assert!(!reply.headers.contains_key("last-modified"));
            assert_eq!(reply.headers["cache-control"], "private, no-cache");
            assert_eq!(reply.headers["content-length"], "19");
            if method == "GET" {
                assert_eq!(reply.text().trim_end(), "own photo of 103");
            }
            tag = reply.headers["etag"].clone();
        }
    }
    let own = ("If-None-Match", tag.as_str());
    assert_eq!(ask(&two, "GET", &[own]).await.status, 304);
    assert_eq!(ask(&two, "HEAD", &[own]).await.status, 304);
    let part = ask(&two, "GET", &[range, ("If-Range", &tag)]).await;
    assert_eq!((part.status, part.text().as_str()), (206, "own"));
    // The other way round, and for a login of another account.
    assert_eq!(ask(&full, "GET", &[own]).await.status, 200);
    assert_eq!(ask(&one, "GET", &[own]).await.status, 404);
    let plain = ask(&full, "GET", &[]).await;
    assert_eq!(plain.headers["last-modified"], validators[1].1);
    assert_eq!(plain.headers["etag"], validators[0].1);
    for path in [
        "/api/chats",
        "/api/chats/group-2/messages",
        "/api/chats/group-2/media",
        "/api/chats/group-2/export",
        "/api/search/messages?q=needle",
    ] {
        let first = viewer.get(&full, path).await;
        assert!(!first.headers.contains_key("etag"), "{path}");
        assert!(!first.headers.contains_key("last-modified"), "{path}");
        let second = viewer.get(&two, path).await;
        assert!(!second.text().contains("Common"), "{path}");
        assert_eq!(viewer.get(&full, path).await.body, first.body, "{path}");
        assert_eq!(viewer.get(&two, path).await.body, second.body, "{path}");
    }

    // A grant the viewer cannot read permits nothing.
    run(
        &db,
        "UPDATE viewer_accounts SET allowed_accounts='not json' WHERE username='two';
         UPDATE viewer_sessions SET allowed_accounts='not json' WHERE username='two';",
    )
    .await;
    let answers = everything(&viewer, &two).await;
    assert_eq!(common(&answers), Vec::<&str>::new());
    assert_eq!(answers["/api/chats/group-2/messages"].0, 404);
    assert_eq!(answers["/media/avatar/group-2/2"].0, 404);
}

#[tokio::test]
async fn sqlite_logins_get_the_sender_details_their_accounts_stored() {
    let root = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&root.path().join("archive.db")).unwrap();
    check(root.path(), &url).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL cluster from ci/integration.sh"]
async fn postgres_logins_get_the_sender_details_their_accounts_stored() {
    let root = tempfile::tempdir().unwrap();
    let socket = std::env::var("TA_VIEWER_START_TEST_SOCKET").unwrap();
    check(
        root.path(),
        &format!("postgresql://fixture@localhost/sender_details_test?host={socket}"),
    )
    .await;
}
