#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
#[cfg(unix)]
use ta_media::migration::*;
use ta_media::{
    MediaKey, MediaRow, StorageAction, WriteOutcome,
    atomic::{compute_file_hash, write_new},
    download::*,
    extensions::*,
    headers::*,
    integrity::*,
    layout::*,
};
use tempfile::tempdir;

fn row(path: &str) -> MediaRow {
    MediaRow {
        key: MediaKey {
            account_id: 2,
            id: "synthetic".into(),
        },
        chat_id: 7,
        kind: "document".into(),
        file_name: Some(path.rsplit('/').next().unwrap().into()),
        file_path: Some(path.into()),
        file_size: None,
        content_hash: None,
        downloaded: true,
        skip_reason: None,
        width: None,
        height: None,
    }
}

fn put(root: &Path, name: &str, data: &[u8]) -> PathBuf {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    path
}

#[test]
fn portable_names_and_legacy_layout() {
    assert_eq!(sanitize_media_filename(r"../a\LPT³.jpg. "), "_LPT³.jpg");
    assert_eq!(sanitize_media_filename("bad?name:\n"), "bad_name__");
    assert_eq!(sanitize_media_filename(".."), "_");
    let name = build_media_filename("7", &format!("{}.pdf", "🍉".repeat(55)), DEFAULT_NAME_BYTES);
    assert_eq!(name, format!("7_{}.pdf", "🍉".repeat(24)));
    assert_eq!(
        fallback_media_filename(None, "video", None, Some(3)),
        "3_video.mp4"
    );
    assert_eq!(
        fallback_media_filename(Some("5"), "document", Some("image/jpeg"), None),
        "5.jpg"
    );
    assert_eq!(chat_folder_alternates("-7"), ["7", "-1000000000007"]);
    assert_eq!(chat_folder_alternates("-1000000000007"), ["7", "-7"]);
    let dir = tempdir().unwrap();
    let root = dir.path();
    assert!(resolve_stored_media_path(root, Path::new("7/../../file")).is_none());
    assert_eq!(
        resolve_stored_media_path(root, Path::new("7/../8/file")).unwrap(),
        root.join("8/file")
    );
    for invalid in ["A:doc.bin", "c:", "dir/Z:file", ".", "..", ""] {
        assert!(get_shared_file_path(root, invalid, None).is_none());
    }
    let flat = put(root, "x", b"flat");
    let shard = put(root, "ab/x", b"shard");
    assert_eq!(
        get_shared_file_path(root, "../x", Some("ab")),
        Some(shard.clone())
    );
    assert_eq!(resolve_shared_file_path(root, "x", Some("ff")), Some(flat));
    assert_eq!(resolve_shared_file_path(root, "x", None), Some(shard));
}

#[test]
fn atomic_write_discards_partial_and_preserves_concurrent_winner() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("result");
    assert!(
        write_new(&path, |file| {
            file.write_all(b"partial")?;
            Err(io::ErrorKind::Interrupted.into())
        })
        .is_err()
    );
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    let err = write_new(&path, |file| {
        file.write_all(b"loser")?;
        fs::write(&path, b"winner")
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(path).unwrap(), b"winner");
    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    let nested = dir.path().join("new/shard/file");
    write_new(&nested, |f| f.write_all(b"published")).unwrap();
    assert_eq!(fs::read(nested).unwrap(), b"published");
}

#[test]
fn invisible_root_and_unproven_absences_never_queue() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let options = CheckOptions {
        repair: true,
        chat_id: Some(7),
    };
    let report = check_media(root, [Err(())], options, |_| panic!(), |_, _| panic!()).unwrap();
    assert_eq!(report.media_root_not_visible, 1);
    assert_eq!(report.exit_code(true), 1);
    put(root, "7/file", b"abc");
    let mut placeholder = row("7/unused");
    placeholder.kind = "geo_live".into();
    let mut foreign = row("7/other");
    foreign.chat_id = 8;
    let mut absent = row("unused");
    absent.file_path = None;
    let rows = [
        row("7/file"),
        row("7/lost"),
        row("8/gone"),
        placeholder,
        foreign,
        absent,
    ];
    let dry = check_media(
        root,
        rows.clone().map(Ok::<_, ()>),
        CheckOptions {
            repair: false,
            ..options
        },
        |_| panic!(),
        |_, _| panic!(),
    )
    .unwrap();
    assert_eq!(
        (
            dry.checked,
            dry.present,
            dry.missing_files,
            dry.not_provable,
            dry.placeholders,
            dry.refetch
        ),
        (5, 1, 3, 2, 1, 1)
    );
    assert_eq!(dry.exit_code(false), 1);
    let repair = check_media(
        root,
        rows.map(Ok::<_, ()>),
        options,
        |_| panic!(),
        |key, action| {
            assert_eq!(key.account_id, 2);
            assert_eq!(action, StorageAction::RefetchKeepingPath);
            WriteOutcome::Failed
        },
    )
    .unwrap();
    assert_eq!(repair.refetch_failed, 1);
    assert_eq!(repair.exit_code(true), 1);
}

#[test]
fn pending_requires_hash_or_one_percent_and_respects_skips() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = put(root, "7/doc", &[4; 99]);
    let mut pending = row("7/doc");
    pending.downloaded = false;
    pending.file_size = Some(100);
    assert!(file_in_place(root, &pending));
    pending.file_size = Some(101);
    assert!(!file_in_place(root, &pending));
    pending.content_hash = Some(compute_file_hash(&path).unwrap());
    let report = check_media(
        root,
        [Ok::<_, ()>(pending.clone())],
        CheckOptions {
            repair: true,
            chat_id: None,
        },
        |_| panic!(),
        |_, action| {
            assert_eq!(action, StorageAction::MarkDownloaded);
            WriteOutcome::Changed
        },
    )
    .unwrap();
    assert_eq!(
        (report.checked, report.recoverable, report.recovered),
        (0, 1, 1)
    );
    pending.skip_reason = Some("filtered".into());
    assert!(!file_in_place(root, &pending));
    pending.skip_reason = None;
    fs::write(path, []).unwrap();
    assert!(!file_in_place(root, &pending));
}

#[test]
fn legacy_folder_match_requires_file_id_and_exact_size() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    put(root, "-7/short.jpg", b"one");
    let mut item = row("7/short.jpg");
    assert!(matches!(
        inspect_media_row(root, &item, |_| panic!()),
        Inspection::Missing { .. }
    ));
    let name = "111111111111_photo.jpg";
    item.file_name = Some(name.into());
    put(root, &format!("-7/{name}"), b"data");
    item.file_size = Some(6);
    assert!(matches!(
        inspect_media_row(root, &item, |_| panic!()),
        Inspection::Missing { .. }
    ));
    item.file_size = Some(4);
    let Inspection::Restorable(copy) = inspect_media_row(root, &item, |_| panic!()) else {
        panic!()
    };
    assert_eq!(
        restore_from_copy(root, &copy).unwrap(),
        RestoreOutcome::Restored
    );
    assert!(!copy.path.is_symlink());
    assert_eq!(fs::read(&copy.path).unwrap(), b"data");
}

#[test]
fn only_a_digest_can_select_a_later_shared_candidate() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let name = "111111111111_photo.jpg";
    let mut item = row(&format!("7/{name}"));
    item.file_size = Some(4);
    put(root, &format!("_shared/aa/{name}"), b"short");
    let later = put(root, &format!("_shared/{name}"), b"fake");
    let alternate = put(root, &format!("-7/{name}"), b"real");
    let source = |item: &MediaRow| {
        let Inspection::Restorable(copy) = inspect_media_row(root, item, |_| panic!()) else {
            panic!()
        };
        copy.source
    };
    assert_eq!(source(&item), alternate);
    item.content_hash = Some(compute_file_hash(&later).unwrap());
    assert_eq!(source(&item), later);
}

#[test]
fn concurrent_winner_is_present_without_claiming_a_restore() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = put(root, "9/version", b"saved");
    let mut item = row("7/item");
    item.content_hash = Some(compute_file_hash(&source).unwrap());
    let publish_winner = |_: &str| {
        put(root, "7/item", b"winner");
        vec![source.clone()]
    };
    assert_eq!(
        repair_media_row(root, &item, true, publish_winner, |_, _| panic!()),
        RepairOutcome::Present
    );
    let dest = root.join("7/item");
    assert_eq!(fs::read(&dest).unwrap(), b"winner");
    fs::remove_file(&dest).unwrap();
    let report = check_media(
        root,
        [Ok::<_, ()>(item)],
        CheckOptions {
            repair: true,
            chat_id: None,
        },
        publish_winner,
        |_, _| panic!(),
    )
    .unwrap();
    assert_eq!(
        (report.present, report.restored, report.restore_failed),
        (1, 0, 0)
    );
    assert_eq!(fs::read(dest).unwrap(), b"winner");
}

