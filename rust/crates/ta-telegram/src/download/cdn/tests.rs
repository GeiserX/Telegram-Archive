use super::super::tests::{Script, rpc, source};
use super::*;
use crate::Retry;
use grammers_client::session::storages::{MemorySession, erase};
use std::{collections::VecDeque, sync::Arc};
use tl::{Deserializable, Identifiable, Serializable, types as t};

struct Fake {
    replies: VecDeque<Result<CdnFile>>,
    offsets: Vec<i64>,
}

impl Reader for Fake {
    async fn get(&mut self, request: GetCdnFile) -> Result<CdnFile> {
        assert_eq!(request.file_token, [1]);
        assert_eq!(request.limit, CHUNK);
        self.offsets.push(request.offset);
        self.replies.pop_front().unwrap()
    }
}

fn redirect(file_hashes: Vec<FileHash>) -> FileCdnRedirect {
    FileCdnRedirect {
        dc_id: 6,
        file_token: vec![1],
        encryption_key: vec![0; 32],
        encryption_iv: vec![0; 16],
        file_hashes,
    }
}

fn hash(offset: i64, bytes: &[u8]) -> FileHash {
    t::FileHash {
        offset,
        limit: bytes.len() as i32,
        hash: Sha256::digest(bytes).to_vec(),
    }
    .into()
}

fn encrypted(offset: u64, mut bytes: Vec<u8>) -> Result<CdnFile> {
    decrypt(&redirect(vec![]), offset, &mut bytes)?;
    Ok(CdnFile::File(t::upload::CdnFile { bytes }))
}

fn need() -> Result<CdnFile> {
    Ok(CdnFile::ReuploadNeeded(t::upload::CdnFileReuploadNeeded {
        request_token: vec![2],
    }))
}

#[test]
fn absolute_aes_counter_matches_independent_vector() {
    let mut r = redirect(vec![]);
    r.encryption_iv[12..].fill(0xff);
    let mut data = [0; 32];
    decrypt(&r, CHUNK as u64, &mut data).unwrap();
    assert_eq!(
        data,
        [
            0xbc, 0x33, 0x52, 0x50, 0x0f, 0xc0, 0xcb, 0xb9, 0xdb, 0x5b, 0x5f, 0x6b, 0x49, 0x1c,
            0x1b, 0xe8, 0x34, 0x73, 0xde, 0x6d, 0x0a, 0x6f, 0x49, 0xa8, 0x84, 0x79, 0xb5, 0xb5,
            0xf6, 0x55, 0x4e, 0x14
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn cdn_retries_same_offset_and_verifies_cross_page_ranges_from_origin() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::default(),
        account: None,
    };
    let n = CHUNK as usize;
    let bytes = vec![42; n + 13];
    let signed = redirect(vec![hash(0, &bytes[..32])]);
    wire.replies.lock().unwrap().extend([
        Ok(vec![hash(32, &bytes[32..n + 8])].to_bytes()),
        Ok(vec![hash((n + 8) as i64, &bytes[n + 8..])].to_bytes()),
    ]);
    let mut fake = Fake {
        replies: VecDeque::from([
            encrypted(0, bytes[..n].to_vec()),
            Err(Error::Disconnected),
            need(),
            encrypted(n as u64, bytes[n..].to_vec()),
        ]),
        offsets: vec![],
    };
    let staged = tempfile::NamedTempFile::new().unwrap();
    let mut file = Staging::from_std(staged.reopen().unwrap());
    let size = bytes.len() as u64;
    assert_eq!(
        backup
            .verified(4, signed, &mut fake, &source(size), &mut file, 0)
            .await
            .unwrap(),
        Fetched::Complete(size)
    );
    file.flush().await.unwrap();
    assert_eq!(std::fs::read(staged.path()).unwrap(), bytes);
    assert_eq!(fake.offsets, [0, n as i64, n as i64, n as i64]);
    let sent = wire.requests.lock().unwrap();
    assert!(sent.iter().all(|(dc, _)| *dc == 4));
    assert_eq!(
        &sent[0].1[..4],
        GetCdnFileHashes::CONSTRUCTOR_ID.to_le_bytes()
    );
    assert_eq!(
        &sent[1].1[..4],
        ReuploadCdnFile::CONSTRUCTOR_ID.to_le_bytes()
    );
}

#[tokio::test]
async fn corrupt_missing_overlapping_and_truncated_ranges_fail_closed() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    wire.replies
        .lock()
        .unwrap()
        .push_back(Ok(Vec::<FileHash>::new().to_bytes()));
    for hashes in [
        vec![hash(0, b"bad")],
        vec![hash(0, b"abc"), hash(2, b"c")],
        vec![hash(0, b"abcd")],
        vec![hash(1, b"bc")],
    ] {
        let mut fake = Fake {
            replies: VecDeque::from([encrypted(0, b"abc".to_vec())]),
            offsets: vec![],
        };
        let mut file = Staging::from_std(tempfile::tempfile().unwrap());
        assert!(matches!(
            backup
                .verified(4, redirect(hashes), &mut fake, &source(4), &mut file, 0)
                .await,
            Err(Error::Cdn | Error::Size)
        ));
        assert_eq!(file.metadata().await.unwrap().len(), 0);
    }
}

