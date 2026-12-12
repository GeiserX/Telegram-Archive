//! Header-only probes. Unknown or malformed inputs are never proof of truncation.
use image::{ImageDecoder, ImageReader, metadata::Orientation};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

pub const CUT_SHORT_GRAIN: u64 = 128 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CutShort {
    Truncated,
    Suspicious,
}

pub fn iso_bmff_incomplete(path: &Path) -> Option<bool> {
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let mut offset = 0;
    let mut moov = false;
    while offset < end {
        let mut header = [0; 8];
        if end - offset < 8 {
            return (offset != 0).then_some(true);
        }
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut header).ok()?;
        if offset == 0 && &header[4..] != b"ftyp" {
            return None;
        }
        moov |= &header[4..] == b"moov";
        let mut size = u64::from(u32::from_be_bytes(header[..4].try_into().ok()?));
        if size == 0 {
            break;
        }
        let mut min = 8;
        if size == 1 {
            if end - offset < 16 {
                return Some(true);
            }
            file.read_exact(&mut header).ok()?;
            size = u64::from_be_bytes(header);
            min = 16;
        }
        if size < min {
            return None;
        }
        if size > end - offset {
            return Some(true);
        }
        offset += size;
    }
    (end > 0).then_some(!moov)
}

pub fn cut_short_state(path: &Path) -> Option<CutShort> {
    if !matches!(
        path.extension()?.to_str()?.to_ascii_lowercase().as_str(),
        "mp4" | "m4v" | "m4a" | "mov" | "3gp"
    ) || !iso_bmff_incomplete(path)?
    {
        return None;
    }
    Some(
        if path.metadata().ok()?.len().is_multiple_of(CUT_SHORT_GRAIN) {
            CutShort::Truncated
        } else {
            CutShort::Suspicious
        },
    )
}

// image's JPEG decoder buffers the entire input. Stop at the first scan instead.
fn jpeg_header(mut file: BufReader<File>) -> Option<(u32, u32, bool)> {
    let mut dims = None;
    let mut swap = false;
    loop {
        let mut marker = [0; 2];
        file.read_exact(&mut marker).ok()?;
        if marker[0] != 0xff {
            return None;
        }
        while marker[1] == 0xff {
            file.read_exact(&mut marker[1..]).ok()?;
        }
        match marker[1] {
            0xda => return dims.map(|(w, h)| (w, h, swap)),
            0x01 | 0xd0..=0xd7 => continue,
            0x00 | 0xd8 | 0xd9 => return None,
            _ => (),
        }
        let mut bytes = [0; 2];
        file.read_exact(&mut bytes).ok()?;
        let len = u16::from_be_bytes(bytes).checked_sub(2)?;
        match marker[1] {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                let mut size = [0; 5];
                file.read_exact(&mut size).ok()?;
                let h = u16::from_be_bytes([size[1], size[2]]);
                let w = u16::from_be_bytes([size[3], size[4]]);
                dims = Some((u32::from(w), u32::from(h)));
                file.seek_relative(i64::from(len.checked_sub(5)?)).ok()?;
            }
            0xe1 => {
                let mut data = vec![0; len.into()];
                file.read_exact(&mut data).ok()?;
                if let Some(o) = data
                    .strip_prefix(b"Exif\0\0")
                    .and_then(Orientation::from_exif_chunk)
                {
                    swap = o.to_exif() >= 5;
                }
            }
            _ => file.seek_relative(len.into()).ok()?,
        }
    }
}

pub fn image_header_size(path: &Path) -> Option<(u32, u32)> {
    image_header_size_from_file(File::open(path).ok()?)
}

pub(crate) fn image_header_size_from_file(file: File) -> Option<(u32, u32)> {
    let mut file = BufReader::new(file);
    let mut magic = [0; 2];
    file.read_exact(&mut magic).ok()?;
    let (w, h, swap) = if magic == [0xff, 0xd8] {
        jpeg_header(file)?
    } else {
        file.rewind().ok()?;
        let mut decoder = ImageReader::new(file)
            .with_guessed_format()
            .ok()?
            .into_decoder()
            .ok()?;
        let (w, h) = decoder.dimensions();
        (w, h, decoder.orientation().ok()?.to_exif() >= 5)
    };
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 89_478_485 {
        return None;
    }
    Some(if swap { (h, w) } else { (w, h) })
}