#[test]
fn concurrent_truncated_winner_queues_refetch_in_both_repair_paths() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = put(root, "9/version", b"saved");
    let mut item = row("7/movie.mp4");
    item.content_hash = Some(compute_file_hash(&source).unwrap());
    let mut bytes = b"\0\0\0\x08ftyp\0\0\0\0mdat".to_vec();
    bytes.resize(CUT_SHORT_GRAIN as usize, 0);
    let publish = |_: &str| {
        put(root, "7/movie.mp4", &bytes);
        vec![source.clone()]
    };
    let refetch = |_: &MediaKey, action| {
        assert_eq!(action, StorageAction::RefetchKeepingPath);
        WriteOutcome::Changed
    };
    assert_eq!(
        repair_media_row(root, &item, true, publish, refetch),
        RepairOutcome::Refetch
    );
    fs::remove_file(root.join("7/movie.mp4")).unwrap();
    let report = check_media(
        root,
        [Ok::<_, ()>(item)],
        CheckOptions {
            repair: true,
            chat_id: None,
        },
        publish,
        refetch,
    )
    .unwrap();
    assert_eq!(
        (
            report.truncated,
            report.refetch,
            report.present,
            report.restored
        ),
        (1, 1, 0, 0)
    );
    assert_eq!(fs::read(root.join("7/movie.mp4")).unwrap(), bytes);
}

#[test]
fn concurrent_photo_winner_only_supplies_dimensions_for_matching_content() {
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
        .encode(&[0; 18], 3, 2, image::ExtendedColorType::Rgb8)
        .unwrap();
    for matches in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let source = put(root, "9/version", if matches { &jpeg } else { b"saved" });
        let mut item = row("7/photo.jpg");
        item.kind = "photo".into();
        item.content_hash = Some(compute_file_hash(&source).unwrap());
        for retry in [false, true] {
            let report = check_media(
                root,
                [Ok::<_, ()>(item.clone())],
                CheckOptions {
                    repair: true,
                    chat_id: None,
                },
                |_| {
                    assert!(!retry);
                    put(root, "7/photo.jpg", &jpeg);
                    vec![source.clone()]
                },
                |_, action| {
                    assert!(matches);
                    assert_eq!(
                        action,
                        StorageAction::FillDimensions {
                            width: 3,
                            height: 2
                        }
                    );
                    WriteOutcome::Changed
                },
            )
            .unwrap();
            assert_eq!((report.present, report.restored), (1, 0));
            assert_eq!(report.dimensions_filled, usize::from(matches));
            assert_eq!(report.dimensions_unreadable, usize::from(!matches));
            assert_eq!(fs::read(root.join("7/photo.jpg")).unwrap(), jpeg);
        }
    }
}

#[test]
fn hash_twins_are_verified_distinct_bounded_and_do_not_replace_winners() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = put(root, "9/version", b"saved");
    put(root, "-7/item", b"wrong");
    let mut item = row("7/item");
    item.content_hash = Some(compute_file_hash(&source).unwrap());
    item.file_size = Some(1);
    let first = inspect_media_row(root, &item, |_| {
        let mut paths: Vec<_> = (0..20).map(|n| PathBuf::from(n.to_string())).collect();
        paths.push(source.clone());
        paths
    });
    assert!(matches!(first, Inspection::Missing { .. }));
    let Inspection::Restorable(copy) = inspect_media_row(root, &item, |hash| {
        assert_eq!(Some(hash), item.hash());
        vec!["-7/item".into(), "9/version".into()]
    }) else {
        panic!()
    };
    put(root, "7/item", b"winner");
    assert_eq!(
        restore_from_copy(root, &copy).unwrap(),
        RestoreOutcome::ConcurrentWinner
    );
    assert_eq!(fs::read(copy.path).unwrap(), b"winner");
}

#[cfg(unix)]
#[test]
fn broken_shared_link_restores_siblings_and_leaves_foreign_links_alone() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = put(root, "8/version", b"saved");
    fs::create_dir(root.join("7")).unwrap();
    for name in ["item", "other"] {
        symlink("../_shared/ab/old", root.join("7").join(name)).unwrap();
    }
    let mut item = row("7/item");
    item.content_hash = Some(compute_file_hash(&source).unwrap());
    let report = check_media(
        root,
        [Ok::<_, ()>(item)],
        CheckOptions {
            repair: true,
            chat_id: None,
        },
        |_| vec![source.clone()],
        |_, _| panic!(),
    )
    .unwrap();
    assert_eq!(
        (report.broken_links, report.restorable, report.restored),
        (1, 1, 1)
    );
    assert_eq!(
        fs::read_link(root.join("7/item")).unwrap(),
        Path::new("../_shared/ab/old")
    );
    assert_eq!(fs::read(root.join("7/other")).unwrap(), b"saved");
    symlink("../external", root.join("7/foreign")).unwrap();
    symlink("unmounted", root.join("_shared/managed")).unwrap();
    symlink("../_shared/managed", root.join("7/managed")).unwrap();
    for name in ["7/foreign", "7/managed"] {
        assert_eq!(
            inspect_media_row(root, &row(name), |_| panic!()),
            Inspection::Kept
        );
    }
}

#[cfg(unix)]
#[test]
fn shared_copy_becomes_a_relative_link_only_in_repair_mode() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = put(root, "_shared/ab/doc", b"data");
    let mut item = row("7/doc");
    item.content_hash = Some(compute_file_hash(&source).unwrap());
    let dry = check_media(
        root,
        [Ok::<_, ()>(item.clone())],
        CheckOptions::default(),
        |_| panic!(),
        |_, _| panic!(),
    )
    .unwrap();
    assert_eq!(dry.restorable, 1);
    assert!(!root.join("7").exists());
    assert_eq!(
        repair_media_row(root, &item, false, |_| panic!(), |_, _| panic!()),
        RepairOutcome::Restored
    );
    assert_eq!(
        fs::read_link(root.join("7/doc")).unwrap(),
        Path::new("../_shared/ab/doc")
    );
}

#[test]
fn box_walk_handles_largesize_zero_overrun_and_unknown_formats() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("movie.M4V");
    let probe = |data: &[u8]| {
        fs::write(&path, data).unwrap();
        iso_bmff_incomplete(&path)
    };
    assert_eq!(probe(b"garbage!"), None);
    for size in [0_u64, 1, 15] {
        let mut data = b"\0\0\0\x08ftyp\0\0\0\x01mdat".to_vec();
        data.extend(size.to_be_bytes());
        data.resize(CUT_SHORT_GRAIN as usize, 0);
        assert_eq!(probe(&data), None);
        assert_eq!(cut_short_state(&path), None);
    }
    assert_eq!(probe(b"\0\0\0\x04ftyp"), None);
    assert_eq!(probe(b"\0\0\0\x08ftyp\0\0\0\0moov"), Some(false));
    assert_eq!(probe(b"\0\0\0\x08ftyp\0\0\0\0mdat"), Some(true));
    assert_eq!(
        probe(b"\0\0\0\x08ftyp\0\0\0\x01moov\0\0\0\0\0\0\0\x10"),
        Some(false)
    );
    assert_eq!(probe(b"\0\0\0\x08ftyp\0\0\0\x01moov\xff"), Some(true));
    assert_eq!(probe(b"\0\0\0\x08ftyp\0\0\0\x08moov\0"), Some(true));
    assert_eq!(
        probe(b"\0\0\0\x08ftyp\0\0\0\x08moov\0\0\0\x01mdat\xff\xff\xff\xff\xff\xff\xff\xff"),
        Some(true)
    );
    assert_eq!(cut_short_state(&path), Some(CutShort::Suspicious));
}

#[test]
fn truncated_file_stays_on_disk_and_is_never_recovered_as_complete() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let data = b"\0\0\0\x08ftyp\0\0\0\x08moov\0\x04\0\0mdat";
    let path = put(root, "7/video.mp4", data);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(CUT_SHORT_GRAIN)
        .unwrap();
    put(root, "7/odd.mov", data);
    let mut item = row("7/video.mp4");
    item.content_hash = Some(compute_file_hash(&path).unwrap());
    assert!(!file_in_place(root, &item));
    let report = check_media(
        root,
        [Ok::<_, ()>(item), Ok(row("7/odd.mov"))],
        CheckOptions {
            repair: true,
            chat_id: None,
        },
        |_| panic!(),
        |_, action| {
            assert_eq!(action, StorageAction::RefetchKeepingPath);
            WriteOutcome::Changed
        },
    )
    .unwrap();
    assert_eq!(
        (
            report.truncated,
            report.suspicious,
            report.refetch,
            report.present
        ),
        (1, 1, 1, 0)
    );
    assert_eq!(path.metadata().unwrap().len(), CUT_SHORT_GRAIN);
}

#[test]
fn truncated_restore_retries_failed_refetch_on_present_file() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut bytes = b"\0\0\0\x08ftyp\0\0\0\0mdat".to_vec();
    bytes.resize(CUT_SHORT_GRAIN as usize, 0);
    let source = put(root, "-7/movie.mp4", &bytes);
    let mut item = row("7/movie.mp4");
    item.content_hash = Some(compute_file_hash(&source).unwrap());
    let repair = |result| {
        repair_media_row(
            root,
            &item,
            true,
            |_| panic!(),
            |_, action| {
                assert_eq!(action, StorageAction::RefetchKeepingPath);
                result
            },
        )
    };
    assert_eq!(repair(WriteOutcome::Failed), RepairOutcome::Kept);
    assert_eq!(fs::read(root.join("7/movie.mp4")).unwrap(), bytes);
    assert_eq!(
        repair_media_row(root, &item, false, |_| panic!(), |_, _| panic!()),
        RepairOutcome::Present
    );
    assert_eq!(repair(WriteOutcome::Changed), RepairOutcome::Refetch);
}

