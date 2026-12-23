// SPDX-License-Identifier: GPL-3.0-or-later
//! Exports whose clients stop reading, asked of the real viewer over HTTP.
use std::{process::Stdio, time::Duration};
use ta_db::Database;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpSocket, TcpStream},
    process::Command,
    time::timeout,
};

/// Sends a GET request and reads up to the end of the response head. The
/// small receive buffer makes a client that reads no more stop the viewer.
async fn get(port: u16, path: &str) -> (TcpStream, String) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let mut stream = socket.connect(([127, 0, 0, 1], port).into()).await.unwrap();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: viewer.invalid\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    timeout(Duration::from_secs(20), async {
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no answer to {path}"));
    (stream, String::from_utf8(head).unwrap().to_lowercase())
}

#[tokio::test]
async fn ten_stalled_exports_leave_the_viewer_working() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}", dir.path().join("archive.db").display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // About 16 MB, more than the buffers between the viewer and its client.
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id)
          VALUES(1,-7,'room','group','Test Room',0);
         WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM n WHERE id<8000)
          INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
          SELECT 1,-7,id,'2025-02-03 00:00:00',hex(zeroblob(1000)),0,0 FROM n;",
    )
    .execute(pool)
    .await
    .unwrap();
    db.close().await;

    let mut command = Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"));
    command.env_clear();
    for key in ["SystemRoot", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut viewer = command
        .env("PYTHON_DOTENV_DISABLED", "1")
        .env("VIEWER_PORT", "0")
        .env("BACKUP_PATH", dir.path())
        .env("DATABASE_URL", &url)
        .env("ALLOW_ANONYMOUS_VIEWER", "true")
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut log = BufReader::new(viewer.stderr.take().unwrap()).lines();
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
    tokio::spawn(async move { while let Ok(Some(_)) = log.next_line().await {} });

    let mut stalled = Vec::new();
    for number in 1..=10 {
        let (stream, head) = get(port, "/api/chats/room/export").await;
        let expected = if number <= 3 { "200" } else { "503" };
        assert_eq!(&head[9..12], expected, "export {number}: {head}");
        assert_eq!(head.contains("\r\nretry-after: 30\r\n"), number > 3);
        stalled.push(stream);
    }
    for path in ["/api/health", "/api/chats/room/messages?limit=1"] {
        let (_, head) = get(port, path).await;
        assert_eq!(&head[9..12], "200", "{path}");
    }
    // The clients leave. The next export gets a place.
    drop(stalled);
    let (_, head) = get(port, "/api/chats/room/export").await;
    assert_eq!(&head[9..12], "200");
}
