// SPDX-License-Identifier: GPL-3.0-or-later
//! The limit of an upload is the time without progress, not the whole upload.
use std::time::{Duration, Instant};
use ta_transcription::{Timing, TranscriptionClient, TranscriptionError, Upload};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
};

const LIMIT: Duration = Duration::from_secs(1);
/// Much more than the socket buffers of both sides hold.
const SIZE: u64 = 32 << 20;

/// Read the request in small steps. Without `steady`, stop after the first.
async fn receive(mut stream: TcpStream, steady: bool) {
    let mut step = vec![0; 160 << 10];
    let (mut head, mut length, mut seen) = (Vec::new(), None, 0);
    while length.is_none_or(|length| seen < length) {
        let read = stream.read(&mut step).await.unwrap();
        assert_ne!(read, 0, "the client gave up");
        seen += read;
        if !steady {
            return std::future::pending().await;
        }
        if length.is_none() {
            head.extend_from_slice(&step[..read]);
            let text = String::from_utf8_lossy(&head).to_lowercase();
            if let Some((fields, _)) = text.split_once("\r\n\r\n") {
                let (_, value) = fields.split_once("content-length: ").unwrap();
                let body: usize = value.lines().next().unwrap().parse().unwrap();
                length = Some(fields.len() + 4 + body);
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let answer =
        "HTTP/1.1 202 Accepted\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{\"id\":\"j\"}";
    stream.write_all(answer.as_bytes()).await.unwrap();
}

async fn upload(steady: bool) -> (Result<serde_json::Value, TranscriptionError>, Duration) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 << 10).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(1).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        receive(stream, steady).await;
    });
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file().set_len(SIZE).unwrap();
    let timing = Timing {
        upload: LIMIT,
        ..Timing::default()
    };
    let client = TranscriptionClient::with_timing(&url, "", Default::default(), timing).unwrap();
    let start = Instant::now();
    let media = Upload::File(file.path().to_owned());
    let answer = client.submit_job(&media, "clip.ogg", "hash", None).await;
    let time = start.elapsed();
    server.abort();
    (answer, time)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_but_steady_upload_may_take_longer_than_the_limit() {
    let (answer, time) = upload(true).await;
    assert_eq!(answer.unwrap()["id"], "j");
    assert!(time > LIMIT, "too fast to prove anything: {time:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_receiver_that_stops_reading_ends_the_upload() {
    let (answer, time) = upload(false).await;
    let error = answer.unwrap_err();
    assert!(error.stalled && error.transient, "{error:?}");
    assert!(time < LIMIT * 20, "{time:?}");
}