#[test]
fn photo_header_honors_exif_and_partial_dimensions() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
        .encode(&[0; 18], 3, 2, image::ExtendedColorType::Rgb8)
        .unwrap();
    let exif =
        b"\xff\xe1\0\x22Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    jpeg.splice(2..2, exif.iter().copied());
    let path = put(root, "7/photo", &jpeg);
    assert_eq!(image_header_size(&path), Some((2, 3)));
    let mut item = row("7/photo");
    item.kind = "photo".into();
    let mut partial = item.clone();
    partial.height = Some(9);
    let report = check_media(
        root,
        [Ok::<_, ()>(item.clone()), Ok(partial)],
        CheckOptions {
            repair: true,
            chat_id: None,
        },
        |_| panic!(),
        |_, action| {
            assert_eq!(
                action,
                StorageAction::FillDimensions {
                    width: 2,
                    height: 3
                }
            );
            WriteOutcome::Failed
        },
    )
    .unwrap();
    assert_eq!(
        (
            report.dimensions_missing,
            report.dimensions_fill_failed,
            report.exit_code(true)
        ),
        (1, 1, 1)
    );
    let success = check_media(
        root,
        [Ok::<_, ()>(item)],
        CheckOptions {
            repair: true,
            chat_id: None,
        },
        |_| panic!(),
        |_, _| WriteOutcome::Changed,
    )
    .unwrap();
    assert_eq!((success.dimensions_filled, success.exit_code(true)), (1, 0));
}

fn request(deduplicate: bool) -> Download<'static> {
    Download {
        account_id: 2,
        chat_id: 7,
        name: "doc.bin",
        declared: DeclaredSize::Document(6),
        deduplicate,
    }
}

fn store(root: &Path, dedup: bool, bytes: &[u8]) -> StoredFile {
    let result = store_download(
        root,
        request(dedup),
        |tmp| {
            fs::write(tmp, bytes)?;
            Ok(None)
        },
        |_, _| None,
    )
    .unwrap();
    let DownloadOutcome::Stored(file) = result else {
        panic!()
    };
    file
}

#[test]
fn direct_and_shared_staging_rejects_short_files_and_cleans_every_artifact() {
    for dedup in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let staging = root.join(if dedup { "_shared" } else { "7" });
        let mut req = request(dedup);
        req.declared = DeclaredSize::Photo {
            sizes: &[2, 6, 4],
            has_video: false,
        };
        let error = store_download(
            root,
            req,
            |tmp| {
                fs::write(tmp, b"short")?;
                assert!(!staging.join("doc.bin").exists());
                Ok(None)
            },
            |_, _| panic!(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            DownloadError::Short {
                actual: 5,
                declared: 6
            }
        ));
        assert_eq!(staging.read_dir().unwrap().count(), 0);
        assert!(
            store_download(
                root,
                request(dedup),
                |tmp| {
                    fs::write(tmp, b"partial")?;
                    Err(io::ErrorKind::Interrupted.into())
                },
                |_, _| panic!()
            )
            .is_err()
        );
        assert_eq!(staging.read_dir().unwrap().count(), 0);
        let missing = store_download(
            root,
            request(dedup),
            |tmp| {
                fs::write(tmp, b"abcdef")?;
                Ok(Some(tmp.with_extension("missing")))
            },
            |_, _| panic!(),
        );
        assert!(matches!(
            missing,
            Err(DownloadError::Io(io::ErrorKind::NotFound))
        ));
        assert_eq!(staging.read_dir().unwrap().count(), 0);
        let mut req = request(dedup);
        req.declared = DeclaredSize::Photo {
            sizes: &[8],
            has_video: true,
        };
        let result = store_download(
            root,
            req,
            |tmp| {
                fs::write(tmp, b"stale")?;
                let actual = tmp.with_extension("returned");
                fs::write(&actual, b"actual")?;
                Ok(Some(actual))
            },
            |_, _| None,
        )
        .unwrap();
        let DownloadOutcome::Stored(file) = result else {
            panic!()
        };
        assert_eq!(file.path, root.join("7/doc.bin"));
        assert_eq!(fs::read(file.path).unwrap(), b"actual");
        assert_eq!(staging.read_dir().unwrap().count(), 1);
        assert!(matches!(
            store_download(root, request(dedup), |_| panic!(), |_, _| panic!()).unwrap(),
            DownloadOutcome::Stored(StoredFile {
                publication: Publication::Existing,
                ..
            })
        ));
    }
}

#[test]
fn shorter_existing_bytes_must_be_an_exact_prefix_or_both_survive() {
    for dedup in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let original = put(root, "7/doc.bin", b"abc");
        let beside = store(root, dedup, b"xyz123");
        assert_eq!(beside.publication, Publication::KeptBeside);
        let hash = compute_file_hash(&beside.path).unwrap();
        assert_eq!(beside.path, root.join(format!("7/doc.{}.bin", &hash[..16])));
        assert_eq!(fs::read(&original).unwrap(), b"abc");
        assert_eq!(store(root, dedup, b"xyz123").path, beside.path);
        let extended = store(root, dedup, b"abcdef");
        assert_eq!(extended.publication, Publication::Extended);
        assert_eq!(fs::read(original).unwrap(), b"abcdef");
        assert_eq!(fs::read(beside.path).unwrap(), b"xyz123");
    }
}

#[test]
fn shared_basename_and_size_do_not_identify_a_download() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let original = store(root, true, b"abcdef");
    let mut other = request(true);
    other.account_id = 3;
    other.chat_id = 8;
    let result = store_download(
        root,
        other,
        |tmp| {
            fs::write(tmp, b"uvwxyz")?;
            Ok(None)
        },
        |account, digest| {
            assert_eq!(account, 3);
            assert_ne!(Some(digest), original.content_hash.as_deref());
            None
        },
    )
    .unwrap();
    let DownloadOutcome::Stored(file) = result else {
        panic!()
    };
    assert_eq!(file.path, root.join("8/doc.bin"));
    assert_ne!(file.shared, original.shared);
    assert_eq!(fs::read(&file.path).unwrap(), b"uvwxyz");
    assert_eq!(
        file.content_hash,
        Some(compute_file_hash(&file.path).unwrap())
    );
    assert_eq!(fs::read(original.path).unwrap(), b"abcdef");
}

#[test]
fn dedup_reuses_only_verified_same_account_downloads() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let shared = root.join("_shared");
    let original = put(root, "_shared/saved", b"abcdef");
    let digest = compute_file_hash(&original).unwrap();
    let mut twin = row("8/saved");
    twin.content_hash = Some(digest.clone());
    assert_eq!(deduplicate_shared_file(&shared, 1, &digest, &twin), None);
    twin.downloaded = false;
    assert_eq!(deduplicate_shared_file(&shared, 2, &digest, &twin), None);
    twin.downloaded = true;
    let result = store_download(
        root,
        request(true),
        |tmp| {
            fs::write(tmp, b"abcdef")?;
            Ok(None)
        },
        |account, hash| {
            assert_eq!(account, 2);
            assert_eq!(hash, digest);
            Some(twin.clone())
        },
    )
    .unwrap();
    let DownloadOutcome::Stored(file) = result else {
        panic!()
    };
    assert_eq!(file.publication, Publication::ReusedHash);
    assert_eq!(file.shared.as_ref(), Some(&original));
    assert_eq!(shared.read_dir().unwrap().count(), 1);
    assert_eq!(fs::read(file.path).unwrap(), b"abcdef");
    put(root, &format!("_shared/{}/saved", &digest[..2]), b"wrong");
    assert_eq!(
        deduplicate_shared_file(&shared, 2, &digest, &twin),
        Some(original.clone())
    );
    fs::write(original, b"stale").unwrap();
    assert_eq!(deduplicate_shared_file(&shared, 2, &digest, &twin), None);
}

// A reused blob is named as the caller names the media folder, as a new
// blob is, and not by its resolved path.
#[cfg(unix)]
#[test]
fn dedup_names_the_blob_below_a_linked_media_folder() {
    let dir = tempdir().unwrap();
    let real = dir.path().join("real");
    put(&real, "_shared/saved", b"abcdef");
    let root = dir.path().join("media");
    symlink(&real, &root).unwrap();
    let shared = root.join("_shared");
    let mut twin = row("8/saved");
    let digest = compute_file_hash(&shared.join("saved")).unwrap();
    twin.content_hash = Some(digest.clone());
    assert_eq!(
        deduplicate_shared_file(&shared, 2, &digest, &twin),
        Some(shared.join("saved"))
    );
}

#[cfg(unix)]
#[test]
fn dedup_refuses_an_external_hash_match_and_a_redirected_bucket() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let outside = put(root, "outside/file", b"abcdef");
    let shared = root.join("_shared");
    fs::create_dir(&shared).unwrap();
    symlink("../outside/file", shared.join("saved")).unwrap();
    let hash = compute_file_hash(&outside).unwrap();
    let mut twin = row("8/saved");
    twin.content_hash = Some(hash.clone());
    assert_eq!(deduplicate_shared_file(&shared, 2, &hash, &twin), None);
    symlink("../outside", shared.join(&hash[..2])).unwrap();
    assert!(
        store_download(
            root,
            request(true),
            |tmp| {
                fs::write(tmp, b"abcdef")?;
                Ok(None)
            },
            |_, _| None
        )
        .is_err()
    );
    assert!(!root.join("outside/doc.bin").exists());
}

