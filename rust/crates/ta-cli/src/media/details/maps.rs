// SPDX-License-Identifier: GPL-3.0-or-later
use super::super::Reader;
use super::{Error, t};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub(super) struct Picture {
    pub path: PathBuf,
    pub size: i64,
    pub mime: &'static str,
}

const TYPES: [(&[u8], &str, &str); 2] = [
    (b"\xff\xd8\xff", "jpg", "image/jpeg"),
    (b"\x89PNG\r\n\x1a\n", "png", "image/png"),
];

pub(super) trait Maps {
    async fn picture(&self, point: &t::GeoPoint) -> ta_telegram::Result<Vec<u8>>;
}

impl Maps for Reader<'_> {
    async fn picture(&self, p: &t::GeoPoint) -> ta_telegram::Result<Vec<u8>> {
        let location = t::InputWebFileGeoPointLocation {
            geo_point: t::InputGeoPoint {
                lat: p.lat,
                long: p.long,
                accuracy_radius: None,
            }
            .into(),
            access_hash: p.access_hash,
            w: 320,
            h: 240,
            zoom: 15,
            scale: 2,
        };
        // A longer wait stops the command, so the request itself logs it.
        let source = self.source.only_short_floods().hand_back_floods(false);
        let dc = match source.webfile_dc().await {
            Ok(dc) => dc,
            Err(e @ Error::Flood { .. }) => return Err(e),
            Err(_) => 4,
        };
        let (mut data, mut total) = (Vec::new(), None);
        loop {
            // map_chunk validates each page and the 4 MiB response limit.
            let file = source.map_chunk(dc, &location, data.len() as i32).await?;
            if join(&mut data, &mut total, file.size, file.bytes)? {
                return Ok(data);
            }
        }
    }
}

/// Add one page and say whether the picture is complete. The first page
/// fixes the total; a later page naming another total is rejected.
fn join(
    data: &mut Vec<u8>,
    total: &mut Option<i32>,
    size: i32,
    bytes: Vec<u8>,
) -> ta_telegram::Result<bool> {
    if *total.get_or_insert(size) != size {
        return Err(ta_telegram::Error::Size);
    }
    data.extend(bytes);
    Ok(data.len() == size as usize)
}

fn existing(dir: &Path, stem: &str) -> io::Result<Option<Picture>> {
    for (signature, ext, mime) in TYPES {
        let path = dir.join(format!("{stem}.{ext}"));
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut header = [0; 8];
        fs::File::open(&path)?.read_exact(&mut header[..signature.len()])?;
        if header.starts_with(signature) {
            return Ok(Some(Picture {
                path,
                size: meta.len() as i64,
                mime,
            }));
        }
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(None)
}

pub(super) async fn fetch(
    source: &impl Maps,
    root: &Path,
    chat: i64,
    p: &t::GeoPoint,
) -> ta_telegram::Result<Picture> {
    let dir = root.join(chat.to_string());
    if !root.is_dir() {
        return Err(Error::File(io::ErrorKind::NotFound.into()));
    }
    match fs::create_dir(&dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        result => result?,
    }
    if !dir.symlink_metadata()?.is_dir() {
        return Err(Error::Invalid("map directory"));
    }
    let key = format!("{:?},{:?},320,240,15,2", p.lat, p.long);
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    let stem = format!("map_{}", &digest[..16]);
    if let Some(pic) = existing(&dir, &stem)? {
        return Ok(pic);
    }
    let data = source.picture(p).await?;
    let (_, ext, _) = TYPES
        .iter()
        .find(|(sig, _, _)| data.starts_with(sig))
        .ok_or(Error::Size)?;
    let path = dir.join(format!("{stem}.{ext}"));
    if !dir.symlink_metadata()?.is_dir() {
        return Err(Error::Invalid("map directory"));
    }
    match ta_media::atomic::write_new(&path, |file| file.write_all(&data)) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        result => result?,
    }
    existing(&dir, &stem)?.ok_or(Error::Size)
}

#[cfg(test)]
mod join_tests {
    use super::*;

    #[test]
    fn a_page_that_changes_the_total_is_rejected() {
        let (mut data, mut total) = (Vec::new(), None);
        assert!(!join(&mut data, &mut total, 1001, vec![0; 1000]).unwrap());
        assert!(matches!(
            join(&mut data, &mut total, 1002, vec![0; 2]),
            Err(ta_telegram::Error::Size)
        ));
        let (mut data, mut total) = (Vec::new(), None);
        assert!(!join(&mut data, &mut total, 1001, vec![0; 1000]).unwrap());
        assert!(join(&mut data, &mut total, 1001, vec![0; 1]).unwrap());
    }
}
