// SPDX-License-Identifier: GPL-3.0-or-later
//! Telegram-rendered location previews. Only the short-lived request holds the
//! access hash. The permanent file name is compatible with Python archives.
use crate::directory;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use ta_config::AccountScopedConfig;
use ta_db::Database;
use ta_telegram::{
    Backup, Error, Result as Rpc, Retry,
    tl::{enums as e, types as t},
};
use tokio::time::Instant;

mod store;

const WIDTH: i32 = 320;
const HEIGHT: i32 = 240;
const ZOOM: i32 = 15;
const SCALE: i32 = 2;
const MAX: usize = 4 * 1024 * 1024;
const IMAGES: [(&[u8], &str, &str); 2] = [
    (b"\xff\xd8\xff", "jpg", "image/jpeg"),
    (b"\x89PNG\r\n\x1a\n", "png", "image/png"),
];

pub trait Source: Sync {
    fn dc(&self) -> impl Future<Output = Rpc<i32>> + Send;
    fn chunk(
        &self,
        dc: i32,
        location: &t::InputWebFileGeoPointLocation,
        offset: i32,
    ) -> impl Future<Output = Rpc<(i32, Vec<u8>)>> + Send;
}

impl Source for Backup<'_> {
    async fn dc(&self) -> Rpc<i32> {
        self.with_retry(Retry::ONCE).webfile_dc().await
    }

    async fn chunk(
        &self,
        dc: i32,
        location: &t::InputWebFileGeoPointLocation,
        offset: i32,
    ) -> Rpc<(i32, Vec<u8>)> {
        let file = self
            .with_retry(Retry::ONCE)
            .map_chunk(dc, location, offset)
            .await?;
        Ok((file.size, file.bytes))
    }
}

#[derive(Clone)]
pub struct Location {
    chat: i64,
    pub id: i64,
    kind: &'static str,
    point: Option<t::GeoPoint>,
}

impl Location {
    pub fn from_message(chat: i64, msg: &t::Message) -> Option<Self> {
        let (kind, geo) = match msg.media.as_ref()? {
            e::MessageMedia::Geo(m) => ("geo", &m.geo),
            e::MessageMedia::GeoLive(m) => ("geo_live", &m.geo),
            e::MessageMedia::Venue(m) => ("venue", &m.geo),
            _ => return None,
        };
        let point = match geo {
            e::GeoPoint::Point(p)
                if p.access_hash != 0 && p.lat.is_finite() && p.long.is_finite() =>
            {
                Some(p.clone())
            }
            _ => None,
        };
        Some(Self {
            chat,
            id: msg.id.into(),
            kind,
            point,
        })
    }
}

/// Python's float repr: the shortest digits that read back as the same
/// float, fixed notation from 1e-4 up to 1e16 with the decimal kept on
/// whole floats, scientific notation with a two-digit exponent outside it.
fn coordinate(v: f64) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let sign = if v < 0.0 { "-" } else { "" };
    let v = v.abs();
    let (mut digits, exp) = scientific(&format!("{v:e}"));
    // When the float lies exactly halfway between two shortest spellings,
    // Rust takes the upper one and Python the one with the even last digit.
    let (exact, exact_exp) = scientific(&format!("{v:.1100e}"));
    if exact_exp == exp {
        let (head, tail) = exact.split_at(digits.len());
        if head != digits
            && head.as_bytes()[head.len() - 1] % 2 == 0
            && tail
                .strip_prefix('5')
                .is_some_and(|rest| rest.bytes().all(|b| b == b'0'))
            && format!("0.{head}e{}", exp + 1).parse::<f64>() == Ok(v)
        {
            digits = head.to_owned();
        }
    }
    let n = digits.len() as i32;
    if (-4..16).contains(&exp) {
        if exp < 0 {
            format!("{sign}0.{}{digits}", "0".repeat((-exp - 1) as usize))
        } else if n > exp + 1 {
            let (whole, fraction) = digits.split_at(exp as usize + 1);
            format!("{sign}{whole}.{fraction}")
        } else {
            format!("{sign}{digits}{}.0", "0".repeat((exp + 1 - n) as usize))
        }
    } else {
        let (first, rest) = digits.split_at(1);
        let point = if rest.is_empty() { "" } else { "." };
        let direction = if exp < 0 { '-' } else { '+' };
        format!("{sign}{first}{point}{rest}e{direction}{:02}", exp.abs())
    }
}