#[cfg(unix)]
#[test]
fn dangling_and_short_downloads_heal_original_target_in_both_modes() {
    for dedup in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("7")).unwrap();
        let link = "../_shared/de/other";
        for name in ["doc.bin", "sibling"] {
            symlink(link, root.join("7").join(name)).unwrap();
        }
        let result = store(root, dedup, b"abcdef");
        assert_eq!(result.publication, Publication::RestoredTarget);
        assert_eq!(fs::read(root.join("7/sibling")).unwrap(), b"abcdef");
        fs::write(root.join("7/sibling"), b"ab").unwrap();
        let result = store(root, dedup, b"abcdef");
        assert_eq!(result.publication, Publication::Extended);
        assert_eq!(fs::read_link(result.path).unwrap(), Path::new(link));
        assert_eq!(fs::read(root.join("7/sibling")).unwrap(), b"abcdef");
    }
}

#[cfg(unix)]
#[test]
fn sharding_preserves_renamed_links_relative_links_and_partial_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let flat = put(root, "_shared/file", b"data");
    put(root, "_shared/unfinished.part", b"partial");
    put(root, "_shared/.hidden", b"hidden");
    put(root, "objects/item", b"external");
    fs::create_dir(root.join("7")).unwrap();
    symlink("../objects/item", root.join("_shared/pointer")).unwrap();
    for (name, target) in [
        ("alias", "file"),
        ("file", "file"),
        ("linked", "pointer"),
        ("123456789012_notes.relink", "file"),
        (
            "123456789012_notes.0123456789abcdef0123456789abcdef.relink",
            "file",
        ),
        (".tmpLIVE42.relink", "file"),
        (".tmpABC123.relink", "lost"),
        ("old.0123456789abcdef0123456789abcdef.relink", "lost"),
    ] {
        symlink(format!("../_shared/{target}"), root.join("7").join(name)).unwrap();
    }
    let report = migrate_shared_media(root);
    assert_eq!(report.migrated, 2);
    assert!(report.marker_written);
    assert!(!flat.exists());
    // Both staging conventions can also be legitimate archive names.
    put(root, "_shared/lost", b"recovered");
    for alias in [
        ".tmpABC123.relink",
        "old.0123456789abcdef0123456789abcdef.relink",
    ] {
        let link = root.join("7").join(alias);
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("../_shared/lost"));
        assert_eq!(fs::read(link).unwrap(), b"recovered");
    }
    for name in [
        "alias",
        "file",
        "123456789012_notes.relink",
        "123456789012_notes.0123456789abcdef0123456789abcdef.relink",
        ".tmpLIVE42.relink",
    ] {
        let link = root.join("7").join(name);
        assert_eq!(fs::read(&link).unwrap(), b"data");
        assert!(fs::read_link(&link).unwrap().is_relative());
    }
    assert_eq!(fs::read(root.join("7/linked")).unwrap(), b"external");
    assert!(root.join("_shared/unfinished.part").exists());
    assert!(root.join("_shared/.hidden").exists());
    assert!(migrate_shared_media(root).already_complete);
}

#[cfg(unix)]
#[test]
fn sharding_scans_contained_redirects_once_and_defers_unscannable_chats() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let flat = put(root, "_shared/file", b"data");
    fs::create_dir_all(root.join("objects/nested")).unwrap();
    symlink("objects/nested", root.join("7")).unwrap();
    symlink("7", root.join("8")).unwrap();
    symlink("../../_shared/file", root.join("7/doc")).unwrap();
    let outside = tempdir().unwrap();
    let notes = put(outside.path(), "notes", b"unrelated");
    symlink(&notes, root.join("notes")).unwrap();
    for target in [outside.path(), Path::new("unavailable")] {
        symlink(target, root.join("9")).unwrap();
        let report = migrate_shared_media(root);
        assert_eq!((report.deferred, report.marker_written), (1, false));
        assert!(flat.exists());
        fs::remove_file(root.join("9")).unwrap();
    }
    let report = migrate_shared_media(root);
    assert_eq!(
        (report.migrated, report.deferred, report.marker_written),
        (1, 0, true)
    );
    assert!(!flat.exists());
    assert_eq!(fs::read_link(root.join("notes")).unwrap(), notes);
    assert_eq!(fs::read(notes).unwrap(), b"unrelated");
    for alias in ["7/doc", "8/doc"] {
        assert_eq!(fs::read(root.join(alias)).unwrap(), b"data");
    }
}

#[cfg(unix)]
#[test]
fn redirected_bucket_preserves_relative_shard_links_and_relinks_its_aliases() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let object = put(root, "objects/file", b"data");
    let shared = root.join(SHARED);
    let bucket = shared.join("nested/bucket");
    fs::create_dir_all(&bucket).unwrap();
    let hash = compute_file_hash(&object).unwrap();
    symlink("nested/bucket", shared.join(&hash[..2])).unwrap();
    let flat = shared.join("pointer");
    symlink("../objects/file", &flat).unwrap();
    fs::create_dir(root.join("7")).unwrap();
    let chat = root.join("7/doc");
    symlink("../_shared/pointer", &chat).unwrap();
    let alias = bucket.join("alias");
    symlink("../../pointer", &alias).unwrap();
    let report = migrate_shared_media(root);
    assert_eq!(
        (report.migrated, report.deferred, report.marker_written),
        (1, 0, true)
    );
    assert!(!flat.is_symlink());
    let shard = bucket.join("pointer");
    assert_eq!(
        fs::read_link(&shard).unwrap(),
        Path::new("../../../objects/file")
    );
    for path in [&chat, &alias, &shard] {
        assert_eq!(path.canonicalize().unwrap(), object.canonicalize().unwrap());
        assert_eq!(fs::read(path).unwrap(), b"data");
    }
}

#[cfg(unix)]
#[test]
fn redirected_shard_cannot_adopt_a_link_back_to_the_flat_source() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let object = put(root, "objects/file", b"data");
    let shared = root.join(SHARED);
    let bucket = shared.join("nested/bucket");
    fs::create_dir_all(&bucket).unwrap();
    let hash = compute_file_hash(&object).unwrap();
    symlink("nested/bucket", shared.join(&hash[..2])).unwrap();
    symlink("../objects/file", shared.join("pointer")).unwrap();
    symlink("../../pointer", bucket.join("intermediate")).unwrap();
    fs::create_dir(root.join("7")).unwrap();
    let chat = root.join("7/doc");
    symlink("../_shared/pointer", &chat).unwrap();
    for target in ["../../pointer", "intermediate"] {
        let shard = bucket.join("pointer");
        symlink(target, &shard).unwrap();
        let report = migrate_shared_media(root);
        assert_eq!((report.deferred, report.marker_written), (1, false));
        assert_eq!(
            fs::read_link(&chat).unwrap(),
            Path::new("../_shared/pointer")
        );
        assert_eq!(fs::read(&chat).unwrap(), b"data");
        assert_eq!(fs::read(&shard).unwrap(), b"data");
        fs::remove_file(shard).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn sharding_defers_conflicts_and_adopts_equal_destination_on_retry() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let flat = put(root, "_shared/file", b"data");
    let hash = compute_file_hash(&flat).unwrap();
    let bucket = put(root, &format!("_shared/{}/file", &hash[..2]), b"other");
    fs::create_dir(root.join("7")).unwrap();
    symlink("../_shared/file", root.join("7/alias")).unwrap();
    symlink("absent", root.join("_shared/missing")).unwrap();
    let report = migrate_shared_media(root);
    assert_eq!(report.deferred, 2);
    assert!(!root.join("_shared/.sharded").exists());
    assert_eq!(fs::read(&flat).unwrap(), b"data");
    assert_eq!(fs::read(&bucket).unwrap(), b"other");
    fs::write(&bucket, b"data").unwrap();
    fs::remove_file(root.join("_shared/missing")).unwrap();
    let retry = migrate_shared_media(root);
    assert_eq!(
        (retry.adopted, retry.migrated, retry.marker_written),
        (1, 0, true)
    );
    assert!(!flat.exists());
    assert_eq!(fs::read(root.join("7/alias")).unwrap(), b"data");
}

#[test]
fn extension_repair_retries_failed_storage_and_preserves_account_and_relative_path() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let name = "7/a.jpg.3.1234";
    let old = put(root, name, b"photo");
    let mut item = row(name);
    item.file_name = Some("a.jpg".into());
    let first = repair_media_extensions(root, [Ok::<_, ()>(item.clone())], |key, action| {
        assert_eq!(key, &item.key);
        assert_eq!(action, StorageAction::Repoint("7/a.jpg".into()));
        WriteOutcome::Failed
    });
    assert_eq!(
        (first.deferred, first.repaired, first.marker_written),
        (1, 0, false)
    );
    assert!(!old.exists());
    assert_eq!(fs::read(root.join("7/a.jpg")).unwrap(), b"photo");
    let retry = repair_media_extensions(root, [Ok::<_, ()>(item)], |_, _| WriteOutcome::Changed);
    assert_eq!((retry.repaired, retry.marker_written), (1, true));
    assert!(repair_media_extensions(root, [Err(())], |_, _| panic!()).already_complete);
}

#[test]
fn extension_adoption_defers_wrong_digest_until_matching_retry() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let clean = put(root, "7/a.jpg", b"wrong");
    let expected = put(root, "9/photo", b"photo");
    let mut item = row("7/a.jpg.3.1234");
    item.file_name = Some("a.jpg".into());
    item.content_hash = Some(compute_file_hash(&expected).unwrap());
    let report = repair_media_extensions(root, [Ok::<_, ()>(item.clone())], |_, _| panic!());
    assert_eq!(
        (report.repaired, report.deferred, report.marker_written),
        (0, 1, false)
    );
    assert_eq!(fs::read(&clean).unwrap(), b"wrong");
    fs::write(clean, b"photo").unwrap();
    let retry = repair_media_extensions(root, [Ok::<_, ()>(item)], |_, action| {
        assert_eq!(action, StorageAction::Repoint("7/a.jpg".into()));
        WriteOutcome::Changed
    });
    assert_eq!((retry.repaired, retry.marker_written), (1, true));
}

