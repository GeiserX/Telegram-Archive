// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Listener, wire::Message};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use ta_backup::{Client, Document};
use ta_telegram::{Download, tl::enums as e};
use tokio::fs;

pub(super) struct Attachment {
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    pub attrs: Value,
    download: Download,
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
        let (photo, doc, url) = match m.media.as_ref()? {
            e::MessageMedia::Photo(p) => (p.photo.as_ref(), None, None),
            e::MessageMedia::Document(d) => (None, d.document.as_ref(), None),
            e::MessageMedia::WebPage(p) => {
                let e::WebPage::Page(w) = &p.webpage else {
                    return None;
                };
                (w.photo.as_ref(), w.document.as_ref(), Some(&w.url))
            }
            _ => return None,
        };
        let max = i64::MAX as u64;
        let mut original = None;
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
            (
                d.id,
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
            document,
            youtube: doc.is_some() && url.is_some_and(|u| ta_messages::is_youtube_url(u)),
        })
    }

    pub async fn fetch(
        &self,
        listener: &Listener<'_>,
        client: &mut impl Client,
        chat: i64,
        id: i64,
    ) -> Option<File> {
        let cfg = &listener.config.base.media;
        if !listener.config.base.listener.listen_new_messages_media
            || !listener.config.should_download_media_for_chat(chat)
            || !cfg.should_download_media_type(Some(self.kind))
            || (self.youtube && !cfg.download_youtube_videos)
            || (self.kind == "document"
                && !cfg.document_mime_allowed(self.attrs["mime_type"].as_str(), Some(&self.name)))
        {
            return None;
        }
        let expected = self.download.expected_bytes?;
        if expected == 0 || expected > cfg.get_max_media_size_bytes() as u64 {
            return None;
        }
        let dir = listener.config.base.media_path.join(chat.to_string());
        fs::create_dir_all(&dir).await.ok()?;
        if !fs::symlink_metadata(&dir).await.ok()?.is_dir() {
            return None;
        }
        let path = dir.join(&self.name);
        let deduplicate = listener.config.base.deduplicate_media;
        let transfer = async {
            let present = fs::symlink_metadata(&path).await.is_ok();
            if present {
                let found = path.clone();
                let (repair, file) = tokio::task::spawn_blocking(move || {
                    (short(&found, expected), inspect(found, expected))
                })
                .await
                .ok()?;
                // The shared publisher below extends a short file, also one
                // behind a shared link, or keeps the download beside it.
                if !repair {
                    return file;
                }
            }
            // A whole file already in _shared under this name is linked,
            // not downloaded again, only when this account archived this
            // file with exactly those bytes. Any other file, a short file
            // at the chat path, or a link that cannot be made goes to the
            // download below.
            if deduplicate && !present {
                let shared = listener
                    .config
                    .base
                    .media_path
                    .join(ta_media::layout::SHARED);
                let (name, chat) = (self.name.clone(), path.clone());
                let (db, account, file) =
                    (listener.db.clone(), listener.account_id(), self.id.clone());
                let runtime = tokio::runtime::Handle::current();
                let linked = tokio::task::spawn_blocking(move || {
                    ta_media::download::link_shared(&shared, &name, expected, &chat, |digest| {
                        runtime
                            .block_on(crate::store::archived(&db, account, &file, digest))
                            .unwrap_or(false)
                    })
                })
                .await
                .ok()?;
                if let Ok(true) = linked {
                    return tokio::task::spawn_blocking(move || inspect(path, expected))
                        .await
                        .ok()?;
                }
            }
            // Download to a private sibling. The shared publisher checks
            // for concurrent writers and only links complete files.
            let root = listener.config.base.media_path.clone();
            let account_id = i64::from(listener.account_id());
            let name = self.name.clone();
            // Reuse a shared file with the same bytes that this account
            // already archived. The publisher asks from a blocking thread.
            let db = listener.db.clone();
            let runtime = tokio::runtime::Handle::current();
            let temp = tempfile::tempdir_in(&dir).ok()?;
            let stage = temp.path().join("incoming");
            if let Some(tg) = listener.telegram {
                tg.download(&self.download, &stage).await.ok()?;
            } else {
                let doc = self.document.as_ref()?;
                let bytes = client.download(chat, id, doc).await.ok()?;
                if bytes.len() as u64 != expected {
                    return None;
                }
                fs::write(&stage, bytes).await.ok()?;
            }
            tokio::task::spawn_blocking(move || {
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
            .ok()?
        };
        // A live download has no time limit. DOWNLOAD_TIMEOUT_SECONDS applies
        // to the backup only, as in 9.x, whose listener downloads without one.
        transfer.await
    }
}

// The backup writer publishes a relative link into the shared store.
// Resolve only a valid link to its regular file.
fn target(path: &Path) -> Option<PathBuf> {
    if !path.symlink_metadata().ok()?.is_symlink() {
        return Some(path.to_owned());
    }
    let shared = path.parent()?.parent()?.join("_shared");
    if !shared.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    ta_media::layout::shared_link_target(path, &shared)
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
    let bytes = std::io::copy(&mut std::fs::File::open(&target).ok()?, &mut hash).ok()?;
    (bytes == expected).then(|| File {
        path: path.to_string_lossy().into_owned(),
        hash: hex::encode(hash.finalize()),
        bytes: bytes as i64,
    })
}
