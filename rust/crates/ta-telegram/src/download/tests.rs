use super::*;
use crate::Wire;
use grammers_client::{
    InvocationError,
    session::{
        BoxFuture,
        storages::{MemorySession, erase},
    },
};
use std::{
    collections::VecDeque,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};
use tl::{Deserializable, Identifiable, Serializable, enums as e, types as t};

type Reply = grammers_client::Result<Vec<u8>>;

#[derive(Default)]
pub(super) struct Script {
    pub(super) replies: Mutex<VecDeque<Reply>>,
    pub(super) requests: Mutex<Vec<(i32, Vec<u8>)>>,
}

impl Wire for Script {
    fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, Reply> {
        self.requests.lock().unwrap().push((dc, body));
        Box::pin(std::future::ready(
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected request"),
        ))
    }
}

pub(super) fn rpc(code: i32, name: &str) -> Reply {
    Err(InvocationError::Rpc(
        t::RpcError {
            error_code: code,
            error_message: name.into(),
        }
        .into(),
    ))
}

pub(super) fn source(size: u64) -> Download {
    Download {
        location: t::InputDocumentFileLocation {
            id: 1,
            access_hash: 0,
            file_reference: vec![],
            thumb_size: String::new(),
        }
        .into(),
        dc: None,
        expected_bytes: Some(size),
        max_bytes: 4 * MIB,
    }
}

fn page(bytes: Vec<u8>) -> Reply {
    Ok(File::File(t::upload::File {
        r#type: e::storage::FileType::FileUnknown,
        mtime: 0,
        bytes,
    })
    .to_bytes())
}

fn config(cdn: bool) -> Reply {
    let route = t::DcOption {
        ipv6: false,
        media_only: false,
        tcpo_only: false,
        cdn,
        r#static: true,
        this_port_only: false,
        id: 4,
        ip_address: "192.0.2.1".into(),
        port: 443,
        secret: None,
    };
    Ok(e::Config::Config(t::Config {
        default_p2p_contacts: false,
        preload_featured_stickers: false,
        revoke_pm_inbox: false,
        blocked_mode: false,
        force_try_ipv6: false,
        date: 0,
        expires: 0,
        test_mode: true,
        this_dc: 2,
        dc_options: vec![route.into()],
        dc_txt_domain_name: String::new(),
        chat_size_max: 0,
        megagroup_size_max: 0,
        forwarded_count_max: 0,
        online_update_period_ms: 0,
        offline_blur_timeout_ms: 0,
        offline_idle_timeout_ms: 0,
        online_cloud_timeout_ms: 0,
        notify_cloud_delay_ms: 0,
        notify_default_delay_ms: 0,
        push_chat_period_ms: 0,
        push_chat_limit: 0,
        edit_time_limit: 0,
        revoke_time_limit: 0,
        revoke_pm_time_limit: 0,
        rating_e_decay: 0,
        stickers_recent_limit: 0,
        channels_read_media_period: 0,
        tmp_sessions: None,
        call_receive_timeout_ms: 0,
        call_ring_timeout_ms: 0,
        call_connect_timeout_ms: 0,
        call_packet_timeout_ms: 0,
        me_url_prefix: String::new(),
        autoupdate_url_prefix: None,
        gif_search_username: None,
        venue_search_username: None,
        img_search_username: None,
        static_maps_provider: None,
        caption_length_max: 0,
        message_length_max: 0,
        webfile_dc_id: 4,
        suggested_lang_code: None,
        lang_pack_version: None,
        base_lang_pack_version: None,
        reactions_default: None,
        autologin_token: None,
    })
    .to_bytes())
}

