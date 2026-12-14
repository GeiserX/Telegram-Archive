use std::{
    io,
    ops::Range,
    path::{Component, Path as FsPath},
    time::UNIX_EPOCH,
};

use axum::{
    body::{Body, Bytes},
    extract::{Path, State, rejection::PathRejection},
    http::{HeaderMap, Method, StatusCode, header::*},
    response::{IntoResponse, Response},
};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt},
};

use crate::{Shared, ViewerError, detail};

pub(super) async fn worker(State(config): State<Shared>, headers: HeaderMap) -> Response {
    serve(&config, "sw.js", &headers, false, true).await
}

pub(super) async fn file(
    State(config): State<Shared>,
    path: Result<Path<String>, PathRejection>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Ok(Path(path)) = path else {
        return crate::not_found().await;
    };
    serve(&config, &path, &headers, method == Method::HEAD, false).await
}

async fn serve(
    config: &Shared,
    name: &str,
    headers: &HeaderMap,
    head: bool,
    worker: bool,
) -> Response {
    let missing = || {
        detail(
            StatusCode::NOT_FOUND,
            if worker {
                "Service worker not found"
            } else {
                "Not Found"
            },
        )
    };
    let path = FsPath::new(name);
    if name.contains(['\0', '\\'])
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return missing();
    }
    let root = config.web_dir.join("static");
    let Ok(root) = fs::canonicalize(root).await else {
        return missing();
    };
    let resolved = match fs::canonicalize(root.join(path)).await {
        Ok(p) if p.starts_with(&root) => p,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return detail(StatusCode::UNAUTHORIZED, "Unauthorized");
        }
        _ => return missing(),
    };
    if !fs::metadata(&resolved).await.is_ok_and(|m| m.is_file()) {
        return missing();
    }
    let result = async {
        let file = File::open(&resolved).await?;
        let metadata = file.metadata().await?;
        let size = metadata.len();
        let modified = metadata.modified()?;
        let (seconds, header_time) = match modified.duration_since(UNIX_EPOCH) {
            Ok(since) => (since.as_secs_f64(), modified),
            Err(err) => (-err.duration().as_secs_f64(), UNIX_EPOCH),
        };
        let date = httpdate::fmt_http_date(header_time);
        // Starlette derives the validator from Python's float repr and byte length.
        let digest = md5::compute(format!("{seconds:?}-{size}"));
        let tag = format!("\"{digest:x}\"");
        if !worker && not_modified(headers, &tag, &date) {
            return Ok((StatusCode::NOT_MODIFIED, [(ETAG, tag)]).into_response());
        }
        let mime = if worker {
            "application/javascript".into()
        } else {
            content_type(&resolved)
        };
        let mut response = ranged(file, headers, head, size, &mime, &tag, &date);
        if response.status().is_success() {
            let headers = response.headers_mut();
            headers.insert(ETAG, tag.parse().unwrap());
            headers.insert(LAST_MODIFIED, date.parse().unwrap());
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if worker {
                headers.insert("service-worker-allowed", HeaderValue::from_static("/"));
            }
        }
        Ok::<_, io::Error>(response)
    }
    .await;
    result.unwrap_or_else(|_| ViewerError::Internal.into_response())
}

fn content_type(path: &FsPath) -> String {
    let mime = match path.extension().and_then(|s| s.to_str()) {
        Some("js") => "text/javascript",
        Some("ico") => "image/vnd.microsoft.icon",
        Some("md") => "text/markdown",
        _ => mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream"),
    };
    if mime.starts_with("text/") {
        format!("{mime}; charset=utf-8")
    } else {
        mime.into()
    }
}

fn not_modified(headers: &HeaderMap, tag: &str, date: &str) -> bool {
    if let Some(value) = headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    {
        return value.trim() == "*"
            || value
                .split(',')
                .map(str::trim)
                .any(|v| v.strip_prefix("W/").unwrap_or(v) == tag);
    }
    headers
        .get(IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| httpdate::parse_http_date(s).ok())
        .is_some_and(|since| {
            httpdate::parse_http_date(date).is_ok_and(|modified| since >= modified)
        })
}