#[cfg(unix)]
#[test]
fn orphan_sweep_does_not_override_a_known_link_digest_mismatch() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let clean = put(root, "_shared/aa/a.jpg", b"wrong");
    let expected = put(root, "9/photo", b"photo");
    let mut item = row("7/a.jpg");
    item.content_hash = Some(compute_file_hash(&expected).unwrap());
    let original = "../_shared/aa/a.jpg.3.1234";
    fs::create_dir(root.join("7")).unwrap();
    let link = root.join("7/a.jpg");
    symlink(original, &link).unwrap();
    let report = repair_media_extensions(root, [Ok::<_, ()>(item.clone())], |_, _| panic!());
    assert_eq!(
        (report.repaired, report.deferred, report.marker_written),
        (0, 1, false)
    );
    assert_eq!(fs::read_link(&link).unwrap(), Path::new(original));
    fs::write(clean, b"photo").unwrap();
    let retry = repair_media_extensions(root, [Ok::<_, ()>(item)], |_, _| panic!());
    assert_eq!((retry.repaired, retry.marker_written), (1, true));
    assert_eq!(fs::read(link).unwrap(), b"photo");
}

#[cfg(unix)]
#[test]
fn unavailable_shared_storage_still_allows_private_extension_repair() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    symlink("offline", root.join(SHARED)).unwrap();
    let old = put(root, "7/a.jpg.3.1234", b"photo");
    let ambiguous = put(root, "objects/a.jpg.3.1234", b"other");
    symlink("objects", root.join("8")).unwrap();
    let rows = ["7", "8", "_shared/ab"].map(|folder| {
        let mut item = row(&format!("{folder}/a.jpg.3.1234"));
        item.file_name = Some("a.jpg".into());
        Ok::<_, ()>(item)
    });
    let report = repair_media_extensions(root, rows, |_, action| {
        assert_eq!(action, StorageAction::Repoint("7/a.jpg".into()));
        WriteOutcome::Changed
    });
    assert_eq!(report.repaired, 1);
    assert!(report.deferred > 0);
    assert!(!report.marker_written);
    assert!(!old.exists());
    assert_eq!(fs::read(root.join("7/a.jpg")).unwrap(), b"photo");
    assert_eq!(fs::read(ambiguous).unwrap(), b"other");
    assert!(!root.join("offline").exists());
}

#[test]
fn extension_repair_preserves_distinct_content_and_legitimate_digits() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for name in ["f.3.123", "other.7.1234", "f.4.1234.part", "f.4.1234.5"] {
        assert!(!is_corrupt_basename(name, "f"));
    }
    let corrupt = put(root, "7/f.3.1234", b"old");
    let clean = put(root, "7/f", b"different");
    let mut item = row("7/f.3.1234");
    item.file_name = Some("f".into());
    let report = repair_media_extensions(root, [Ok::<_, ()>(item)], |_, _| panic!());
    assert_eq!(
        (report.repaired, report.deferred, report.marker_written),
        (0, 0, true)
    );
    assert_eq!(fs::read(corrupt).unwrap(), b"old");
    assert_eq!(fs::read(clean).unwrap(), b"different");
}

#[cfg(unix)]
#[test]
fn extension_orphan_sweep_waits_for_complete_input_and_heals_siblings_only_inside_shared() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    put(root, "_shared/aa/img.7.1234", b"photo");
    let foreign = put(root, "objects/pic.7.1234", b"outside");
    symlink("../objects", root.join("_shared/bb")).unwrap();
    for chat in ["7", "8"] {
        fs::create_dir(root.join(chat)).unwrap();
        symlink("../_shared/aa/img.7.1234", root.join(chat).join("img")).unwrap();
    }
    symlink("../_shared/bb/pic.7.1234", root.join("7/pic")).unwrap();
    symlink("../_shared/aa/img.7.1234", root.join("8/alias")).unwrap();
    let report = repair_media_extensions(root, [Err(())], |_, _| panic!());
    assert_eq!(
        (report.repaired, report.deferred, report.marker_written),
        (0, 1, false)
    );
    assert!(!root.join("_shared/aa/img").exists());
    let retry = repair_media_extensions(root, Vec::<Result<MediaRow, ()>>::new(), |_, _| panic!());
    assert_eq!(
        (retry.repaired, retry.deferred, retry.marker_written),
        (2, 0, true)
    );
    for chat in ["7", "8"] {
        let link = root.join(chat).join("img");
        assert_eq!(fs::read(&link).unwrap(), b"photo");
        assert_eq!(fs::read_link(link).unwrap(), Path::new("../_shared/aa/img"));
    }
    assert_eq!(fs::read(root.join("8/alias")).unwrap(), b"photo");
    assert!(foreign.exists());
    assert!(!root.join("objects/pic").exists());
}

fn overlapping_downloads(
    root: &Path,
    first: Download<'_>,
    other: Download<'_>,
    other_bytes: &[u8],
) -> [StoredFile; 2] {
    use std::{sync::mpsc, time::Duration};
    let (tx1, rx1) = mpsc::channel();
    let (tx2, rx2) = mpsc::channel();
    let run = |req, data: &[u8], tx: mpsc::Sender<()>, rx: mpsc::Receiver<()>| {
        store_download(
            root,
            req,
            |tmp| {
                fs::write(tmp, data)?;
                tx.send(()).map_err(io::Error::other)?;
                rx.recv_timeout(Duration::from_secs(10))
                    .map_err(io::Error::other)?;
                assert!(!root.join("_shared/doc.bin").exists());
                Ok(None)
            },
            |_, _| None,
        )
    };
    std::thread::scope(|scope| {
        let a = scope.spawn(|| run(first, b"abcdef", tx1, rx2));
        let b = run(other, other_bytes, tx2, rx1);
        [a.join().unwrap(), b].map(|result| {
            let DownloadOutcome::Stored(file) = result.unwrap() else {
                panic!()
            };
            file
        })
    })
}

#[test]
fn concurrent_ingest_publishes_one_blob_without_exposing_a_flat_name() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut other = request(true);
    other.chat_id = 8;
    let [a, b] = overlapping_downloads(root, request(true), other, b"abcdef");
    let hash = compute_file_hash(&a.path).unwrap();
    let expected = root.join("_shared").join(&hash[..2]).join("doc.bin");
    assert_eq!(a.shared.as_ref(), Some(&expected));
    assert_eq!(b.shared.as_ref(), Some(&expected));
    assert_eq!(
        root.join("_shared/doc.bin")
            .symlink_metadata()
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(fs::read(a.path).unwrap(), b"abcdef");
    assert_eq!(fs::read(b.path).unwrap(), b"abcdef");
    assert_eq!(root.join("_shared").read_dir().unwrap().count(), 1);
}

#[test]
fn concurrent_same_bucket_and_basename_preserve_both_digests() {
    let dir = tempdir().unwrap();
    let mut other = request(true);
    other.account_id = 3;
    other.chat_id = 8;
    // Both SHA-256 values start with be.
    let [a, b] = overlapping_downloads(dir.path(), request(true), other, b"000572");
    assert_ne!(a.shared, b.shared);
    for (file, expected, account, chat) in [(a, b"abcdef", 2, 7), (b, b"000572", 3, 8)] {
        let blob = file.shared.unwrap();
        assert_eq!(blob.parent().unwrap(), dir.path().join("_shared/be"));
        assert_eq!(fs::read(&file.path).unwrap(), expected);
        assert_eq!(fs::read(&blob).unwrap(), expected);
        assert_eq!(file.content_hash, Some(compute_file_hash(&blob).unwrap()));
        let mut item = row(&format!("{chat}/doc.bin"));
        item.key.account_id = account;
        item.chat_id = chat;
        item.content_hash = file.content_hash;
        assert_eq!(
            deduplicate_shared_file(
                &dir.path().join(SHARED),
                item.key.account_id,
                item.hash().unwrap(),
                &item
            ),
            Some(blob.clone())
        );
        fs::remove_file(&file.path).unwrap();
        let Inspection::Restorable(copy) = inspect_media_row(dir.path(), &item, |_| panic!())
        else {
            panic!()
        };
        assert_eq!(copy.source, blob);
    }
}

#[test]
fn recover_twice_suffixed_blob_from_the_recorded_chat_path() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let name = "x".repeat(239);
    let digest = compute_file_hash(&put(root, "expected", b"abcdef")).unwrap();
    let chat_name = kept_beside_name(&name, &digest).unwrap();
    let blob_name = kept_beside_name(&chat_name, &digest).unwrap();
    assert_ne!(chat_name, blob_name);
    let short = put(root, &format!("7/{name}"), b"xy");
    let occupied = put(root, &format!("_shared/be/{chat_name}"), b"000572");
    let DownloadOutcome::Stored(file) = store_download(
        root,
        Download {
            name: &name,
            ..request(true)
        },
        |tmp| {
            fs::write(tmp, b"abcdef")?;
            Ok(None)
        },
        |_, _| None,
    )
    .unwrap() else {
        panic!()
    };
    let blob = root.join(format!("_shared/be/{blob_name}"));
    assert_eq!(file.shared.as_ref(), Some(&blob));
    assert_eq!(file.path, root.join("7").join(&chat_name));
    fs::remove_file(file.path).unwrap();
    let mut item = row(&format!("7/{chat_name}"));
    item.file_name = Some(name);
    item.content_hash = Some(digest);
    let Inspection::Restorable(copy) = inspect_media_row(root, &item, |_| panic!()) else {
        panic!()
    };
    assert_eq!(copy.source, blob);
    assert_eq!(fs::read(short).unwrap(), b"xy");
    assert_eq!(fs::read(occupied).unwrap(), b"000572");
    fs::write(blob, b"000572").unwrap();
    assert!(matches!(
        inspect_media_row(root, &item, |_| Vec::new()),
        Inspection::Missing { .. }
    ));
}