#[tokio::test(start_paused = true)]
async fn web_file_retries_the_same_page_after_authorizing_a_regular_foreign_dc() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let point = t::InputWebFileGeoPointLocation {
        geo_point: e::InputGeoPoint::Empty,
        access_hash: 0,
        w: 320,
        h: 240,
        zoom: 15,
        scale: 2,
    };
    let export = e::auth::ExportedAuthorization::Authorization(t::auth::ExportedAuthorization {
        id: 1,
        bytes: vec![1],
    });
    let import = e::auth::Authorization::Authorization(t::auth::Authorization {
        setup_password_required: false,
        otherwise_relogin_days: None,
        tmp_sessions: None,
        future_auth_token: None,
        user: t::UserEmpty { id: 1 }.into(),
    });
    let web = e::upload::WebFile::File(t::upload::WebFile {
        size: CHUNK + 1,
        mime_type: "image/png".into(),
        file_type: e::storage::FileType::FilePng,
        mtime: 0,
        bytes: vec![8],
    });
    wire.replies.lock().unwrap().extend([
        rpc(401, "AUTH_KEY_UNREGISTERED"),
        config(false),
        Ok(export.to_bytes()),
        Ok(import.to_bytes()),
        rpc(420, "FLOOD_WAIT_1"),
        Ok(web.to_bytes()),
        rpc(401, "AUTH_KEY_UNREGISTERED"),
        config(false),
        Ok(export.to_bytes()),
        Ok(import.to_bytes()),
        rpc(420, "FLOOD_WAIT_2"),
        rpc(401, "AUTH_KEY_UNREGISTERED"),
        config(true),
        rpc(401, "SESSION_REVOKED"),
    ]);
    assert_eq!(
        backup
            .with_retry(Retry::default())
            .map_chunk(4, &point, CHUNK)
            .await
            .unwrap()
            .bytes,
        [8]
    );
    assert!(matches!(
        backup.map_chunk(4, &point, CHUNK).await,
        Err(Error::Flood { seconds: 2, .. })
    ));
    assert!(matches!(
        backup.map_chunk(4, &point, 0).await,
        Err(Error::Cdn)
    ));
    assert!(matches!(
        backup.map_chunk(4, &point, 0).await,
        Err(Error::Unauthorized)
    ));
    let calls = wire.requests.lock().unwrap();
    assert_eq!(calls[0], calls[4]);
    assert_eq!(calls[2].0, session.home_dc_id().unwrap());
    assert_eq!(
        &calls[2].1[..4],
        tl::functions::auth::ExportAuthorization::CONSTRUCTOR_ID.to_le_bytes()
    );
    assert_eq!(calls[3].0, 4);
    assert_eq!(
        &calls[3].1[..4],
        tl::functions::auth::ImportAuthorization::CONSTRUCTOR_ID.to_le_bytes()
    );
    assert_eq!(calls.len(), 14);
    assert_eq!(calls[0].0, 4);
    for i in [5, 6, 10] {
        assert_eq!(calls[0], calls[i]);
    }
}

fn parallel() -> DownloadOptions<'static> {
    DownloadOptions {
        parallel: Some(Parallel {
            min_bytes: MIB,
            requests: 100,
            part_bytes: 64 * 1024,
        }),
        cdn: None,
    }
}

#[derive(Default)]
struct Concurrent {
    size: u64,
    active: AtomicUsize,
    peak: AtomicUsize,
    stall: bool,
}

struct InFlight<'a>(&'a AtomicUsize);
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

impl Wire for Concurrent {
    fn send(&self, _: i32, body: Vec<u8>) -> BoxFuture<'_, Reply> {
        let r = GetFile::from_bytes(&body[4..]).unwrap();
        Box::pin(async move {
            let n = self.active.fetch_add(1, SeqCst) + 1;
            let _guard = InFlight(&self.active);
            self.peak.fetch_max(n, SeqCst);
            assert!((0..self.size as i64).contains(&r.offset));
            let index = r.offset / r.limit as i64;
            if index > 0 && self.stall {
                return std::future::pending().await;
            }
            if index % 2 == 1 {
                tokio::task::yield_now().await;
            }
            tokio::task::yield_now().await;
            let len = (self.size - r.offset as u64).min(r.limit as u64);
            page(vec![index as u8; len as usize])
        })
    }
}

async fn check_parallel_reassembly(size: u64) {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Concurrent {
        size,
        ..Default::default()
    };
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output");
    backup
        .download_with(&source(size), &path, &parallel())
        .await
        .unwrap();
    assert_eq!(wire.peak.load(SeqCst), 8);
    #[cfg(unix)]
    ta_files::testing::assert_plain_mode(&path);
    let bytes = fs::read(path).unwrap();
    assert_eq!(bytes.len() as u64, size);
    for (i, chunk) in bytes.chunks(64 * 1024).enumerate() {
        assert!(chunk.iter().all(|&b| b == i as u8));
    }
}

#[tokio::test]
async fn parallel_is_bounded_and_reassembles_partial_last_page_in_order() {
    check_parallel_reassembly(MIB + 7).await;
}

#[cfg(unix)]
#[test]
fn new_files_follow_the_umask() {
    ta_files::testing::under_umasks(&[
        "download::tests::parallel_is_bounded_and_reassembles_partial_last_page_in_order",
    ]);
}

#[tokio::test]
async fn parallel_stops_after_a_full_last_page() {
    check_parallel_reassembly(MIB).await;
}