#[tokio::test]
async fn reupload_is_bounded_and_untrusted_eof_requires_origin_confirmation() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let mut file = Staging::from_std(tempfile::tempfile().unwrap());
    let mut input = source(3);
    input.expected_bytes = None;
    wire.replies.lock().unwrap().extend([
        Ok(Vec::<FileHash>::new().to_bytes()),
        Ok(vec![hash(3, b"x")].to_bytes()),
    ]);
    for replies in [
        VecDeque::from([need(), need()]),
        VecDeque::from([encrypted(0, b"abc".to_vec())]),
    ] {
        let mut fake = Fake {
            replies,
            offsets: vec![],
        };
        let r = redirect(vec![hash(0, b"abc")]);
        assert!(matches!(
            backup.verified(4, r, &mut fake, &input, &mut file, 0).await,
            Err(Error::Cdn)
        ));
    }
    // The EOF lookup must ask the origin about the verified end, not offset 0.
    let sent = wire.requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    let (dc, body) = &sent[1];
    assert_eq!(*dc, 4);
    assert_eq!(&body[..4], GetCdnFileHashes::CONSTRUCTOR_ID.to_le_bytes());
    let lookup = GetCdnFileHashes::from_bytes(&body[4..]).unwrap();
    assert_eq!((lookup.file_token, lookup.offset), (vec![1], 3));
}

fn rejected(name: &str) -> Error {
    Error::Rpc {
        code: 400,
        name: name.into(),
        value: None,
    }
}

#[tokio::test]
async fn revoked_cdn_token_hands_back_only_the_verified_prefix() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::default(),
        account: None,
    };
    let n = CHUNK as usize;
    let bytes: Vec<u8> = (0..n + 5).map(|i| i as u8).collect();
    // Split ranges verify the first page. One range across both pages
    // leaves it unverified, so nothing may be staged.
    for (hashes, verified) in [
        (vec![hash(0, &bytes[..n]), hash(n as i64, &bytes[n..])], n),
        (vec![hash(0, &bytes)], 0),
    ] {
        let staged = tempfile::NamedTempFile::new().unwrap();
        let mut file = Staging::from_std(staged.reopen().unwrap());
        let mut fake = Fake {
            replies: VecDeque::from([
                encrypted(0, bytes[..n].to_vec()),
                Err(rejected("FILE_TOKEN_INVALID")),
            ]),
            offsets: vec![],
        };
        let size = bytes.len() as u64;
        let result = backup
            .verified(4, redirect(hashes), &mut fake, &source(size), &mut file, 0)
            .await
            .unwrap();
        assert_eq!(result, Fetched::Origin(verified as u64));
        file.flush().await.unwrap();
        assert_eq!(std::fs::read(staged.path()).unwrap(), bytes[..verified]);
        // A rejected token is not retried on the CDN.
        assert_eq!(fake.offsets, [0, n as i64]);
    }
    assert!(wire.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejected_reupload_and_tail_lookup_return_to_the_origin() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    for name in ["FILE_TOKEN_INVALID", "REQUEST_TOKEN_INVALID"] {
        wire.replies.lock().unwrap().push_back(rpc(400, name));
        let mut fake = Fake {
            replies: VecDeque::from([need()]),
            offsets: vec![],
        };
        let mut file = Staging::from_std(tempfile::tempfile().unwrap());
        let r = redirect(vec![hash(0, b"abc")]);
        assert_eq!(
            backup
                .verified(4, r, &mut fake, &source(3), &mut file, 0)
                .await
                .unwrap(),
            Fetched::Origin(0)
        );
    }
    let mut input = source(3);
    input.expected_bytes = None;
    wire.replies
        .lock()
        .unwrap()
        .push_back(rpc(400, "FILE_TOKEN_INVALID"));
    let mut fake = Fake {
        replies: VecDeque::from([encrypted(0, b"abc".to_vec())]),
        offsets: vec![],
    };
    let mut file = Staging::from_std(tempfile::tempfile().unwrap());
    let r = redirect(vec![hash(0, b"abc")]);
    assert_eq!(
        backup
            .verified(4, r, &mut fake, &input, &mut file, 0)
            .await
            .unwrap(),
        Fetched::Origin(3)
    );
    let sent = wire.requests.lock().unwrap();
    let ids: Vec<_> = sent
        .iter()
        .map(|(dc, body)| (*dc, body[..4].to_vec()))
        .collect();
    let reupload = ReuploadCdnFile::CONSTRUCTOR_ID.to_le_bytes().to_vec();
    let lookup = GetCdnFileHashes::CONSTRUCTOR_ID.to_le_bytes().to_vec();
    assert_eq!(ids, [(4, reupload.clone()), (4, reupload), (4, lookup)]);
}

