use super::*;
use axum::{
    body::{Body, Bytes},
    http::header::*,
};
use md5::{Digest, Md5};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::{ops::Range, path::Component, time::UNIX_EPOCH};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
};

pub(super) const PRIVATE: &str = "private, no-cache";
const RESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
pub(super) fn encode(s: &str) -> String {
    utf8_percent_encode(s, RESERVED).to_string()
}

/// The media folder. Every read is checked against `real`, its resolved
/// path. Rows name files below `named`, the folder as configured and made
/// absolute: 9.x and v10 store os.path.join(MEDIA_PATH, chat, name), and the
/// media folder may be a link to another disk.
#[derive(Clone, Debug)]
pub(super) struct Root {
    real: PathBuf,
    named: PathBuf,
}

impl Root {
    pub(super) fn new(configured: &Path) -> Option<Self> {
        let real = configured.canonicalize().ok().filter(|p| p.is_dir())?;
        let named = std::path::absolute(configured).unwrap_or_else(|_| real.clone());
        Some(Self { real, named })
    }
}

impl std::ops::Deref for Root {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.real
    }
}

impl AsRef<Path> for Root {
    fn as_ref(&self) -> &Path {
        &self.real
    }
}

pub(super) fn relative(root: &Root, stored: &str) -> Option<PathBuf> {
    let normalized = stored.replace('\\', "/");
    let path = if normalized.starts_with('/')
        || matches!(normalized.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..])
    {
        let roots = [&root.real, &root.named];
        let below = |base: &PathBuf| {
            let prefix = format!("{}/", base.to_str()?.replace('\\', "/"));
            normalized.strip_prefix(&prefix)
        };
        let anchored = |base: &PathBuf| {
            let anchor = format!("/{}/", base.file_name()?.to_str()?);
            normalized.rsplit_once(&anchor).map(|(_, tail)| tail)
        };
        roots
            .iter()
            .find_map(|base| below(base))
            .or_else(|| roots.iter().find_map(|base| anchored(base)))?
    } else {
        &normalized
    };
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\0')
        || path.split('/').any(|s| s == "..")
        || Path::new(path).has_root()
    {
        return None;
    }
    Some(path.into())
}

/// The real file `path` names, if it may be read: inside the real media
/// folder `root`, or in a chat folder of `root` that is a link to another
/// disk (`ta_export::media::readable_in`).
pub(super) async fn contained(root: &Path, path: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(path).await.ok()?;
    let readable = resolved.starts_with(root) || {
        let (root, path, real) = (root.to_owned(), path.to_owned(), resolved.clone());
        tokio::task::spawn_blocking(move || ta_export::media::readable_in(&root, &path, &real))
            .await
            .unwrap_or(false)
    };
    (readable && fs::metadata(&resolved).await.ok()?.is_file()).then_some(resolved)
}

/// The file a media row of chat `chat_id` names. A missing path falls back
/// only to that chat's own legacy folder: file names repeat across chats, so
/// any other folder could hold a file of a chat the viewer may not see.
pub(super) async fn resolve(
    root: &Root,
    stored: Option<&str>,
    chat_id: i64,
    confirm: impl AsyncFnOnce(&Path, &Path, &Path) -> bool,
) -> Option<PathBuf> {
    Some(locate(root, stored, chat_id, confirm).await?.0)
}