#[tokio::test]
async fn cancellation_drops_pending_reads_and_preallocated_file() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Concurrent {
        size: MIB + 7,
        stall: true,
        ..Default::default()
    };
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output");
    let input = source(wire.size);
    let options = parallel();
    {
        let transfer = backup.download_with(&input, &path, &options);
        tokio::pin!(transfer);
        tokio::select! {
            r = &mut transfer => panic!("stalled transfer finished: {r:?}"),
            _ = async { while wire.active.load(SeqCst)<8 { tokio::task::yield_now().await; } } => {}
        }
        assert!(!path.exists());
    }
    assert_eq!(wire.active.load(SeqCst), 0);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn short_parallel_page_restarts_cleanly_but_flood_and_expiry_propagate() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output");
    wire.replies.lock().unwrap().extend([
        rpc(420, "FLOOD_PREMIUM_WAIT_7"),
        rpc(400, "FILE_REFERENCE_EXPIRED"),
        page(vec![1; 64 * 1024]),
        page(vec![2]),
        page(vec![3; CHUNK as usize]),
        page(vec![3; CHUNK as usize]),
    ]);
    assert!(matches!(
        backup.download_with(&source(MIB), &path, &parallel()).await,
        Err(Error::Flood { premium: true, .. })
    ));
    assert!(matches!(
        backup.download_with(&source(MIB), &path, &parallel()).await,
        Err(Error::RefreshFile)
    ));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    backup
        .download_with(&source(MIB), &path, &parallel())
        .await
        .unwrap();
    assert_eq!(fs::read(path).unwrap(), vec![3; MIB as usize]);
}

#[tokio::test]
async fn unsupported_cdn_proxy_stops_before_request_or_staging() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let mut cdn = Options::new(1);
    cdn.proxy_url = Some("mtproxy://proxy.invalid:443?secret=synthetic".into());
    let options = DownloadOptions {
        cdn: Some(&cdn),
        parallel: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output");
    assert!(matches!(
        backup.download_with(&source(MIB), &path, &options).await,
        Err(Error::Invalid(_))
    ));
    assert!(wire.requests.lock().unwrap().is_empty());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn opted_in_redirect_rejects_a_regular_route_without_publishing_the_prefix() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let redirect = File::CdnRedirect(t::upload::FileCdnRedirect {
        dc_id: 4,
        file_token: vec![1],
        encryption_key: vec![0; 32],
        encryption_iv: vec![0; 16],
        file_hashes: vec![],
    });
    wire.replies.lock().unwrap().extend([
        page(vec![1; CHUNK as usize]),
        Ok(redirect.to_bytes()),
        config(false),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output");
    let input = source(MIB);
    let options = DownloadOptions {
        cdn: Some(&Options::new(1)),
        parallel: None,
    };
    let download = backup.download_with(&input, &path, &options);
    fn assert_send<T: Send>(_: &T) {}
    assert_send(&download);
    assert!(matches!(download.await, Err(Error::Cdn)));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    let calls = wire.requests.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(GetFile::from_bytes(&calls[0].1[4..]).unwrap().cdn_supported);
    assert!(
        calls
            .iter()
            .all(|(dc, _)| *dc == session.home_dc_id().unwrap())
    );
}

#[tokio::test]
async fn origin_resume_keeps_the_trusted_prefix_up_to_a_page_boundary() {
    let n = CHUNK as u64;
    for (verified, expected) in [(0, 0), (n - 1, 0), (n, n), (n + 4096, n)] {
        let staged = tempfile::NamedTempFile::new().unwrap();
        let mut file = Staging::from_std(staged.reopen().unwrap());
        // Unverified CDN bytes past the verified offset must not survive.
        file.write_all(&vec![9; (verified + 100) as usize])
            .await
            .unwrap();
        assert_eq!(origin_resume(&mut file, verified).await.unwrap(), expected);
        file.write_all(b"origin").await.unwrap();
        file.flush().await.unwrap();
        let data = fs::read(staged.path()).unwrap();
        assert_eq!(data.len() as u64, expected + 6);
        assert!(data[..expected as usize].iter().all(|&b| b == 9));
        assert_eq!(&data[expected as usize..], b"origin");
    }
}

#[tokio::test]
async fn map_file_of_exactly_four_mib_is_accepted() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let point = t::InputWebFileGeoPointLocation {
        geo_point: e::InputGeoPoint::Empty,
        access_hash: 0,
        w: 320,
        h: 240,
        zoom: 15,
        scale: 2,
    };
    let max = 4 * MIB as i32;
    let web = |size| -> Reply {
        Ok(e::upload::WebFile::File(t::upload::WebFile {
            size,
            mime_type: "image/png".into(),
            file_type: e::storage::FileType::FilePng,
            mtime: 0,
            bytes: vec![1; CHUNK as usize],
        })
        .to_bytes())
    };
    wire.replies
        .lock()
        .unwrap()
        .extend([web(max), web(max), web(max + 1)]);
    assert_eq!(backup.map_chunk(4, &point, 0).await.unwrap().size, max);
    assert_eq!(
        backup
            .map_chunk(4, &point, max - CHUNK)
            .await
            .unwrap()
            .bytes
            .len(),
        CHUNK as usize
    );
    assert!(matches!(
        backup.map_chunk(4, &point, 0).await,
        Err(Error::Size)
    ));
}

#[tokio::test(start_paused = true)]
async fn transient_server_replies_retry_only_the_missing_chunk() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::default(),
        account: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("output");
    let length = CHUNK as usize;
    wire.replies.lock().unwrap().extend([
        page(vec![1; length]),
        rpc(500, "INTERNAL"),
        rpc(-503, "TIMEOUT"),
        page(vec![2]),
    ]);
    backup
        .download(&source(length as u64 + 1), &path)
        .await
        .unwrap();
    let data = fs::read(&path).unwrap();
    assert_eq!(data.len(), length + 1);
    assert!(data[..length].iter().all(|&v| v == 1));
    assert_eq!(data[length], 2);
    let requests = wire.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_ne!(requests[0], requests[1]);
    assert_eq!(requests[1], requests[2]);
    assert_eq!(requests[1], requests[3]);
}