/// The significant digits and the decimal exponent of Rust's `{:e}` output.
fn scientific(s: &str) -> (String, i32) {
    let (mantissa, exp) = s.split_once('e').unwrap();
    (mantissa.replace('.', ""), exp.parse().unwrap())
}

fn stem(p: &t::GeoPoint) -> String {
    let key = format!(
        "{},{},{WIDTH},{HEIGHT},{ZOOM},{SCALE}",
        coordinate(p.lat),
        coordinate(p.long)
    );
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    format!("map_{}", &digest[..16])
}

enum Mode {
    History { paused: bool },
    Listener { until: Option<Instant> },
}

/// One instance per sweep or running listener, never shared across accounts.
pub struct Previews {
    mode: Mode,
    dc: Option<i32>,
}

impl Previews {
    pub fn history() -> Self {
        Self {
            mode: Mode::History { paused: false },
            dc: None,
        }
    }

    pub fn listener() -> Self {
        Self {
            mode: Mode::Listener { until: None },
            dc: None,
        }
    }

    fn paused(&self) -> bool {
        match self.mode {
            Mode::History { paused } => paused,
            Mode::Listener { until } => until.is_some_and(|t| Instant::now() < t),
        }
    }

    async fn download(
        &mut self,
        source: &impl Source,
        point: &t::GeoPoint,
        threshold: i64,
    ) -> Rpc<Vec<u8>> {
        let dc = match self.dc {
            Some(dc) => dc,
            None => match source.dc().await {
                Ok(dc) if dc > 0 => {
                    self.dc = Some(dc);
                    dc
                }
                Err(e @ Error::Flood { .. }) => return Err(e),
                _ => 4,
            },
        };
        let location = t::InputWebFileGeoPointLocation {
            geo_point: t::InputGeoPoint {
                lat: point.lat,
                long: point.long,
                accuracy_radius: None,
            }
            .into(),
            access_hash: point.access_hash,
            w: WIDTH,
            h: HEIGHT,
            zoom: ZOOM,
            scale: SCALE,
        };
        let mut data = Vec::new();
        let mut expected = None;
        loop {
            let offset = data.len() as i32;
            let (size, part) = match source.chunk(dc, &location, offset).await {
                Err(Error::Flood { seconds, .. }) if i64::from(seconds) <= threshold => {
                    tokio::time::sleep(Duration::from_secs(seconds.max(1).into())).await;
                    source.chunk(dc, &location, offset).await?
                }
                result => result?,
            };
            // map_chunk checks each page. Also reject a changed total between pages.
            if size <= 0
                || size as usize >= MAX
                || expected.is_some_and(|n| n != size)
                || part.is_empty()
                || part.len() > (size - offset) as usize
            {
                return Err(Error::Size);
            }
            data.extend(part);
            if data.len() == size as usize {
                return Ok(data);
            }
            expected = Some(size);
        }
    }

