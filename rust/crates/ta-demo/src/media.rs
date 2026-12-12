use anyhow::{Context, Result};
use chrono::{Duration, NaiveDateTime, Utc};
use ring::digest::{SHA256, digest};
use serde::Deserialize;
use sqlx::SqliteConnection as Db;
use std::{fs, path::Path};

use crate::{
    archive::{Key, stamp},
    art, encode,
};

pub fn hash(data: &[u8]) -> String {
    hex::encode(digest(&SHA256, data))
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Media {
    #[serde(rename = "type")]
    kind: String,
    format: Option<String>,
    file: Option<String>,
    seed: u32,
    replaced_seed: Option<u32>,
    lake: Option<bool>,
    size: Option<(u32, u32)>,
    image: Option<(u32, u32)>,
    no_size: bool,
    map: bool,
    skip: Option<String>,
    file_name: Option<String>,
    file_size: Option<i64>,
    mime_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    duration: Option<u32>,
    transcript: Vec<String>,
    transcript_error: Option<String>,
}

#[derive(Default)]
struct FileInfo {
    name: Option<String>,
    path: Option<String>,
    mime: Option<String>,
    bytes: Option<i64>,
    width: Option<u32>,
    height: Option<u32>,
    duration: Option<u32>,
    hash: Option<String>,
}

impl Media {
    pub fn photo(seed: u32) -> Self {
        Self {
            kind: "photo".into(),
            seed,
            ..Self::default()
        }
    }

    fn render(&self, folder: &Path, chat: i64, sha: &str, prefix: u32) -> Result<FileInfo> {
        let mut info = FileInfo {
            duration: self.duration,
            width: self.width,
            height: self.height,
            bytes: self.file_size,
            name: self.file_name.clone(),
            mime: self.mime_type.clone(),
            ..FileInfo::default()
        };
        if self.kind == "contact" {
            info.bytes = Some(0);
            return Ok(info);
        }
        let missing = self.skip.as_deref() == Some("missing");
        if self.skip.is_some() && !missing {
            return Ok(info);
        }
        let (suffix, mime, size) = match self.kind.as_str() {
            "photo" => (
                "photo.jpg",
                "image/jpeg",
                Some(self.size.unwrap_or((1280, 853))),
            ),
            "geo" | "venue" if self.map => ("", "image/png", Some((640, 480))),
            "document" => (
                self.file.as_deref().context("missing document name")?,
                if self.image.is_some() {
                    "image/png"
                } else {
                    "application/pdf"
                },
                self.image,
            ),
            "sticker" => match self.format.as_deref() {
                Some("webm") => ("sticker.webm", "video/webm", Some((512, 512))),
                Some("tgs") => (
                    "AnimatedSticker.tgs",
                    "application/x-tgsticker",
                    Some((512, 512)),
                ),
                _ => ("sticker.webp", "image/webp", Some((512, 512))),
            },
            "voice" => ("voice.ogg", "audio/ogg", None),
            "video_note" => ("round.mp4", "video/mp4", Some((384, 384))),
            "animation" => ("animation.mp4", "video/mp4", self.size),
            "video" => ("video.mp4", "video/mp4", self.size),
            _ => anyhow::bail!("unknown media kind"),
        };
        let name = if self.map {
            format!("map_{}.png", &sha[..16])
        } else {
            format!("{prefix}_{suffix}")
        };
        let path = folder.join(&name);
        // Reserve the entire chat directory, including intentionally absent
        // fixtures. Publication never merges it with pre-existing media.
        fs::create_dir_all(folder)?;
        if !missing {
            match self.kind.as_str() {
                "photo" => art::jpeg(&path, &art::landscape(self.seed, size.unwrap(), self.lake))?,
                "geo" | "venue" => art::map(&path, prefix)?,
                "document" => {
                    if let Some(size) = self.image {
                        art::landscape(45, size, Some(true)).save(&path)?
                    } else {
                        art::budget(&path)?
                    }
                }
                "sticker" => match self.format.as_deref() {
                    Some("webm") => {
                        if !encode::sticker(&path) {
                            return Ok(info);
                        }
                        info.duration = Some(3);
                    }
                    Some("tgs") => art::tgs(&path)?,
                    _ => art::sticker(&path, 512)?,
                },
                "voice" => {
                    if !encode::voice(&path, self.duration.unwrap(), self.seed) {
                        return Ok(info);
                    }
                }
                _ => {
                    if !encode::clip(
                        &path,
                        size.unwrap(),
                        self.duration.unwrap(),
                        prefix,
                        &self.kind,
                    ) {
                        return Ok(info);
                    }
                }
            }
            let data = fs::read(path)?;
            info.bytes = Some(data.len() as i64);
            if !self.map {
                info.hash = Some(hash(&data));
            }
        }
        if let Some((w, h)) = size
            && !self.no_size
        {
            info.width = Some(w);
            info.height = Some(h);
        }
        info.path = Some(format!("{chat}/{name}"));
        info.name = Some(name);
        info.mime = Some(mime.into());
        Ok(info)
    }

    pub async fn write(
        &self,
        db: &mut Db,
        root: &Path,
        key: Key,
        edit: Option<NaiveDateTime>,
    ) -> Result<()> {
        let Key {
            account,
            chat,
            id,
            date,
        } = key;
        let media_id = format!("{chat}_{id}_{}", self.kind);
        let sha = hash(media_id.as_bytes());
        let prefix = u32::from_str_radix(&sha[..8], 16)?;
        let folder = root.join(chat.to_string());
        let file = self.render(&folder, chat, &sha, prefix)?;
        let downloaded = file.path.is_some();
        let skip = self
            .skip
            .as_deref()
            .filter(|s| matches!(*s, "oversize" | "filtered"));
        let now = stamp(Utc::now().naive_utc());
        sqlx::query(
            "INSERT INTO media(account_id, chat_id, message_id, id, type, file_path,
             file_name, file_size, mime_type, width, height, duration, downloaded,
             download_date, content_hash, skip_reason)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(account)
        .bind(chat)
        .bind(id)
        .bind(&media_id)
        .bind(&self.kind)
        .bind(file.path)
        .bind(file.name)
        .bind(file.bytes)
        .bind(file.mime)
        .bind(file.width)
        .bind(file.height)
        .bind(file.duration)
        .bind(downloaded)
        .bind(downloaded.then_some(&now))
        .bind(file.hash)
        .bind(skip)
        .execute(&mut *db)
        .await?;
        if !downloaded {
            return Ok(());
        }
        if let Some(seed) = self.replaced_seed {
            let old = Self::photo(seed).render(&folder, chat, &sha, prefix + 1)?;
            sqlx::query(
                "INSERT INTO media_versions(account_id, chat_id, message_id, media_id, type,
                 file_name, file_path, file_size, mime_type, width, height, content_hash,
                 downloaded, download_date, date, captured_at, source)
                 VALUES (?,?,?,?,'photo',?,?,?,?,?,?,?,1,?,?,?,'listener')",
            )
            .bind(account)
            .bind(chat)
            .bind(id)
            .bind(format!("{media_id}_replaced"))
            .bind(old.name)
            .bind(old.path)
            .bind(old.bytes)
            .bind(old.mime)
            .bind(old.width)
            .bind(old.height)
            .bind(old.hash)
            .bind(stamp(date))
            .bind(stamp(date))
            .bind(stamp(edit.context("replacement missing date")?))
            .execute(&mut *db)
            .await?;
        }
        for (i, text) in self.transcript.iter().enumerate() {
            let requested = date + Duration::minutes(i as i64);
            sqlx::query(
                "INSERT INTO media_transcripts(account_id, media_id, status, text, language,
                 source, engine_name, preset, confidence, duration_s, requested_at,
                 created_at, completed_at)
                 VALUES (?,?,'done',?,'en','akou','akou',?,0.94,?,?,?,?)",
            )
            .bind(account)
            .bind(&media_id)
            .bind(text)
            .bind(if i == 0 { "fast" } else { "best" })
            .bind(file.duration)
            .bind(stamp(requested))
            .bind(stamp(requested))
            .bind(stamp(requested + Duration::minutes(1)))
            .execute(&mut *db)
            .await?;
        }
        if let Some(error) = &self.transcript_error {
            sqlx::query(
                "INSERT INTO media_transcripts(account_id, media_id, status, error,
                 requested_at, created_at, completed_at)
                 VALUES (?,?,'failed',?,?,?,?)",
            )
            .bind(account)
            .bind(&media_id)
            .bind(error)
            .bind(stamp(date))
            .bind(stamp(date))
            .bind(stamp(date + Duration::minutes(1)))
            .execute(&mut *db)
            .await?;
        }
        Ok(())
    }
}

