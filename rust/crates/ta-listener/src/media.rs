// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    downloads::{Files, Place},
    wire::Message,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use ta_backup::Document;
use ta_telegram::{Download, tl::enums as e};
use tokio::{
    fs,
    sync::{Mutex as Gate, OwnedMutexGuard},
};

pub(super) struct Attachment {
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    pub attrs: Value,
    download: Download,
    /// Telegram's own thumbnail of a video, animation or round video.
    thumb: Option<Download>,
    document: Option<Document>,
    youtube: bool,
}

pub(super) struct File {
    pub path: String,
    pub hash: String,
    pub bytes: i64,
}

impl Attachment {
    pub fn from_message(msg: Message<'_>, limit: usize) -> Option<Self> {
        let Message::Regular(m) = msg else {
            return None;
        };
        let mut url = None;
        let (photo, doc, cover) = match m.media.as_ref()? {
            e::MessageMedia::Photo(p) => (p.photo.as_ref(), None, None),
            e::MessageMedia::Document(d) => (None, d.document.as_ref(), None),
            e::MessageMedia::WebPage(p) => {
                let e::WebPage::Page(w) = &p.webpage else {
                    return None;
                };
                url = Some(&w.url);
                ta_capture::preview_file(w)
            }
            _ => return None,
        };
        let max = i64::MAX as u64;
        let mut original = None;
        let mut thumb = None;
        let (id, download, payload) = if let Some(e::Photo::Photo(p)) = photo {
            let sizes = p
                .sizes
                .iter()
                .filter_map(|s| match s {
                    e::PhotoSize::Size(t) => Some(json!({"w":t.w,"h":t.h,"size":t.size})),
                    e::PhotoSize::Progressive(t) => Some(json!({"w":t.w,"h":t.h,"sizes":t.sizes})),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (
                p.id,
                Download::photo(p, max).ok()?,
                json!({"_":"MessageMediaPhoto","photo":{"sizes":sizes}}),
            )
        } else if let Some(e::Document::Document(d)) = doc {
            let attrs=d.attributes.iter().filter_map(|a|{
                use e::DocumentAttribute::*;
                Some(match a {
                    Filename(f)=>{original.get_or_insert(&f.file_name);return None}
                    Video(v)=>json!({"_":"DocumentAttributeVideo","round_message":v.round_message,"w":v.w,"h":v.h,"duration":v.duration}),
                    Audio(a)=>json!({"_":"DocumentAttributeAudio","voice":a.voice,"duration":a.duration}),
                    ImageSize(i)=>json!({"w":i.w,"h":i.h}),
                    Sticker(_)=>json!({"_":"DocumentAttributeSticker"}),
                    Animated=>json!({"_":"DocumentAttributeAnimated"}),
                    _=>return None,
                })
            }).collect::<Vec<_>>();
            thumb = Download::video_thumb(d);
            (
                cover.unwrap_or(d.id),
                Download::document(d, max).ok()?,
                json!({"_":"MessageMediaDocument","document":{"attributes":attrs,"size":d.size,"mime_type":d.mime_type}}),
            )
        } else {
            return None;
        };
        let kind = if url.is_some() {
            "webpage"
        } else {
            ta_messages::classify_media_type(&payload)?
        };
        let attrs = ta_messages::extract_media_attributes(&payload);
        let mime = attrs["mime_type"].as_str();
        let fid = id.to_string();
        let name = match original {
            Some(s) if !s.is_empty() => {
                ta_messages::try_build_media_filename(&fid, s, limit).ok()?
            }
            _ => ta_messages::fallback_media_filename(Some(&fid), kind, mime, None),
        };
        let document = mime.map(|mime| Document {
            id,
            name: original.cloned().unwrap_or_default(),
            size: download.expected_bytes.unwrap_or_default(),
            mime_type: mime.to_owned(),
        });
        Some(Self {
            id: fid,
            kind,
            name,
            attrs,
            download,
            thumb: thumb.filter(|_| matches!(kind, "video" | "animation" | "video_note")),
            document,
            youtube: doc.is_some() && url.is_some_and(|u| ta_messages::is_youtube_url(u)),
        })
    }

    // 9.x reports the kind even if live downloads are off, but respects
    // type, MIME and preview filters when choosing the indicator.
    pub fn allowed(&self, cfg: &ta_config::MediaConfig) -> bool {
        cfg.should_download_media_type(Some(self.kind))
            && (!self.youtube || cfg.download_youtube_videos)
            && (self.kind != "document"
                || cfg.document_mime_allowed(self.attrs["mime_type"].as_str(), Some(&self.name)))
    }

    /// Whether the settings let the listener download this file.
    pub fn wanted(&self, config: &ta_config::AccountScopedConfig<'_>, chat: i64) -> bool {
        let cfg = &config.base.media;
        let max = cfg.get_max_media_size_bytes() as u64;
        config.base.listener.listen_new_messages_media
            && config.should_download_media_for_chat(chat)
            && self.allowed(cfg)
            && self.download.expected_bytes.is_some_and(|n| n <= max)
    }

    /// Download the file. One from the queue names its pending row and its
    /// gate: the file takes its place only while the row waits for it, and the
    /// gate stays closed until the caller has written the row.
    pub async fn fetch(
        &self,
        place: &Place<'_>,
        files: &impl Files,
        message: (i64, i64),
        own: Option<(&str, Arc<Gate<()>>)>,
    ) -> Option<(File, Option<OwnedMutexGuard<()>>)> {
        let chat = message.0;
        let expected = self.download.expected_bytes?;
        let dir = place.config.base.media_path.join(chat.to_string());
        fs::create_dir_all(&dir).await.ok()?;
        // The chat folder may be a link to another disk, as 9.x allows.
        if !fs::metadata(&dir).await.ok()?.is_dir() {
            return None;
        }
        let path = dir.join(&self.name);
        let transfer = async {
            if fs::symlink_metadata(&path).await.is_ok() {
                let found = path.clone();
                let (repair, file) = tokio::task::spawn_blocking(move || {
                    let repair = short(&found, expected) || dangling(&found);
                    (repair, inspect(found, expected))
                })
                .await
                .ok()?;
                // The shared publisher below extends a short file, also one
                // behind a shared link, or keeps the download beside it. It
                // restores the target of a dangling link under its name.
                if !repair {
                    return Some((file?, None));
                }
            }
            // Download to a private sibling. The shared publisher checks
            // for concurrent writers and only links complete files.
            let root = place.config.base.media_path.clone();
            let account_id = i64::from(place.account);
            let name = self.name.clone();
            let deduplicate = place.config.base.deduplicate_media;
            // Reuse a shared file with the same bytes that this account
            // already archived. The publisher asks from a blocking thread.
            let db = place.db.clone();
            let runtime = tokio::runtime::Handle::current();
            // Stage where the publisher stages (_shared, or the chat folder
            // without deduplication), so the move below never crosses a
            // mount when the chat folder is a link to another disk.
            let staging = if deduplicate {
                root.join(ta_media::layout::SHARED)
            } else {
                dir.clone()
            };
            fs::create_dir_all(&staging).await.ok()?;
            let temp = tempfile::Builder::new()
                .prefix(".download-")
                .suffix(".part")
                .tempdir_in(&staging)
                .ok()?;
            let stage = temp.path().join("incoming");
            // As in 9.x, a file declared as 0 bytes is an empty file.
            // There is nothing to transfer, so Telegram is not asked.
            if expected == 0 {
                fs::write(&stage, b"").await.ok()?;
            } else if !files
                .file(message, &self.download, self.document.as_ref(), &stage)
                .await
            {
                return None;
            }
            let held = match own {
                Some((storage, gate)) => {
                    let held = gate.lock_owned().await;
                    if !place.waits(storage, &self.id).await.ok()? {
                        return None;
                    }
                    Some(held)
                }
                None => None,
            };
            let file = tokio::task::spawn_blocking(move || {
                use ta_media::download::{DeclaredSize, Download, DownloadOutcome, store_download};
                let _temp = temp;
                if stage.symlink_metadata().ok()?.len() != expected {
                    return None;
                }
                let request = Download {
                    account_id,
                    chat_id: chat,
                    name: &name,
                    declared: DeclaredSize::Document(expected),
                    deduplicate,
                };
                let DownloadOutcome::Stored(saved) = store_download(
                    &root,
                    request,
                    |to| {
                        std::fs::rename(stage, to)?;
                        Ok(None)
                    },
                    |account, digest| {
                        runtime
                            .block_on(ta_media_db::find_media_by_content_hash(
                                &db, account, digest,
                            ))
                            .ok()
                            .flatten()
                    },
                )
                .ok()?
                else {
                    return None;
                };
                inspect(saved.path, expected)
            })
            .await
            .ok()??;
            Some((file, held))
        };
        // A live download has no time limit. DOWNLOAD_TIMEOUT_SECONDS applies
        // to the backup only, as in 9.x, whose listener downloads without one.
        transfer.await
    }

    pub async fn still(
        &self,
        place: &Place<'_>,
        files: &impl Files,
        message: (i64, i64),
        file: &File,
    ) {
        // The 320 px still for the viewer, as 9.x's listener saves it after a
        // download (listener.py:1501-1510). Best effort, and the file stays.
        let telegram = async {
            let thumb = self.thumb.as_ref()?;
            files.still(message, thumb, self.document.as_ref()).await
        };
        ta_thumbnails::still::pregenerate(
            &place.config.base.media_path,
            place.config.base.thumbnail_cache.as_deref(),
            Path::new(&file.path),
            telegram,
        )
        .await;
    }
}

// The backup writer publishes a relative link into the shared store.
// Resolve only a valid link to its regular file. A shared entry that is
// itself a link inside the store, as shared migration keeps them, gives
// its regular file too.
fn target(path: &Path) -> Option<PathBuf> {
    if !path.symlink_metadata().ok()?.is_symlink() {
        return Some(path.to_owned());
    }
    let shared = path.parent()?.parent()?.join("_shared");
    if !shared.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let entry = ta_media::layout::shared_link_target(path, &shared)?;
    match entry.canonicalize() {
        Ok(real) => real
            .starts_with(shared.canonicalize().ok()?)
            .then_some(real),
        // A missing target stays as it is: the download below restores it.
        Err(_) => Some(entry),
    }
}

// A chat link into _shared whose target is gone, as 9.x restores it
// (message_utils.py:741-743). The target's folders are made, _shared
// included, so the publisher can restore the target under its own name.
// A present target is never one.
fn dangling(path: &Path) -> bool {
    let Ok(link) = std::fs::read_link(path) else {
        return false;
    };
    if !path
        .metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return false;
    }
    let Some(chat) = path.parent() else {
        return false;
    };
    let Some(root) = chat.parent() else {
        return false;
    };
    let shared = root.join(ta_media::layout::SHARED);
    if std::fs::create_dir_all(&shared).is_err() {
        return false;
    }
    let Ok(shared) = shared.canonicalize() else {
        return false;
    };
    let target = chat.join(link);
    let Some(folder) = target.parent() else {
        return false;
    };
    if folder.canonicalize().is_ok_and(|f| f == shared) {
        return true;
    }
    // Otherwise only a two-digit bucket right under _shared.
    let bucket = folder.file_name().and_then(|b| b.to_str());
    bucket.is_some_and(|b| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit()))
        && folder
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|p| p == shared)
        && std::fs::create_dir_all(folder).is_ok()
}

fn short(path: &Path, expected: u64) -> bool {
    target(path)
        .and_then(|t| t.symlink_metadata().ok())
        .is_some_and(|meta| meta.is_file() && meta.len() < expected)
}

fn inspect(path: PathBuf, expected: u64) -> Option<File> {
    // Inspect the regular file while preserving the chat path in the DB.
    let target = target(&path)?;
    let meta = target.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() != expected {
        return None;
    }
    let mut hash = Sha256::new();
    let mut file = std::fs::File::open(&target).ok()?;
    let mut buf = [0u8; 64 * 1024];
    let mut bytes = 0;
    loop {
        let n = match std::io::Read::read(&mut file, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        hash.update(&buf[..n]);
        bytes += n as u64;
    }
    (bytes == expected).then(|| File {
        path: path.to_string_lossy().into_owned(),
        hash: hex::encode(hash.finalize()),
        bytes: bytes as i64,
    })
}