    async fn picture(
        &mut self,
        source: Option<&impl Source>,
        root: &Path,
        loc: &Location,
        threshold: i64,
    ) -> Outcome {
        if self.paused() {
            return Outcome::Deferred;
        }
        let Some(point) = &loc.point else {
            return Outcome::Unavailable;
        };
        let stem = stem(point);
        // The row names the picture below the media folder as configured,
        // as 9.x's os.path.join(MEDIA_PATH, chat) does. The checks use the
        // resolved folder.
        let Ok(named) = std::path::absolute(root).map(|r| r.join(loc.chat.to_string())) else {
            return Outcome::Deferred;
        };
        let stored = move |image: Image| Image {
            path: named.join(&image.name),
            ..image
        };
        let dir = fs::create_dir_all(root)
            .and_then(|_| root.canonicalize())
            .and_then(|root| directory(&root, &loc.chat.to_string()));
        let dir = match dir {
            Ok(dir) => dir,
            Err(e) => {
                log_store(&e);
                return Outcome::Deferred;
            }
        };
        if let Some(image) = existing(&dir, &stem) {
            return Outcome::Saved(stored(image));
        }
        let Some(source) = source else {
            return Outcome::Deferred;
        };
        let data = match self.download(source, point, threshold).await {
            Ok(bytes) => bytes,
            Err(Error::Flood { seconds, .. }) => {
                match &mut self.mode {
                    Mode::History { paused } => {
                        *paused = true;
                        ta_say::say!(
                            Warn,
                            "telegram_backup",
                            "Map pictures paused for this run after a FloodWait of {seconds}s; a later run or backfill-details fetches the rest"
                        );
                    }
                    Mode::Listener { until } => {
                        let seconds = seconds.max(1);
                        *until = Some(Instant::now() + Duration::from_secs(seconds.into()));
                        ta_say::say!(
                            Warn,
                            "listener",
                            "Map pictures paused for {seconds}s after a FloodWait; backfill-details fetches the rest"
                        );
                    }
                }
                return Outcome::Deferred;
            }
            Err(Error::Rpc { name, .. })
                if matches!(name.as_str(), "LOCATION_INVALID" | "WEBFILE_NOT_AVAILABLE") =>
            {
                return Outcome::Unavailable;
            }
            Err(e) => {
                ta_say::say!(
                    Warn,
                    "map_preview",
                    "Could not fetch a map picture ({})",
                    e.describe()
                );
                return Outcome::Deferred;
            }
        };
        if !IMAGES.iter().any(|(sig, _, _)| data.starts_with(sig)) {
            ta_say::say!(
                Warn,
                "map_preview",
                "Telegram answered a map picture request with no JPEG or PNG"
            );
            return Outcome::Deferred;
        }
        let published = tokio::task::spawn_blocking(move || publish(dir, stem, data)).await;
        match published.unwrap_or_else(|e| Err(io::Error::other(e))) {
            Ok(image) => Outcome::Saved(stored(image)),
            Err(e) => {
                log_store(&e);
                Outcome::Deferred
            }
        }
    }
}

fn log_store(error: &io::Error) {
    ta_say::say!(
        Warn,
        "map_preview",
        "Could not store a map picture ({:?})",
        error.kind()
    );
}

struct Image {
    name: String,
    path: PathBuf,
    size: i64,
    mime: &'static str,
}

enum Outcome {
    Saved(Image),
    Unavailable,
    Deferred,
}

fn existing(dir: &Path, stem: &str) -> Option<Image> {
    IMAGES.iter().find_map(|&(signature, ext, mime)| {
        let name = format!("{stem}.{ext}");
        let path = dir.join(&name);
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || !(1..MAX as u64).contains(&meta.len()) {
            return None;
        }
        let mut header = [0; 8];
        io::Read::read_exact(
            &mut fs::File::open(&path).ok()?,
            &mut header[..signature.len()],
        )
        .ok()?;
        header.starts_with(signature).then_some(Image {
            name,
            path,
            size: meta.len() as i64,
            mime,
        })
    })
}

fn publish(dir: PathBuf, stem: String, data: Vec<u8>) -> io::Result<Image> {
    let mut kinds = IMAGES.iter();
    let Some((_, ext, _)) = kinds.find(|(sig, _, _)| data.starts_with(sig)) else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    if dir.canonicalize()? != dir {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = dir.join(format!("{stem}.{ext}"));
    match ta_media::atomic::write_new(&path, |f| f.write_all(&data)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    existing(&dir, &stem).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

#[cfg(test)]
mod tests;