/// `resolve`, plus the entry it matched under the chat folder, before links
/// are followed. A deduplicated file links into `_shared`; its chat folder and
/// its name there are still what the 9.x caches were keyed by.
///
/// Archives started before v4.0.5 stored group `-X` and channel
/// `-(10^12 + X)` under the old positive folder `X`. Migration 013 rewrote
/// their rows to the current folder and moved no file, so a row naming
/// `-X/<name>` may have its file at `X/<name>`. That folder is also the folder
/// of user chat `X`, and a file of user chat `X` can carry the same `<name>`.
/// So the fallback takes only the row's own `<name>`, and only when `confirm`
/// binds the file found there to the row: it is called with the stored path,
/// the fallback path and the real file (see `App::confirms`). Any other file
/// in `X` stays out. The chat's current folder `-X` is its alone and needs no
/// check.
pub(super) async fn locate(
    root: &Root,
    stored: Option<&str>,
    chat_id: i64,
    confirm: impl AsyncFnOnce(&Path, &Path, &Path) -> bool,
) -> Option<(PathBuf, PathBuf)> {
    let relative = relative(root, stored?)?;
    let candidate = root.join(&relative);
    if fs::symlink_metadata(&candidate).await.is_ok() {
        return Some((contained(root, &candidate).await?, candidate));
    }
    let (folder, tail) = relative.to_str()?.split_once('/')?;
    // `7//x` leaves the absolute tail `/x`, which `join` would put in place of
    // the folder.
    if !Path::new(tail)
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    let other = ta_export::media::legacy_folder(folder, chat_id)?;
    let fallback = Path::new(&other).join(tail);
    let candidate = root.join(&fallback);
    let file = contained(root, &candidate).await?;
    if !other.starts_with('-') && !confirm(&relative, &fallback, &file).await {
        return None;
    }
    Some((file, candidate))
}
/// The type 9.15.1 serves a media file inline with, or `None` when it sends
/// the file as a named download. 9.x asks Python's `mimetypes` (main.py
/// `_inline_media_type`, telegram_archive/web/main.py:1801-1817). Its viewer
/// image is python:3.15-slim with no /etc/mime.types (Dockerfile.viewer), so
/// the answer comes from the built-in table of Python 3.15 plus the types
/// main.py registers (:87-98). Only the image, video and audio families, PDF
/// and the .tgs sticker are inline, never SVG (:1791-1795). This table is
/// that result, every extension of it, so a type 9.x downloads never plays
/// inline here (#982). Python also reads past an encoding suffix
/// (`photo.jpg.gz` as image/jpeg); a compressed file is not a picture, so
/// v10 sends it as a download.
pub(super) fn inline(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "ai" | "pdf" => "application/pdf",
        "tgs" => "application/x-tgsticker",
        "3gp" | "3gpp" => "audio/3gpp",
        "3g2" | "3gpp2" => "audio/3gpp2",
        "aac" | "adts" | "ass" | "loas" => "audio/aac",
        "au" | "snd" => "audio/basic",
        "flac" => "audio/flac",
        "mka" => "audio/matroska",
        "mp2" | "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "weba" => "audio/webm",
        "aif" | "aifc" | "aiff" => "audio/x-aiff",
        "m4a" => "audio/x-m4a",
        "ra" => "audio/x-pn-realaudio",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "emf" => "image/emf",
        "fits" => "image/fits",
        "g3" => "image/g3fax",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "ief" => "image/ief",
        "jp2" => "image/jp2",
        "jpe" | "jpeg" | "jpg" => "image/jpeg",
        "jpm" => "image/jpm",
        "jpx" => "image/jpx",
        "jxl" => "image/jxl",
        "png" => "image/png",
        "t38" => "image/t38",
        "tif" | "tiff" => "image/tiff",
        "tfx" => "image/tiff-fx",
        "ico" => "image/vnd.microsoft.icon",
        "webp" => "image/webp",
        "wmf" => "image/wmf",
        "ras" => "image/x-cmu-raster",
        "pnm" => "image/x-portable-anymap",
        "pbm" => "image/x-portable-bitmap",
        "pgm" => "image/x-portable-graymap",
        "ppm" => "image/x-portable-pixmap",
        "rgb" => "image/x-rgb",
        "xbm" => "image/x-xbitmap",
        "xpm" => "image/x-xpixmap",
        "xwd" => "image/x-xwindowdump",
        "mkv" => "video/matroska",
        "mk3d" => "video/matroska-3d",
        "mp4" => "video/mp4",
        "m1v" | "mpa" | "mpe" | "mpeg" | "mpg" => "video/mpeg",
        "ogv" => "video/ogg",
        "mov" | "qt" => "video/quicktime",
        "avi" => "video/vnd.avi",
        "webm" => "video/webm",
        "m4v" => "video/x-m4v",
        "wmv" => "video/x-ms-wmv",
        "movie" => "video/x-sgi-movie",
        _ => return None,
    })
}

fn display_name(name: &str) -> &str {
    if let Some((id, tail)) = name.split_once('_') {
        if digits(id) && !tail.is_empty() {
            return tail;
        }
        if id == "import"
            && let Some((chat, rest)) = tail.split_once('_')
            && let Some((msg, file)) = rest.split_once('_')
            && digits(chat.strip_prefix('-').unwrap_or(chat))
            && digits(msg)
            && !file.is_empty()
        {
            return file;
        }
    }
    name
}
pub(super) fn attachment(name: &str) -> String {
    let name = display_name(name);
    let encoded = encode(name);
    if encoded == name {
        format!("attachment; filename=\"{name}\"")
    } else {
        format!("attachment; filename*=utf-8''{encoded}")
    }
}