#[tokio::test]
async fn other_cdn_rpc_errors_stay_fatal() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let mut fake = Fake {
        replies: VecDeque::from([Err(rejected("FILE_ID_INVALID"))]),
        offsets: vec![],
    };
    let mut file = Staging::from_std(tempfile::tempfile().unwrap());
    let r = redirect(vec![hash(0, b"abc")]);
    assert!(matches!(
        backup.verified(4, r, &mut fake, &source(3), &mut file, 0).await,
        Err(Error::Rpc { name, .. }) if name == "FILE_ID_INVALID"
    ));
}

#[tokio::test]
async fn late_redirect_checks_a_range_crossing_the_origin_prefix() {
    let session = erase(Arc::new(MemorySession::default()));
    let wire = Script::default();
    let backup = Backup {
        wire: &wire,
        session: &*session,
        retry: Retry::ONCE,
        account: None,
    };
    let n = CHUNK as usize;
    let mut bytes = vec![42; n];
    bytes.extend_from_slice(b"tail");
    for corrupt in [false, true] {
        let staged = tempfile::NamedTempFile::new().unwrap();
        let mut file = Staging::from_std(staged.reopen().unwrap());
        file.write_all(&vec![if corrupt { 0 } else { 42 }; n])
            .await
            .unwrap();
        let mut fake = Fake {
            replies: VecDeque::from([encrypted(n as u64, b"tail".to_vec())]),
            offsets: vec![],
        };
        let r = redirect(vec![hash(0, &bytes)]);
        let size = bytes.len() as u64;
        let result = backup
            .verified(4, r, &mut fake, &source(size), &mut file, n as u64)
            .await;
        if corrupt {
            assert!(matches!(result, Err(Error::Cdn)));
        } else {
            assert_eq!(result.unwrap(), Fetched::Complete(size));
            file.flush().await.unwrap();
            assert_eq!(std::fs::read(staged.path()).unwrap(), bytes);
        }
        assert_eq!(fake.offsets, [n as i64]);
    }

    // With no advertised size, an empty first page and empty tail lookup
    // agree with a range ending at the redirect, but not one crossing it.
    let mut input = source(n as u64);
    input.expected_bytes = None;
    for end in [n, n + 1] {
        let mut file = Staging::from_std(tempfile::tempfile().unwrap());
        file.write_all(&bytes[..n]).await.unwrap();
        let mut fake = Fake {
            replies: VecDeque::from([encrypted(n as u64, vec![])]),
            offsets: vec![],
        };
        wire.replies
            .lock()
            .unwrap()
            .push_back(Ok(Vec::<FileHash>::new().to_bytes()));
        let r = redirect(vec![hash(0, &bytes[..end])]);
        let result = backup
            .verified(4, r, &mut fake, &input, &mut file, n as u64)
            .await;
        if end == n {
            assert_eq!(result.unwrap(), Fetched::Complete(n as u64));
        } else {
            assert!(matches!(result, Err(Error::Cdn)));
        }
    }
}
