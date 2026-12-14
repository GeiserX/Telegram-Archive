// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::{collections::VecDeque, sync::Mutex};

type Chunk = Rpc<(i32, Vec<u8>)>;
struct Fake(Mutex<VecDeque<(i32, Chunk)>>);

impl Source for Fake {
    async fn dc(&self) -> Rpc<i32> {
        Err(Error::Disconnected)
    }
    async fn chunk(&self, dc: i32, loc: &t::InputWebFileGeoPointLocation, offset: i32) -> Chunk {
        let (expected, answer) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        assert_eq!((dc, offset, loc.access_hash), (4, expected, 11));
        assert!(matches!(&loc.geo_point,e::InputGeoPoint::Point(g) if g.accuracy_radius.is_none()));
        answer
    }
}

fn location() -> Location {
    Location {
        chat: 7,
        id: 1,
        kind: "geo",
        point: Some(t::GeoPoint {
            lat: 1e-5,
            long: 2.5,
            access_hash: 11,
            accuracy_radius: Some(5),
        }),
    }
}

#[tokio::test(start_paused = true)]
async fn listener_retries_short_wait_once_defers_long_wait_then_reuses_image() {
    let flood = |seconds| {
        Err(Error::Flood {
            seconds,
            premium: false,
        })
    };
    let mut full = vec![0; 512 * 1024];
    full[..3].copy_from_slice(b"\xff\xd8\xff");
    let size = full.len() as i32 + 1;
    let fake = Fake(Mutex::new(VecDeque::from([
        (0, flood(61)),
        (0, flood(2)),
        (0, Ok((size, full))),
        (size - 1, Ok((size, vec![1]))),
    ])));
    let root = tempfile::tempdir().unwrap();
    let mut maps = Previews::listener();
    let loc = location();
    assert!(matches!(
        maps.picture(Some(&fake), root.path(), &loc, 60).await,
        Outcome::Deferred
    ));
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(matches!(
        maps.picture(Some(&fake), root.path(), &loc, 60).await,
        Outcome::Deferred
    ));
    tokio::time::advance(Duration::from_secs(1)).await;
    let start = Instant::now();
    for _ in 0..2 {
        let Outcome::Saved(image) = maps.picture(Some(&fake), root.path(), &loc, 60).await else {
            panic!()
        };
        assert_eq!(image.name, "map_206a66029fdcb66a.jpg");
        assert_eq!(image.size, i64::from(size));
    }
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert!(fake.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejects_non_images_and_inconsistent_lengths() {
    let fake = Fake(Mutex::new(VecDeque::from([
        (0, Ok((4, b"html".to_vec()))),
        (0, Ok((4, b"\xff\xd8\xff".to_vec()))),
        (3, Ok((5, vec![0, 1]))),
        (0, Ok((MAX as i32, vec![0]))),
    ])));
    let root = tempfile::tempdir().unwrap();
    let mut maps = Previews::history();
    for _ in 0..3 {
        assert!(matches!(
            maps.picture(Some(&fake), root.path(), &location(), 60)
                .await,
            Outcome::Deferred
        ));
    }
    assert!(fake.0.lock().unwrap().is_empty());
    assert_eq!(fs::read_dir(root.path().join("7")).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_redirected_chat_directory() {
    let fake = Fake(Mutex::default());
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("7")).unwrap();
    let mut maps = Previews::listener();
    assert!(matches!(
        maps.picture(Some(&fake), root.path(), &location(), 60)
            .await,
        Outcome::Deferred
    ));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}