#[test]
fn long_collision_names_fit_one_component_and_remain_recoverable() {
    let prefix = "0123456789abcdef";
    for len in [238, 239, 255] {
        let name = "x".repeat(len);
        assert_eq!(
            kept_beside_name(&name, prefix).unwrap(),
            format!("{}.{prefix}", "x".repeat(238))
        );
    }
    let long_extension = format!("a.{}", "x".repeat(253));
    let alternate = kept_beside_name(&long_extension, prefix).unwrap();
    assert!(alternate.len() <= 255 && alternate.ends_with(prefix));

    let dir = tempdir().unwrap();
    let root = dir.path();
    // The 234-byte stem budget splits the final multi-byte character.
    let stem = "x".repeat(233);
    let name = format!("{stem}🍉.bin");
    let primary = put(root, &format!("_shared/be/{name}"), b"000572");
    let result = store_download(
        root,
        Download {
            name: &name,
            ..request(true)
        },
        |tmp| {
            fs::write(tmp, b"abcdef")?;
            Ok(None)
        },
        |_, _| None,
    )
    .unwrap();
    let DownloadOutcome::Stored(file) = result else {
        panic!()
    };
    let digest = file.content_hash.unwrap();
    let alternate = root.join(format!("_shared/be/{stem}.{}.bin", &digest[..16]));
    assert_eq!(file.shared.as_ref(), Some(&alternate));
    assert_eq!(fs::read(primary).unwrap(), b"000572");
    assert_eq!(fs::read(&file.path).unwrap(), b"abcdef");
    fs::remove_file(file.path).unwrap();
    let mut item = row(&format!("7/{name}"));
    item.content_hash = Some(digest);
    let Inspection::Restorable(copy) = inspect_media_row(root, &item, |_| panic!()) else {
        panic!()
    };
    assert_eq!(copy.source, alternate);
}

#[test]
fn concurrent_prefix_repairs_keep_both_outputs_or_accept_identical_winner() {
    for other in [b"abcdef", b"ab1234"] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let old = put(root, "7/doc.bin", b"ab");
        let [a, b] = overlapping_downloads(root, request(false), request(false), other);
        assert!(a.path == old || b.path == old);
        assert_eq!(a.path == b.path, other == b"abcdef");
        assert_eq!(fs::read(a.path).unwrap(), b"abcdef");
        assert_eq!(fs::read(b.path).unwrap(), other);
    }
}

#[test]
fn a_racing_file_with_different_bytes_never_becomes_a_successful_download() {
    for dedup in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let result = store_download(
            root,
            request(dedup),
            |tmp| {
                fs::write(tmp, b"abcdef")?;
                put(root, "7/doc.bin", b"different");
                Ok(None)
            },
            |_, _| None,
        );
        assert!(matches!(
            result,
            Err(DownloadError::Io(io::ErrorKind::AlreadyExists))
        ));
        assert_eq!(fs::read(root.join("7/doc.bin")).unwrap(), b"different");
    }
}

#[test]
fn report_matches_count_only_terminal_contract() {
    let report = Report {
        checked: 3,
        present: 1,
        truncated: 1,
        suspicious: 1,
        ..Default::default()
    };
    let dry = format_media_check(&report, false);
    assert_eq!(dry[1], "  Rows checked:              3");
    assert_eq!(dry.len(), 9);
    assert!(dry[7].starts_with("  Cut short:                 1"));
    assert!(dry[8].starts_with("  Possibly damaged:          1"));
    assert_eq!(report.exit_code(false), 1);
    assert_eq!(report.exit_code(true), 0);
}

#[test]
fn short_shared_name_is_untouched_and_chat_winner_must_match_download() {
    for winner in [b"abcdef", b"123456"] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        put(root, "_shared/doc.bin", b"ab");
        let result = store_download(
            root,
            request(true),
            |tmp| {
                fs::write(tmp, b"abcdef")?;
                put(root, "7/doc.bin", winner);
                Ok(None)
            },
            |_, _| None,
        );
        if winner == b"abcdef" {
            let DownloadOutcome::Stored(file) = result.unwrap() else {
                panic!()
            };
            assert_eq!(
                file.content_hash,
                Some(compute_file_hash(&file.path).unwrap())
            );
        } else {
            assert!(matches!(
                result,
                Err(DownloadError::Io(io::ErrorKind::AlreadyExists))
            ));
        }
        assert_eq!(fs::read(root.join("7/doc.bin")).unwrap(), winner);
        assert_eq!(fs::read(root.join("_shared/doc.bin")).unwrap(), b"ab");
    }
}

#[cfg(unix)]
#[test]
fn dangling_shared_name_only_protects_a_chat_referencing_it() {
    for name in ["_shared/doc.bin", "_shared/be/doc.bin"] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let unrelated = root.join(name);
        fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        symlink("offline", &unrelated).unwrap();
        fs::create_dir(root.join("7")).unwrap();
        let chat = root.join("7/doc.bin");
        symlink(Path::new("..").join(name), &chat).unwrap();
        assert_eq!(
            store_download(root, request(true), |_| panic!(), |_, _| panic!()).unwrap(),
            DownloadOutcome::Kept
        );
        fs::remove_file(&chat).unwrap();
        let file = store(root, true, b"abcdef");
        let digest = file.content_hash.unwrap();
        let expected = if name == "_shared/doc.bin" {
            "doc.bin".to_owned()
        } else {
            format!("doc.{}.bin", &digest[..16])
        };
        assert_eq!(file.shared.unwrap(), root.join("_shared/be").join(expected));
        assert_eq!(fs::read(chat).unwrap(), b"abcdef");
        assert_eq!(fs::read_link(unrelated).unwrap(), Path::new("offline"));
    }
}

#[cfg(unix)]
#[test]
fn externally_managed_short_files_are_neither_accepted_nor_replaced() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let object = put(root, "objects/doc", b"ab");
    fs::create_dir(root.join("_shared")).unwrap();
    let link = root.join("_shared/doc.bin");
    symlink("../objects/doc", &link).unwrap();
    let fresh = store(root, true, b"abcdef");
    assert_eq!(fs::read(&fresh.path).unwrap(), b"abcdef");
    assert_eq!(fs::read(&object).unwrap(), b"ab");
    fs::remove_file(&fresh.path).unwrap();
    let download = || store_download(root, request(true), |_| panic!(), |_, _| panic!()).unwrap();
    symlink("../_shared/doc.bin", root.join("7/doc.bin")).unwrap();
    assert_eq!(download(), DownloadOutcome::Kept);
    assert!(link.is_symlink());
    assert_eq!(fs::read(&object).unwrap(), b"ab");
    fs::write(object, b"abcdef").unwrap();
    assert!(matches!(
        download(),
        DownloadOutcome::Stored(StoredFile { size: 6, .. })
    ));
}

#[test]
fn healed_private_file_survives_conflicting_shard() {
    for conflict in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let original = put(root, "7/doc.bin", b"ab");
        let digest = compute_file_hash(&put(root, "complete", b"abcdef")).unwrap();
        let name = format!("_shared/{}/doc.bin", &digest[..2]);
        if conflict {
            put(root, &name, b"other!");
        }
        let file = store(root, true, b"abcdef");
        assert_eq!(file.publication, Publication::Extended);
        assert_eq!(file.path, original);
        assert_eq!(file.content_hash, Some(digest));
        assert_eq!(fs::read(file.path).unwrap(), b"abcdef");
        assert_eq!(file.shared, (!conflict).then(|| root.join(&name)));
        assert_eq!(
            fs::read(root.join(name)).unwrap(),
            if conflict { b"other!" } else { b"abcdef" }
        );
    }
}

#[cfg(unix)]
#[test]
fn conflicting_shard_does_not_block_original_target_repair() {
    for conflict in [b"xy".as_slice(), b"123456"] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let original = put(root, "_shared/de/old", b"ab");
        let digest = compute_file_hash(&put(root, "complete", b"abcdef")).unwrap();
        let other = put(root, &format!("_shared/{}/doc.bin", &digest[..2]), conflict);
        fs::create_dir(root.join("7")).unwrap();
        symlink("../_shared/de/old", root.join("7/doc.bin")).unwrap();
        let file = store(root, true, b"abcdef");
        assert_eq!(file.publication, Publication::Extended);
        assert_eq!(file.shared.unwrap(), original.canonicalize().unwrap());
        assert_eq!(fs::read(file.path).unwrap(), b"abcdef");
        assert_eq!(fs::read(other).unwrap(), conflict);
    }
}