pub async fn emoji(db: &mut Db, root: &Path, now: NaiveDateTime) -> Result<()> {
    let folder = root.join("_emoji");
    fs::create_dir_all(&folder)?;
    let date = stamp(now - Duration::days(2));
    for (id, alt, ext, mime) in [
        (
            5000000000000000001_i64,
            "☀️",
            Some("webp"),
            Some("image/webp"),
        ),
        (
            5000000000000000002,
            "🌞",
            Some("tgs"),
            Some("application/x-tgsticker"),
        ),
        (5000000000000000003, "🏔️", None, None),
    ] {
        let name = ext.map(|ext| format!("{id}.{ext}"));
        if let Some(name) = &name {
            let path = folder.join(name);
            if ext == Some("tgs") {
                art::tgs(&path)?
            } else {
                art::sticker(&path, 100)?
            }
        }
        let size = ext.map(|ext| if ext == "tgs" { 512 } else { 100 });
        sqlx::query(
            "INSERT INTO custom_emoji(document_id, file_name, mime_type, alt, width,
             height, downloaded, first_seen, download_date)
             VALUES (?,?,?,?,?,?,?,?,?)",
        )
        .bind(id)
        .bind(name)
        .bind(mime)
        .bind(alt)
        .bind(size)
        .bind(size)
        .bind(ext.is_some())
        .bind(&date)
        .bind(ext.map(|_| &date))
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}