fn validators_match(headers: &HeaderMap, etag: &str, modified: &str) -> bool {
    if let Some(tags) = headers.get(IF_NONE_MATCH) {
        return tags.to_str().is_ok_and(|tags| {
            tags.split(',').any(|tag| {
                let tag = tag.trim().trim_start_matches("W/");
                tag == "*" || tag == etag
            })
        });
    }
    let since = headers
        .get(IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| httpdate::parse_http_date(s).ok());
    since.is_some_and(|since| httpdate::parse_http_date(modified).is_ok_and(|mtime| mtime <= since))
}

/// Parsed `Range` header outcome shared by media and static asset handlers.
pub enum ByteRanges {
    /// No `Range` header, `HEAD` request, unknown unit, `If-Range` mismatch,
    /// or excessive range set (>= 100 commas): serve the full 200 response.
    Ignore,
    /// One or more merged, satisfiable byte ranges for a 206 response.
    Partial(Vec<Range<u64>>),
    /// Syntactically invalid byte range for a 400 response.
    Malformed(&'static str),
    /// Valid byte ranges, none overlapping `0..len`, for a 416 response.
    Unsatisfiable,
}

/// Evaluate `Range` / `If-Range` according to RFC 9110 §14.2 and Starlette's limits.
pub fn parse_byte_ranges(
    headers: &HeaderMap,
    head: bool,
    len: u64,
    etag: &str,
    modified: &str,
) -> ByteRanges {
    // RFC 9110 §14.2: Range applies only to GET, never to HEAD.
    if head {
        return ByteRanges::Ignore;
    }
    let Some(value) = headers.get(RANGE) else {
        return ByteRanges::Ignore;
    };
    if headers
        .get(IF_RANGE)
        .is_some_and(|h| h != etag && h != modified)
    {
        return ByteRanges::Ignore;
    }
    // Match Starlette's limit: ignore excessive range sets and send a full response.
    if value.as_bytes().iter().filter(|&&b| b == b',').count() >= 100 {
        return ByteRanges::Ignore;
    }
    let raw = value.to_str().unwrap_or_default();
    let Some((unit, parts)) = raw.split_once('=') else {
        return ByteRanges::Malformed("Malformed range header.");
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        // RFC 9110 §14.2: ignore Range headers with unknown units.
        return ByteRanges::Ignore;
    }
    let mut result = Vec::new();
    let mut saw_any = false;
    for part in parts.split(',') {
        let Some((start, end)) = part.split_once('-') else {
            continue;
        };
        let range = match (start.trim(), end.trim()) {
            ("", suffix) => suffix
                .parse::<u64>()
                .ok()
                .map(|n| len.saturating_sub(n)..len),
            (start, "") => start.parse::<u64>().ok().map(|n| n..len),
            (start, end) => match (start.parse::<u64>().ok(), end.parse::<u64>().ok()) {
                (Some(a), Some(b)) if a > b => {
                    return ByteRanges::Malformed("Range header: start must be less than end");
                }
                (Some(a), Some(b)) => Some(a..b.saturating_add(1).min(len)),
                _ => None,
            },
        };
        if let Some(range) = range {
            saw_any = true;
            if range.start < len && !range.is_empty() {
                result.push(range);
            }
        }
    }
    if !saw_any {
        return ByteRanges::Malformed("Range header: range must be requested");
    }
    if result.is_empty() {
        return ByteRanges::Unsatisfiable;
    }
    result.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<u64>> = Vec::new();
    for range in result {
        if let Some(last) = merged.last_mut()
            && last.end >= range.start
        {
            last.end = last.end.max(range.end)
        } else {
            merged.push(range)
        }
    }
    ByteRanges::Partial(merged)
}

fn stream(
    mut file: fs::File,
    parts: Vec<(String, Range<u64>)>,
    end: String,
) -> impl futures_core::Stream<Item = std::io::Result<Bytes>> {
    async_stream::try_stream! {
        for (prefix, range) in parts {
            if !prefix.is_empty() {
                yield Bytes::from(prefix);
            }
            file.seek(SeekFrom::Start(range.start)).await?;
            let mut left = range.end - range.start;
            while left != 0 {
                let mut buf = vec![0; left.min(65536) as usize];
                file.read_exact(&mut buf).await?;
                left -= buf.len() as u64;
                yield Bytes::from(buf);
            }
        }
        if !end.is_empty() {
            yield Bytes::from(end);
        }
    }
}

pub(super) async fn serve(
    path: &Path,
    headers: &HeaderMap,
    head: bool,
    mime: &str,
    disposition: Option<String>,
    cache: &str,
) -> Result<Response> {
    serve_as(path, headers, head, mime, disposition, cache, None).await
}

/// [serve], for a link that can lead two logins to two files. The file's
/// `name` then goes into the ETag, and the ETag is the only validator: the
/// answer states no time, and a request that brings only a time gets the file.
pub(super) async fn serve_as(
    path: &Path,
    headers: &HeaderMap,
    head: bool,
    mime: &str,
    disposition: Option<String>,
    cache: &str,
    name: Option<&str>,
) -> Result<Response> {
    let file = fs::File::open(path).await.map_err(|_| no_file())?;
    let metadata = file.metadata().await.map_err(|_| no_file())?;
    if !metadata.is_file() {
        return Err(no_file());
    }
    let len = metadata.len();
    let time = metadata.modified().unwrap_or(UNIX_EPOCH).max(UNIX_EPOCH);
    // An empty date matches no request header.
    let modified = match name {
        None => httpdate::fmt_http_date(time),
        Some(_) => String::new(),
    };
    // Starlette validators hash the decimal mtime (including ".0") and length.
    let stamp = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let mut identity = format!("{stamp:?}-{len}");
    if let Some(name) = name {
        identity.push('-');
        identity.push_str(name);
    }
    let etag = format!("\"{}\"", hex::encode(Md5::digest(identity)));
    let mut response = Response::builder()
        .header(CACHE_CONTROL, cache)
        .header(ETAG, &etag);
    if validators_match(headers, &etag, &modified) {
        return response
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .map_err(|_| no_file());
    }
    let mut parts = Vec::new();
    let mut end = String::new();
    let mut content_type = mime.to_string();
    match parse_byte_ranges(headers, head, len, &etag, &modified) {
        ByteRanges::Malformed(msg) => {
            return Ok((StatusCode::BAD_REQUEST, msg).into_response());
        }
        ByteRanges::Unsatisfiable => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(CONTENT_RANGE, format!("bytes */{len}"))],
                "",
            )
                .into_response());
        }
        ByteRanges::Ignore => parts.push((String::new(), 0..len)),
        ByteRanges::Partial(spans) => {
            response = response.status(StatusCode::PARTIAL_CONTENT);
            if spans.len() == 1 {
                let span = &spans[0];
                response = response.header(
                    CONTENT_RANGE,
                    format!("bytes {}-{}/{len}", span.start, span.end - 1),
                );
                parts.push((String::new(), span.clone()));
            } else {
                let mut random = [0u8; 13];
                getrandom::fill(&mut random).map_err(|_| {
                    Error::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!("Internal server error"),
                    )
                })?;
                let boundary = hex::encode(random);
                content_type = format!("multipart/byteranges; boundary={boundary}");
                for span in spans {
                    let separator = if parts.is_empty() { "" } else { "\r\n" };
                    let prefix = format!(
                        "{separator}--{boundary}\r\nContent-Type: {mime}\r\nContent-Range: bytes {}-{}/{len}\r\n\r\n",
                        span.start,
                        span.end - 1
                    );
                    parts.push((prefix, span));
                }
                end = format!("\r\n--{boundary}--");
            }
        }
    }
    if let Some(value) = disposition {
        response = response.header(CONTENT_DISPOSITION, value)
    }
    let total = parts
        .iter()
        .map(|(prefix, range)| prefix.len() as u64 + (range.end - range.start))
        .sum::<u64>()
        + end.len() as u64;
    response = response.header(ACCEPT_RANGES, "bytes");
    if name.is_none() {
        response = response.header(LAST_MODIFIED, modified);
    }
    response
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, total)
        .body(Body::from_stream(stream(file, parts, end)))
        .map_err(|_| no_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disposition_only_strips_one_prefix_and_encodes_untrusted_bytes() {
        assert_eq!(
            attachment("77_2026_report.pdf"),
            "attachment; filename=\"2026_report.pdf\""
        );
        assert_eq!(
            attachment("import_-7_2_été \".jpg"),
            "attachment; filename*=utf-8''%C3%A9t%C3%A9%20%22.jpg"
        );
        assert_eq!(
            attachment("10_a\r\nB: .bin"),
            "attachment; filename*=utf-8''a%0D%0AB%3A%20.bin"
        );
        assert_eq!(attachment("45_"), "attachment; filename=\"45_\"");
    }

    // #982: 9.15.1 picks the inline type from the built-in table of Python
    // 3.15, as its viewer image has no /etc/mime.types
    // (rust/parity/viewer/reference.py). A name that table does not know
    // downloads as a named attachment.
    #[test]
    fn inline_types_follow_the_9x_python_table() {
        for name in [
            "clip.flv",
            "list.m3u",
            "tune.mid",
            "video.mts",
            "video.asf",
            "voice note.oga",
            // More names mime_guess knows and Python 3.15 does not.
            "photo.jfif",
            "song.wma",
            "clip.vob",
            "raw.cr2",
            "stream.m3u8",
            "anim.apng",
        ] {
            assert_eq!(inline(Path::new(name)), None, "{name}");
        }
        for (name, mime) in [
            ("clip.3gp", "audio/3gpp"),
            ("clip.avi", "video/vnd.avi"),
            ("film.mkv", "video/matroska"),
            ("favicon.ico", "image/vnd.microsoft.icon"),
            ("sound.aiff", "audio/x-aiff"),
            ("drawing.ai", "application/pdf"),
            ("chart.emf", "image/emf"),
            ("photo.JPG", "image/jpeg"),
            ("clip.mp4", "video/mp4"),
            ("voice.ogg", "audio/ogg"),
            ("sticker.tgs", "application/x-tgsticker"),
            ("photo.webp", "image/webp"),
        ] {
            assert_eq!(inline(Path::new(name)), Some(mime), "{name}");
        }
        for name in ["logo.svg", "logo.svgz", "page.html", "noext", "archive.zip"] {
            assert_eq!(inline(Path::new(name)), None, "{name}");
        }
    }

    /// A canonical archive root holding `files`, each with its own bytes.
    fn archive(files: &[&str]) -> (tempfile::TempDir, Root) {
        let dir = tempfile::tempdir().unwrap();
        let root = Root::new(dir.path()).unwrap();
        for name in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, name).unwrap();
        }
        (dir, root)
    }

    const CHANNEL: i64 = -1_000_000_000_007;
    async fn always(_: &Path, _: &Path, _: &Path) -> bool {
        true
    }
    async fn never(_: &Path, _: &Path, _: &Path) -> bool {
        false
    }

    #[tokio::test]
    async fn missing_path_falls_back_to_the_chats_own_legacy_folder() {
        let (_dir, root) = archive(&["7/own.bin", "7/chan.bin"]);
        // Compare as paths: on Windows the fallback joins with a backslash.
        async fn mine(stored: &Path, fallback: &Path, _: &Path) -> bool {
            [
                ("-7/own.bin", "7/own.bin"),
                ("-1000000000007/chan.bin", "7/chan.bin"),
            ]
            .iter()
            .any(|&(s, f)| stored == Path::new(s) && fallback == Path::new(f))
        }
        assert_eq!(
            resolve(&root, Some("-7/own.bin"), -7, mine).await,
            Some(root.join("7/own.bin"))
        );
        assert_eq!(
            resolve(&root, Some("-1000000000007/chan.bin"), CHANNEL, mine).await,
            Some(root.join("7/chan.bin"))
        );
    }

    #[tokio::test]
    async fn the_shared_old_folder_serves_only_a_file_the_check_binds_to_the_row() {
        // `7/` is also user chat 7's folder. Group -7 names `-7/photo.jpg`
        // (migration 013 rewrote it from `7/photo.jpg`), and the check sees the
        // real file it would get. `7/other.jpg` is a file no row of the group
        // names.
        let (_dir, root) = archive(&["7/photo.jpg", "7/other.jpg"]);
        let real = root.join("7/photo.jpg");
        let group = async |stored: &Path, fallback: &Path, file: &Path| {
            stored == Path::new("-7/photo.jpg")
                && fallback == Path::new("7/photo.jpg")
                && file == real
        };
        assert_eq!(
            resolve(&root, Some("-7/photo.jpg"), -7, &group).await,
            Some(root.join("7/photo.jpg"))
        );
        assert_eq!(resolve(&root, Some("-7/other.jpg"), -7, &group).await, None);
        // A file the check does not bind to the row stays out: it may be user
        // chat 7's file with the same name.
        assert_eq!(resolve(&root, Some("-7/photo.jpg"), -7, never).await, None);
        assert_eq!(
            resolve(&root, Some("-1000000000007/photo.jpg"), CHANNEL, never).await,
            None
        );
        // No check is asked for a file that is not there.
        assert_eq!(
            resolve(
                &root,
                Some("-7/gone.jpg"),
                -7,
                async |_: &Path, _: &Path, _: &Path| -> bool {
                    panic!("asked about a missing file")
                }
            )
            .await,
            None
        );
        // A row of another chat, or a traversal, never reaches the folder.
        for (stored, chat) in [
            ("-7/photo.jpg", -8),
            ("-7/photo.jpg", 7),
            ("-7/photo.jpg", CHANNEL),
            ("-1000000000007/photo.jpg", -7),
            ("-8/../7/other.jpg", -8),
            ("-7/../7/other.jpg", -7),
            ("-7/./../7/other.jpg", -7),
        ] {
            assert_eq!(
                resolve(&root, Some(stored), chat, always).await,
                None,
                "{stored} of {chat}"
            );
        }
        // The chat's own current folder needs no check: no other chat writes
        // there.
        let (_dir, root) = archive(&["-7/photo.jpg"]);
        assert_eq!(
            resolve(&root, Some("7/photo.jpg"), -7, never).await,
            Some(root.join("-7/photo.jpg"))
        );
    }

    #[tokio::test]
    async fn a_row_migration_013_moved_serves_its_file_from_the_old_folder() {
        // Seeded before v4.0.5: the files sit in `7/`, and 013 points the rows
        // of group -7 and channel -(10^12 + 7) at their current folders.
        let (_dir, root) = archive(&["7/legacy.jpg", "7/100_photo.jpg"]);
        // The thumbnail route keys its cache by the entry under the chat folder.
        assert_eq!(
            locate(&root, Some("-7/legacy.jpg"), -7, always).await,
            Some((root.join("7/legacy.jpg"), root.join("7/legacy.jpg")))
        );
        assert_eq!(
            resolve(&root, Some("-1000000000007/100_photo.jpg"), CHANNEL, always).await,
            Some(root.join("7/100_photo.jpg"))
        );
    }

    #[tokio::test]
    async fn legacy_row_finds_the_chats_current_folder() {
        let (_dir, root) = archive(&["-7/rev.bin", "-1000000000007/chan.bin"]);
        assert_eq!(
            resolve(&root, Some("7/rev.bin"), -7, never).await,
            Some(root.join("-7/rev.bin"))
        );
        assert_eq!(
            resolve(&root, Some("7/chan.bin"), CHANNEL, never).await,
            Some(root.join("-1000000000007/chan.bin"))
        );
    }

    #[tokio::test]
    async fn fallback_never_reaches_another_chats_folder() {
        let (_dir, root) = archive(&[
            "8/other.bin",
            "-7/user.bin",
            "-1000000000007/user.bin",
            "-8/direct.bin",
        ]);
        assert_eq!(resolve(&root, Some("-8/other.bin"), -7, always).await, None);
        assert_eq!(resolve(&root, Some("7/user.bin"), 7, always).await, None);
        assert_eq!(resolve(&root, Some("7/user.bin"), -8, always).await, None);
        // A stored path that exists is the row's own file, whatever its folder.
        assert_eq!(
            resolve(&root, Some("-8/direct.bin"), -7, always).await,
            Some(root.join("-8/direct.bin"))
        );
    }

    #[tokio::test]
    async fn a_double_slash_never_turns_the_fallback_absolute() {
        // A row of group -7 whose stored path runs into another chat's file
        // by an absolute path after `//`.
        let (_dir, root) = archive(&["999/secret.bin"]);
        let secret = root.join("999/secret.bin");
        let secret = secret.to_str().unwrap();
        for (stored, chat) in [
            (format!("7/{secret}"), -7),
            (format!("-7/{secret}"), -7),
            (format!(r"7\{secret}"), -7),
        ] {
            assert_eq!(
                resolve(&root, Some(&stored), chat, always).await,
                None,
                "{stored}"
            );
        }
    }

    #[test]
    fn reject_traversal_and_rebase_moved_archives_lexically() {
        let root = &Root {
            real: "/new/media".into(),
            named: "/new/media".into(),
        };
        for raw in [
            "../x",
            "/etc/x",
            r"7\..\other",
            "/new/media//absolute",
            "/new/media/../x",
            "",
        ] {
            assert!(relative(root, raw).is_none());
        }
        for raw in ["7/x", "/old/media/7/x", r"C:\old\media\7\x", r"7\x"] {
            assert_eq!(relative(root, raw).as_deref(), Some(Path::new("7/x")));
        }
    }
}