#[cfg(unix)]
#[test]
fn migration_relinks_flat_dependencies_and_defers_the_chain_on_conflict() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let source = put(root, "_shared/blob", b"data");
    let hash = compute_file_hash(&source).unwrap();
    let bucket = put(root, &format!("_shared/{}/blob", &hash[..2]), b"other");
    symlink("blob", root.join("_shared/alias")).unwrap();
    symlink(root.join("_shared/alias"), root.join("_shared/second")).unwrap();
    fs::create_dir(root.join("7")).unwrap();
    let chat = root.join("7/doc");
    symlink("../_shared/second", &chat).unwrap();
    let report = migrate_shared_media(root);
    assert_eq!(report.deferred, 3);
    assert!(!report.marker_written);
    assert_eq!(fs::read(&chat).unwrap(), b"data");
    fs::remove_file(bucket).unwrap();
    let report = migrate_shared_media(root);
    assert_eq!(
        (report.migrated, report.deferred, report.marker_written),
        (3, 0, true)
    );
    assert!(!source.exists());
    assert!(!root.join("_shared/alias").is_symlink());
    assert_eq!(fs::read(chat).unwrap(), b"data");
}

#[cfg(unix)]
#[test]
fn restoration_checks_flat_after_invalid_shard_and_probes_the_restored_header() {
    for truncated in [false, true] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut bytes = b"\0\0\0\x08ftyp\0\0\0\0mdat".to_vec();
        if !truncated {
            bytes[12..].copy_from_slice(b"moov");
        }
        bytes.resize(CUT_SHORT_GRAIN as usize, 0);
        let flat = put(root, "_shared/movie.mp4", &bytes);
        let hash = compute_file_hash(&flat).unwrap();
        let shard = put(root, &format!("_shared/{}/movie.mp4", &hash[..2]), b"wrong");
        let mut item = row("7/movie.mp4");
        item.content_hash = Some(hash);
        let report = check_media(
            root,
            [Ok::<_, ()>(item.clone())],
            CheckOptions {
                repair: true,
                chat_id: None,
            },
            |_| panic!(),
            |_, action| {
                assert!(truncated);
                assert_eq!(action, StorageAction::RefetchKeepingPath);
                WriteOutcome::Changed
            },
        )
        .unwrap();
        assert_eq!(report.restored, 1);
        assert_eq!(
            (report.truncated, report.refetch),
            (usize::from(truncated), usize::from(truncated))
        );
        assert_eq!(fs::read(root.join("7/movie.mp4")).unwrap(), bytes);
        fs::remove_file(root.join("7/movie.mp4")).unwrap();
        fs::write(&shard, &bytes).unwrap();
        let Inspection::Restorable(copy) = inspect_media_row(root, &item, |_| panic!()) else {
            panic!()
        };
        assert_eq!(copy.source, shard);
        let outcome = repair_media_row(
            root,
            &item,
            true,
            |_| panic!(),
            |_, action| {
                assert!(truncated);
                assert_eq!(action, StorageAction::RefetchKeepingPath);
                WriteOutcome::Changed
            },
        );
        assert_eq!(
            outcome,
            if truncated {
                RepairOutcome::Refetch
            } else {
                RepairOutcome::Restored
            }
        );
    }
}

#[cfg(unix)]
mod overlapping_links {

    use std::{fs, os::unix::fs::symlink, path::Path};
    use ta_media::{
        MediaKey, MediaRow, StorageAction, WriteOutcome,
        atomic::compute_file_hash,
        extensions::{ExtensionReport, REPAIR_MARKER, repair_media_extensions},
    };
    use tempfile::{TempDir, tempdir};

    const ORIGINAL: &str = "../_shared/aa/photo.jpg.7.1234";
    const CLEAN: &str = "../_shared/aa/photo.jpg";

    fn archive() -> TempDir {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("_shared/aa")).unwrap();
        fs::create_dir(root.join("7")).unwrap();
        symlink("7", root.join("alias")).unwrap();
        fs::write(root.join("7").join(ORIGINAL), b"photo").unwrap();
        symlink(ORIGINAL, root.join("7/photo.jpg")).unwrap();
        fs::write(root.join("other"), b"different").unwrap();
        dir
    }

    fn row(account_id: i64, path: &Path, hash: Option<String>) -> MediaRow {
        MediaRow {
            key: MediaKey {
                account_id,
                id: "synthetic".into(),
            },
            chat_id: 7,
            kind: "photo".into(),
            file_name: Some("photo.jpg".into()),
            file_path: Some(path.to_owned()),
            file_size: None,
            content_hash: hash,
            downloaded: true,
            skip_reason: None,
            width: None,
            height: None,
        }
    }

    fn repair(
        root: &Path,
        rows: impl IntoIterator<Item = Result<MediaRow, ()>>,
    ) -> ExtensionReport {
        repair_media_extensions(root, rows, |_, _| panic!("a link needs no database update"))
    }

    fn assert_deferred(root: &Path, report: ExtensionReport) {
        assert_eq!(
            (report.repaired, report.deferred, report.marker_written),
            (0, 1, false)
        );
        assert!(!root.join("_shared").join(REPAIR_MARKER).exists());
        assert_eq!(
            fs::read_link(root.join("7/photo.jpg")).unwrap(),
            Path::new(ORIGINAL)
        );
        assert!(!root.join("7").join(CLEAN).exists());
    }

    #[test]
    fn all_accounts_and_parent_aliases_constrain_one_link_in_either_order() {
        let dir = archive();
        let root = dir.path();
        let correct = compute_file_hash(&root.join("7/photo.jpg")).unwrap();
        let wrong = compute_file_hash(&root.join("other")).unwrap();
        let mut known = row(2, &root.join("alias/photo.jpg"), Some(wrong));
        for first in [None, Some(correct.clone())] {
            let other = row(1, Path::new("7/photo.jpg"), first);
            assert_deferred(root, repair(root, [Ok(other.clone()), Ok(known.clone())]));
            assert_deferred(root, repair(root, [Ok(known.clone()), Ok(other)]));
        }

        // The row supplying the digest need not supply a clean basename.
        known.file_name = None;
        let hashless = row(1, Path::new("7/photo.jpg"), None);
        assert_deferred(
            root,
            repair(root, [Ok(hashless.clone()), Ok(known.clone())]),
        );
        known.content_hash = Some(correct.clone());
        let same = row(3, Path::new("7/photo.jpg"), Some(correct));
        let retry = repair(root, [Ok(hashless), Ok(known), Ok(same)]);
        assert_eq!(
            (retry.repaired, retry.deferred, retry.marker_written),
            (1, 0, true)
        );
        assert_eq!(
            fs::read_link(root.join("7/photo.jpg")).unwrap(),
            Path::new(CLEAN)
        );
    }

    #[test]
    fn partial_scan_leaves_pending_and_unseen_links_untouched_until_complete_retry() {
        let dir = archive();
        let root = dir.path();
        let orphan = root.join("7/orphan");
        fs::write(root.join("_shared/aa/orphan.7.1234"), b"orphan").unwrap();
        symlink("../_shared/aa/orphan.7.1234", &orphan).unwrap();
        let pending = row(1, Path::new("7/photo.jpg"), None);
        assert_deferred(root, repair(root, [Err(())]));
        assert_deferred(root, repair(root, [Ok(pending.clone()), Err(())]));
        assert!(!root.join("_shared/aa/orphan").exists());
        assert_eq!(
            fs::read_link(&orphan).unwrap(),
            Path::new("../_shared/aa/orphan.7.1234")
        );

        let wrong = compute_file_hash(&root.join("other")).unwrap();
        let mut unread = row(2, Path::new("7/photo.jpg"), Some(wrong));
        let retry = repair(root, [Ok(pending.clone()), Ok(unread.clone())]);
        assert_eq!(
            (retry.repaired, retry.deferred, retry.marker_written),
            (1, 1, false)
        );
        assert_eq!(
            fs::read_link(orphan).unwrap(),
            Path::new("../_shared/aa/orphan")
        );
        assert_deferred(
            root,
            repair(root, [Ok(pending.clone()), Ok(unread.clone())]),
        );

        unread.content_hash = Some(compute_file_hash(&root.join("7/photo.jpg")).unwrap());
        let fixed = repair(root, [Ok(pending), Ok(unread)]);
        assert_eq!((fixed.repaired, fixed.marker_written), (1, true));
    }

    #[test]
    fn migrated_shard_alias_must_resolve_to_verified_archive_bytes() {
        let dir = archive();
        let root = dir.path();
        let path = root.join("7/photo.jpg");
        let expected = compute_file_hash(&path).unwrap();
        let item = row(1, Path::new("7/photo.jpg"), Some(expected));
        let clean = root.join("7").join(CLEAN);
        fs::remove_file(&path).unwrap();
        symlink(CLEAN, &path).unwrap();
        let outside = tempdir().unwrap();
        let external = outside.path().join("copy");
        fs::write(&external, b"photo").unwrap();
        symlink(&external, &clean).unwrap();
        assert_eq!(repair(root, [Ok(item.clone())]).deferred, 1);
        fs::remove_file(&clean).unwrap();
        symlink("../../bytes", &clean).unwrap();
        assert_eq!(repair(root, [Ok(item.clone())]).deferred, 1);
        fs::write(root.join("bytes"), b"other").unwrap();
        assert_eq!(repair(root, [Ok(item.clone())]).deferred, 1);
        fs::write(root.join("bytes"), b"photo").unwrap();
        assert!(repair(root, [Ok(item)]).marker_written);
        assert!(clean.is_symlink());
    }

    #[test]
    fn unrelated_rows_do_not_block_repairs_but_unknown_parents_do() {
        let dir = archive();
        let root = dir.path();
        let outside = tempdir().unwrap();
        let external = outside.path().join("photo.jpg");
        symlink("unchanged", &external).unwrap();
        let mut other = row(2, &external, None);
        other.file_name = None;
        symlink("missing", root.join("broken")).unwrap();
        let unknown = row(3, Path::new("broken/photo.jpg"), None);
        let pending = repair(root, [Ok(other.clone()), Ok(unknown)]);
        assert_eq!(
            (pending.deferred, pending.repaired, pending.marker_written),
            (1, 0, false)
        );
        let report = repair(root, [Ok(other)]);
        assert_eq!(
            (report.deferred, report.repaired, report.marker_written),
            (0, 1, true)
        );
        assert_eq!(fs::read_link(external).unwrap(), Path::new("unchanged"));
    }

    #[test]
    fn clean_name_after_an_interrupted_swap_still_requires_matching_bytes() {
        let dir = archive();
        let root = dir.path();
        let link = root.join("7/photo.jpg");
        let expected = compute_file_hash(&link).unwrap();
        let item = row(1, Path::new("7/photo.jpg"), Some(expected));
        let clean = root.join("7").join(CLEAN);
        fs::write(&clean, b"different").unwrap();
        fs::remove_file(&link).unwrap();
        symlink(CLEAN, &link).unwrap();
        let retry = repair(root, [Ok(item.clone())]);
        assert_eq!(
            (retry.repaired, retry.deferred, retry.marker_written),
            (0, 1, false)
        );
        assert!(!root.join("_shared").join(REPAIR_MARKER).exists());
        assert_eq!(fs::read(link).unwrap(), b"different");
        fs::write(clean, b"photo").unwrap();
        assert!(repair(root, [Ok(item)]).marker_written);
    }

    #[test]
    fn file_repoint_uses_the_current_row_while_nested_links_wait_for_the_scan() {
        let dir = archive();
        let root = dir.path();
        fs::create_dir(root.join("7/nested")).unwrap();
        let nested = root.join("7/nested/photo.jpg");
        fs::remove_file(root.join("7/photo.jpg")).unwrap();
        symlink("../../_shared/aa/photo.jpg.7.1234", &nested).unwrap();
        fs::write(root.join("7/private.3.1234"), b"private").unwrap();
        let mut private = row(1, Path::new("7/private.3.1234"), None);
        private.file_name = Some("private".into());
        let link = row(2, Path::new("7/nested/photo.jpg"), None);
        let current = std::cell::Cell::new(0);
        let rows = [private, link].into_iter().map(|item| {
            current.set(item.key.account_id);
            Ok::<_, ()>(item)
        });
        let report = repair_media_extensions(root, rows, |key, action| {
            assert_eq!(key.account_id, current.get());
            assert_eq!(action, StorageAction::Repoint("7/private".into()));
            WriteOutcome::Changed
        });
        assert_eq!((report.repaired, report.marker_written), (2, true));
        assert_eq!(
            fs::read_link(nested).unwrap(),
            Path::new("../../_shared/aa/photo.jpg")
        );
    }
}