fn parse_ranges(value: &str, size: u64) -> Result<Option<Vec<Range<u64>>>, &'static str> {
    let (unit, value) = value.split_once('=').ok_or("Malformed range header.")?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        // RFC 9110 §14.2: ignore Range headers with unknown units.
        return Ok(None);
    }
    if value.matches(',').count() >= 100 {
        return Ok(Some(Vec::new()));
    }
    let mut ranges = value
        .split(',')
        .filter_map(|part| {
            let (start, end) = part.split_once('-')?;
            let (start, end) = (start.trim(), end.trim());
            if start.is_empty() {
                return Some(size.saturating_sub(end.parse().ok()?)..size);
            }
            let start = start.parse().ok()?;
            let end = if end.is_empty() {
                size
            } else {
                end.parse::<u64>().ok()?.saturating_add(1).min(size)
            };
            Some(start..end)
        })
        .collect::<Vec<_>>();
    if ranges.is_empty() {
        return Err("Range header: range must be requested");
    }
    ranges.sort_unstable_by_key(|r| r.start);
    let mut merged: Vec<Range<u64>> = Vec::new();
    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
            && !range.is_empty()
            && !last.is_empty()
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    Ok(Some(merged))
}

fn ranged(
    file: File,
    headers: &HeaderMap,
    head: bool,
    size: u64,
    mime: &str,
    tag: &str,
    date: &str,
) -> Response {
    let mut builder = Response::builder().header(CONTENT_TYPE, mime);
    let mut ranges = Vec::new();
    // RFC 9110 §14.2: Range applies only to GET, never to HEAD.
    if !head
        && let Some(value) = headers.get(RANGE)
        && headers.get(IF_RANGE).is_none_or(|v| v == tag || v == date)
    {
        if let Some(parsed) = match parse_ranges(value.to_str().unwrap_or_default(), size) {
            Ok(ranges) => ranges,
            Err(message) => return (StatusCode::BAD_REQUEST, message).into_response(),
        } {
            if parsed.iter().any(|r| r.start < size && r.is_empty()) {
                return (
                    StatusCode::BAD_REQUEST,
                    "Range header: start must be less than end",
                )
                    .into_response();
            }
            if !parsed.is_empty() {
                let satisfiable: Vec<_> = parsed
                    .into_iter()
                    .filter(|r| r.start < size && !r.is_empty())
                    .collect();
                if satisfiable.is_empty() {
                    return (
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [(CONTENT_RANGE, format!("bytes */{size}"))],
                        "",
                    )
                        .into_response();
                }
                ranges = satisfiable;
            }
        }
    }
    let mut closing = String::new();
    let parts = match ranges.as_slice() {
        [] => vec![(String::new(), 0..size)],
        [r] => {
            builder = builder.status(StatusCode::PARTIAL_CONTENT).header(
                CONTENT_RANGE,
                format!("bytes {}-{}/{size}", r.start, r.end - 1),
            );
            vec![(String::new(), r.clone())]
        }
        _ => {
            let boundary = format!("{:026x}", rand::random::<u128>() >> 24);
            builder = Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(
                    CONTENT_TYPE,
                    format!("multipart/byteranges; boundary={boundary}"),
                );
            closing = format!("\r\n--{boundary}--");
            ranges
                .into_iter()
                .enumerate()
                .map(|(i, r)| {
                    let prefix = if i == 0 { "" } else { "\r\n" };
                    let header = format!(
                        "{prefix}--{boundary}\r\nContent-Type: {mime}\r\n\
                         Content-Range: bytes {}-{}/{size}\r\n\r\n",
                        r.start,
                        r.end - 1
                    );
                    (header, r)
                })
                .collect()
        }
    };
    let length = parts
        .iter()
        .map(|(h, r)| h.len() as u64 + (r.end - r.start))
        .sum::<u64>()
        + closing.len() as u64;
    let body = if head {
        Body::empty()
    } else {
        Body::from_stream(stream(file, parts, closing))
    };
    builder.header(CONTENT_LENGTH, length).body(body).unwrap()
}

fn stream(
    mut file: File,
    parts: Vec<(String, Range<u64>)>,
    closing: String,
) -> impl futures_core::Stream<Item = io::Result<Bytes>> {
    async_stream::try_stream! {
        let mut buffer = vec![0; 65536];
        for (header, range) in parts {
            if !header.is_empty() { yield Bytes::from(header); }
            file.seek(io::SeekFrom::Start(range.start)).await?;
            let mut left = range.end - range.start;
            while left != 0 {
                let n = left.min(buffer.len() as u64) as usize;
                file.read_exact(&mut buffer[..n]).await?;
                yield Bytes::copy_from_slice(&buffer[..n]);
                left -= n as u64;
            }
        }
        if !closing.is_empty() { yield Bytes::from(closing); }
    }
}