#[tokio::test(start_paused = true)]
async fn server_retries_are_bounded_and_permanent_errors_stop_at_once() {
    let session = erase(Arc::new(MemorySession::default()));
    for (code, retries, count) in [(500, 0, 1), (-503, 1, 2), (400, 4, 1)] {
        let wire = Script::default();
        let backup = Backup {
            wire: &wire,
            session: &*session,
            retry: Retry {
                retries,
                ..Retry::default()
            },
            account: None,
        };
        let dir = tempfile::tempdir().unwrap();
        wire.replies
            .lock()
            .unwrap()
            .extend((0..count).map(|_| rpc(code, "FAILED")));
        let error = backup
            .download(&source(1), &dir.path().join("absent"))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Rpc { code: actual, .. } if actual == code));
        assert_eq!(wire.requests.lock().unwrap().len(), count);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

// Ports of 9.14.2's tests/test_video_thumb_source.py thumbnail choice.
fn video(thumbs: Vec<e::PhotoSize>) -> t::Document {
    t::Document {
        id: 1,
        access_hash: 2,
        file_reference: b"fixture".to_vec(),
        date: 1,
        mime_type: "video/mp4".into(),
        size: 10_000,
        thumbs: Some(thumbs),
        video_thumbs: None,
        dc_id: 3,
        attributes: vec![],
    }
}

fn sized(kind: &str, w: i32, h: i32) -> e::PhotoSize {
    t::PhotoSize {
        r#type: kind.into(),
        w,
        h,
        size: 1000,
    }
    .into()
}

fn stripped() -> e::PhotoSize {
    t::PhotoStrippedSize {
        r#type: "i".into(),
        bytes: b"not-a-real-thumb".to_vec(),
    }
    .into()
}

fn thumb_size(download: &Download) -> &str {
    let InputFileLocation::InputDocumentFileLocation(l) = &download.location else {
        panic!("not a document location");
    };
    &l.thumb_size
}

#[test]
fn a_picks_the_largest_usable_server_thumb() {
    let document = video(vec![
        stripped(),
        sized("s", 90, 90),
        sized("m", 320, 180),
        sized("x", 240, 240),
    ]);
    let download = Download::video_thumb(&document).unwrap();
    assert_eq!(thumb_size(&download), "m");
    assert_eq!(download.expected_bytes, Some(1000));
}

#[test]
fn a_is_unavailable_when_only_small_or_stripped_thumbs_exist() {
    assert!(Download::video_thumb(&video(vec![stripped(), sized("s", 90, 90)])).is_none());
    let mut none = video(vec![]);
    none.thumbs = None;
    assert!(Download::video_thumb(&none).is_none());
}

#[test]
fn a_downloads_a_progressive_document_thumb() {
    let document = video(vec![
        t::PhotoSizeProgressive {
            r#type: "x".into(),
            w: 320,
            h: 180,
            sizes: vec![800, 1400],
        }
        .into(),
    ]);
    let download = Download::video_thumb(&document).unwrap();
    let InputFileLocation::InputDocumentFileLocation(l) = &download.location else {
        panic!("not a document location");
    };
    assert_eq!((l.id, l.thumb_size.as_str()), (document.id, "x"));
    assert_eq!(download.expected_bytes, Some(1400));
    assert_eq!(download.dc, Some(document.dc_id));
}

// A thumbnail is best effort. One request, whatever retry budget the reader
// has: a failed read gives None at once and never waits for a retry.
#[tokio::test]
async fn read_small_makes_one_request_whatever_the_reader_retry() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    wire.replies
        .lock()
        .unwrap()
        .extend([rpc(500, "INTERNAL"), page(vec![7; 3])]);
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::default(),
        account: None,
    };
    assert_eq!(backup.read_small(&source(3)).await, None);
    assert_eq!(wire.requests.lock().unwrap().len(), 1);
}