// 9.14.2 downloads through a media folder or a chat folder that is a link:
// os.makedirs and the write follow it (telegram_backup.py:5401-5406), and
// only links into _shared are confined (message_utils.py:330-338, 418-421).
#[cfg(unix)]
#[test]
fn a_linked_media_or_chat_folder_takes_the_download() {
    for (linked_root, dedup) in [(true, false), (true, true), (false, false), (false, true)] {
        let dir = tempdir().unwrap();
        let disk = dir.path().join("disk");
        fs::create_dir(&disk).unwrap();
        let root = dir.path().join("media");
        if linked_root {
            symlink(&disk, &root).unwrap();
        } else {
            fs::create_dir(&root).unwrap();
            symlink(&disk, root.join("7")).unwrap();
        }
        let file = store(&root, dedup, b"abcdef");
        let case = format!("linked root {linked_root}, dedup {dedup}");
        assert_eq!(file.path, root.join("7").join("doc.bin"), "{case}");
        assert_eq!(
            fs::read(root.join("7/doc.bin")).unwrap(),
            b"abcdef",
            "{case}"
        );
        // A second download of the same file finds it in place.
        assert!(
            matches!(
                store_download(
                    &root,
                    request(dedup),
                    |_| panic!("downloaded twice: {case}"),
                    |_, _| None
                ),
                Ok(DownloadOutcome::Stored(StoredFile {
                    publication: Publication::Existing,
                    ..
                }))
            ),
            "{case}"
        );
    }
}

// 9.14.2's repair restores into the row's chat folder wherever that folder
// links (media_integrity.py:391-413: os.makedirs and a link or a copy, with
// no check on the folder). Only links into _shared are confined.
#[cfg(unix)]
#[test]
fn repair_restores_into_a_chat_folder_linked_to_another_disk() {
    for from_shared in [true, false] {
        let dir = tempdir().unwrap();
        let root = dir.path().join("media");
        let disk = dir.path().join("disk");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&disk).unwrap();
        symlink(&disk, root.join("7")).unwrap();
        let mut item = row("7/doc.bin");
        item.file_size = Some(6);
        let source = if from_shared {
            let blob = put(&root, "_shared/aa/doc.bin", b"abcdef");
            item.content_hash = Some(compute_file_hash(&blob).unwrap());
            blob
        } else {
            let copy = put(&root, "-7/doc.bin", b"abcdef");
            item.content_hash = Some(compute_file_hash(&copy).unwrap());
            copy
        };
        let Inspection::Restorable(copy) = inspect_media_row(&root, &item, |_| panic!()) else {
            panic!("not restorable, from _shared {from_shared}")
        };
        assert_eq!(copy.source, source);
        assert_eq!(
            restore_from_copy(&root, &copy).unwrap(),
            RestoreOutcome::Restored,
            "from _shared {from_shared}"
        );
        assert_eq!(fs::read(root.join("7/doc.bin")).unwrap(), b"abcdef");
        assert_eq!(fs::read(disk.join("doc.bin")).unwrap(), b"abcdef");
        assert_eq!(root.join("7/doc.bin").is_symlink(), from_shared);
    }
}

// A row that names a folder outside the media folder is never written, even
// with a copy at hand.
#[test]
fn repair_never_restores_outside_the_media_folder() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("media");
    fs::create_dir_all(&root).unwrap();
    let outside = dir.path().join("outside").join("7").join("doc.bin");
    let mut item = row("7/doc.bin");
    item.file_path = Some(outside.clone());
    item.file_size = Some(6);
    put(&root, "-7/doc.bin", b"abcdef");
    if let Inspection::Restorable(copy) = inspect_media_row(&root, &item, |_| panic!()) {
        assert!(restore_from_copy(&root, &copy).is_err());
    }
    assert!(!outside.exists());
    // Nor through `..` below the media folder.
    item.file_path = Some(
        root.join("7")
            .join("..")
            .join("..")
            .join("escape")
            .join("doc.bin"),
    );
    if let Inspection::Restorable(copy) = inspect_media_row(&root, &item, |_| panic!()) {
        assert!(restore_from_copy(&root, &copy).is_err());
    }
    assert!(!dir.path().join("escape").exists());
}

#[cfg(unix)]
#[test]
fn a_finished_file_moves_to_the_shared_store_and_reuses_an_equal_one() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let first = put(root, "7/doc.bin", b"abcdef");
    let digest = compute_file_hash(&first).unwrap();
    share(root, &first, |_| vec![]).unwrap();
    let blob = root.join("_shared").join(&digest[..2]).join("doc.bin");
    assert_eq!(first.canonicalize().unwrap(), blob.canonicalize().unwrap());
    assert!(fs::read_link(&first).unwrap().is_relative());
    // Another name of the same bytes becomes a link to the same file.
    let second = put(root, "8/other.bin", b"abcdef");
    share(root, &second, |hash| {
        assert_eq!(hash, digest);
        vec!["doc.bin".into()]
    })
    .unwrap();
    assert_eq!(second.canonicalize().unwrap(), blob.canonicalize().unwrap());
    // A link stays as it is, and a taken shared name changes nothing.
    share(root, &second, |_| unreachable!()).unwrap();
    let third = put(root, "9/doc.bin", b"ghijkl");
    let taken = compute_file_hash(&third).unwrap();
    put(root, &format!("_shared/{}/doc.bin", &taken[..2]), b"wrong");
    share(root, &third, |_| vec![]).unwrap_err();
    assert!(third.symlink_metadata().unwrap().is_file());
    assert_eq!(fs::read(&third).unwrap(), b"ghijkl");
    for chat in ["7", "8", "9"] {
        assert_eq!(root.join(chat).read_dir().unwrap().count(), 1);
    }
}

// The line gives the kind of the error and no path.
#[test]
fn a_failed_restore_is_logged_and_a_good_one_is_not() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let copied = put(root, "-7/doc.bin", b"abcdef");
    let mut item = row("7/doc.bin");
    item.file_size = Some(6);
    // Without a digest only a file-id name proves a copy.
    item.content_hash = Some(compute_file_hash(&copied).unwrap());
    let Inspection::Restorable(copy) = inspect_media_row(root, &item, |_| panic!()) else {
        panic!("not restorable")
    };
    fs::rename(&copied, root.join("away")).unwrap();
    let log = ta_say::capture();
    restore_from_copy(root, &copy).unwrap_err();
    assert_eq!(
        log.take(),
        [
            "WARNING - telegram_archive.media_integrity - Could not restore a media file from its copy: I/O error (NotFound)"
        ]
    );
    fs::rename(root.join("away"), &copied).unwrap();
    restore_from_copy(root, &copy).unwrap();
    assert!(log.take().is_empty());
}
