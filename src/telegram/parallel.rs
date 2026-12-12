//! Single-file chunked concurrent media downloads.
//!
//! Python #183 creates `PARALLEL_DOWNLOAD_CONNECTIONS` independent MTProto
//! senders and gives each one `upload.getFile` at a time. This module uses the
//! same transport shape via [`DownloadPool`]: every worker is its own grammers
//! `SenderPool`/TCP connection sharing the account session, and a worker has at
//! most one chunk in flight. The earlier implementation put N requests in
//! flight on grammers' single per-DC sender instead; production measured
//! `FLOOD_PREMIUM_WAIT` every ~2.5 requests and a single connection's worth of
//! throughput, while Python's two senders sustained ~2.7x more bytes.
//!
//! Safety invariants:
//!
//! - at most one chunk per worker and `PARALLEL_DOWNLOAD_CONNECTIONS` requests
//!   in flight;
//! - the same budget also covers out-of-order completed chunks, and the next
//!   request may not run ahead of `written + workers * part_size`, so even
//!   a stalled head chunk peaks at `(workers - 1) * part_size` resident
//!   bytes instead of buffering the rest of the file;
//! - every request is 4 KiB aligned, <= 512 KiB and does not cross a 1 MiB
//!   boundary (`PARALLEL_DOWNLOAD_PART_SIZE_KB`, default 512);
//! - chunks are written sequentially at their exact byte offsets, so a `.part`
//!   left behind is always a valid contiguous prefix a later run can resume;
//! - the first failure drops every sibling request and returns the same
//!   `TransferFailure` the single-stream path uses, so flood, refresh, timeout
//!   and attempt accounting stay in `media.rs` (there is no second retry loop
//!   here);
//! - a file is only accepted when the written bytes cover `[0, declared)`
//!   exactly; the final file never appears half-written.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::SeekFrom;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use grammers_client::media::{Downloadable, Media};
use grammers_client::{Client, InvocationError};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::config::Config;

use super::connection::DownloadPool;
use super::media::{
    FloodDecision, MediaInfo, TransferFailure, attempt_timeout, flood_decision, flood_resume_delay,
    should_refresh,
};

/// Telegram's `upload.getFile` alignment: offset and limit are multiples of 4 KiB.
const CHUNK_ALIGN: i64 = 4 * 1024;
/// Telegram's maximum per-request byte count.
const MAX_PART_SIZE: i64 = 512 * 1024;
/// A request must not straddle a 1 MiB boundary; a part size dividing this
/// always keeps each request inside one block (Python `ONE_MB % part_size == 0`).
const ONE_MB: i64 = 1024 * 1024;

/// One-time capability latch: a structurally unusable configuration disables
/// the parallel path for the process instead of re-probing every file.
static PROBE_DISABLED: AtomicBool = AtomicBool::new(false);

/// `PARALLEL_DOWNLOAD_PART_SIZE_KB` in bytes.
pub(super) fn part_size_bytes(cfg: &Config) -> i64 {
    cfg.parallel_download_part_size_kb.saturating_mul(1024)
}

/// Python `is_valid_part_size`: positive, <= 512 KiB, 4 KiB aligned, divides 1 MiB.
fn valid_part_size(part_size: i64) -> bool {
    part_size > 0
        && part_size <= MAX_PART_SIZE
        && part_size % CHUNK_ALIGN == 0
        && ONE_MB % part_size == 0
}

/// Number of real senders available for this file. The pool is built from
/// `PARALLEL_DOWNLOAD_CONNECTIONS`; a structural config failure leaves fewer.
fn connections(pool: &DownloadPool) -> usize {
    pool.worker_count().clamp(0, 8)
}

/// Whether this file should use the chunked path. Requires at least two
/// dedicated senders: one request on one TCP is just the old single stream.
pub(super) fn should_parallelize(
    cfg: &Config,
    pool: &DownloadPool,
    media: &Media,
    info: &MediaInfo,
) -> bool {
    if !cfg.parallel_download_enabled || PROBE_DISABLED.load(Ordering::Relaxed) {
        return false;
    }
    let Some(file_size) = info.file_size.filter(|value| *value > 0) else {
        return false;
    };
    if file_size < min_size_bytes(cfg) {
        return false;
    }
    let workers = connections(pool);
    let probe_ok = probe_with(
        &PROBE_DISABLED,
        cfg.parallel_download_part_size_kb,
        i64::try_from(workers).unwrap_or(0),
    );
    if !gate(true, probe_ok, file_size, min_size_bytes(cfg)) {
        return false;
    }
    // `iter_download` starts from a raw location; without one the single stream
    // would fail too, but it is not a reason to latch the whole run.
    if media.to_raw_input_location().is_none() {
        return false;
    }
    // `skip_chunks` takes i32; a file that large is far outside MAX_MEDIA_SIZE_MB.
    let part_size = part_size_bytes(cfg);
    if part_size <= 0 || file_size / part_size > i64::from(i32::MAX) {
        return false;
    }
    true
}

/// Round-robin worker for a chunk. With at most `workers` chunks in flight this
/// gives every sender exactly one request, the Python #183 shape.
fn worker_index(offset: u64, part_size: u64, workers: usize) -> usize {
    if workers == 0 || part_size == 0 {
        return 0;
    }
    let index = (offset / part_size) as usize;
    index % workers
}

/// Probe with an injectable latch, so tests can cover the "one failure disables
/// the run" contract without touching the process-wide state.
fn probe_with(state: &AtomicBool, part_size_kb: i64, connections: i64) -> bool {
    if state.load(Ordering::Relaxed) {
        return false;
    }
    let usable = probe_usable(part_size_kb, connections);
    if !usable && !state.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "Parallel download unavailable (PARALLEL_DOWNLOAD_PART_SIZE_KB={} KB, \
             PARALLEL_DOWNLOAD_CONNECTIONS={}); using single-stream for this run",
            part_size_kb,
            connections
        );
    }
    usable
}

/// `PARALLEL_DOWNLOAD_MIN_SIZE_MB` in bytes.
fn min_size_bytes(cfg: &Config) -> i64 {
    cfg.parallel_download_min_size_mb
        .saturating_mul(1024 * 1024)
}

/// The pure `_should_parallelize` decision: enabled AND probe AND size threshold.
fn gate(enabled: bool, probe_ok: bool, file_size: i64, min_size: i64) -> bool {
    enabled && probe_ok && file_size >= min_size
}

/// Pure structural capability check: part size constraints + usable concurrency.
fn probe_usable(part_size_kb: i64, connections: i64) -> bool {
    valid_part_size(part_size_kb.saturating_mul(1024)) && (2..=8).contains(&connections)
}

/// One exact slice of the file. `offset` is `part_size` aligned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chunk {
    offset: u64,
    len: usize,
}

fn chunk_len(file_size: u64, part_size: u64, offset: u64) -> usize {
    let remaining = file_size.saturating_sub(offset);
    remaining.min(part_size) as usize
}

/// The full `(offset, len)` tiling of `[start, file_size)`.
fn chunk_plan(file_size: u64, part_size: u64, start: u64) -> Vec<Chunk> {
    if part_size == 0 || start >= file_size {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut offset = start;
    while offset < file_size {
        chunks.push(Chunk {
            offset,
            len: chunk_len(file_size, part_size, offset),
        });
        offset += part_size;
    }
    chunks
}

/// Assert the chunks tile `[start, file_size)` exactly once, with no gap/overlap.
fn verify_coverage(chunks: &[Chunk], file_size: u64, start: u64) -> bool {
    let mut cursor = start;
    for chunk in chunks {
        if chunk.len == 0 || chunk.offset != cursor {
            return false;
        }
        cursor += chunk.len as u64;
    }
    cursor == file_size
}

/// Scheduling budget: at most `connections` chunks may be in flight *or*
/// buffered out of order, and the next request must stay inside the fixed
/// read-ahead window `[written, written + connections * part_size)`.
///
/// The two bounds are deliberate: the first caps peak resident bytes at
/// `(connections - 1) * part_size` (a slow head chunk cannot make completed
/// followers fetch the whole remaining file), and the second keeps the window
/// anchored to the contiguous prefix being written.
fn can_schedule(
    in_flight: usize,
    buffered: usize,
    connections: usize,
    next_offset: u64,
    written: u64,
    part_size: u64,
) -> bool {
    let ahead = in_flight.saturating_add(buffered);
    let lookahead = (connections as u64).saturating_mul(part_size);
    connections > 0 && ahead < connections && next_offset < written.saturating_add(lookahead)
}

/// Why one chunk fetch failed.
enum ChunkError {
    Invocation(InvocationError),
    Timeout(Duration),
    BadShape { expected: usize, actual: usize },
}

type ChunkOutcome = Result<Vec<u8>, ChunkError>;
type ChunkFuture = Pin<Box<dyn Future<Output = (u64, ChunkOutcome)> + Send>>;

/// Fetch one exact chunk with the configured per-chunk timeout.
async fn fetch_chunk(
    client: Client,
    media: Media,
    offset: u64,
    part_size: u64,
    expected: usize,
    timeout: Option<Duration>,
) -> ChunkOutcome {
    let part_size_i32 = i32::try_from(part_size).map_err(|_| ChunkError::BadShape {
        expected,
        actual: 0,
    })?;
    let skip = i32::try_from(offset / part_size).map_err(|_| ChunkError::BadShape {
        expected,
        actual: 0,
    })?;
    let mut iter = client
        .iter_download(&media)
        .chunk_size(part_size_i32)
        .skip_chunks(skip);
    let next = match timeout {
        Some(limit) => match tokio::time::timeout(limit, iter.next()).await {
            Ok(result) => result,
            Err(_) => return Err(ChunkError::Timeout(limit)),
        },
        None => iter.next().await,
    };
    match next {
        Ok(Some(data)) if data.len() == expected => Ok(data),
        Ok(Some(data)) => Err(ChunkError::BadShape {
            expected,
            actual: data.len(),
        }),
        Ok(None) => Err(ChunkError::BadShape {
            expected,
            actual: 0,
        }),
        Err(error) => Err(ChunkError::Invocation(error)),
    }
}

async fn flush_and_seek(
    file: &mut tokio::fs::File,
    written: u64,
) -> std::result::Result<(), TransferFailure> {
    file.flush()
        .await
        .map_err(|error| TransferFailure::Fatal(format!("flushing part file: {error}")))?;
    file.set_len(written)
        .await
        .map_err(|error| TransferFailure::Fatal(format!("truncating part file: {error}")))?;
    file.seek(SeekFrom::Start(written))
        .await
        .map_err(|error| TransferFailure::Fatal(format!("seeking part file: {error}")))?;
    Ok(())
}

/// Write one complete chunk at its exact offset, truncating a partial write
/// back to the start of that chunk so the file never grows past a valid prefix.
async fn write_chunk_at(
    file: &mut tokio::fs::File,
    offset: u64,
    data: &[u8],
) -> std::result::Result<(), TransferFailure> {
    if let Err(error) = file.seek(SeekFrom::Start(offset)).await {
        let _ = file.flush().await;
        return Err(TransferFailure::Fatal(format!(
            "seeking part file: {error}"
        )));
    }
    if let Err(error) = file.write_all(data).await {
        let _ = file.flush().await;
        let _ = file.set_len(offset).await;
        return Err(TransferFailure::Fatal(format!(
            "writing part file: {error}"
        )));
    }
    Ok(())
}

/// Transfer `[keep, declared)` into `part` with up to N requests in flight.
///
/// `keep` must be the already-aligned `.part` prefix chosen by `plan_part`.
/// Only complete chunks are written, and only in contiguous order, so an error
/// leaves `part` at a valid prefix instead of a file with holes.
pub(super) async fn transfer_to_part(
    downloads: &DownloadPool,
    cfg: &Config,
    media: &Media,
    part: &Path,
    declared: i64,
    keep: u64,
    attempt: u32,
    max_attempts: u32,
) -> std::result::Result<(), TransferFailure> {
    let part_size = part_size_bytes(cfg);
    if !valid_part_size(part_size) {
        return Err(TransferFailure::Unavailable(format!(
            "invalid PARALLEL_DOWNLOAD_PART_SIZE_KB={}",
            cfg.parallel_download_part_size_kb
        )));
    }
    if declared <= 0 {
        return Err(TransferFailure::Fatal(
            "parallel download needs a declared positive size".to_string(),
        ));
    }
    let file_size = declared as u64;
    let part_size = part_size as u64;
    if keep > file_size {
        return Err(TransferFailure::Fatal(format!(
            "part prefix {keep} exceeds declared size {file_size}"
        )));
    }
    if keep % part_size != 0 {
        return Err(TransferFailure::Fatal(format!(
            "part prefix {keep} is not aligned to part size {part_size}"
        )));
    }
    let connections = connections(downloads);
    if connections < 2 || downloads.workers().len() < connections {
        return Err(TransferFailure::Unavailable(format!(
            "parallel download needs at least 2 real sender connections, got {}",
            downloads.workers().len()
        )));
    }
    let timeout = attempt_timeout(cfg.download_timeout_seconds);
    let threshold = cfg.media_flood_sleep_threshold;
    let max_wait = cfg.max_flood_wait_seconds;
    let mut planned = chunk_plan(file_size, part_size, keep);
    if !verify_coverage(&planned, file_size, keep) {
        return Err(TransferFailure::Unavailable(format!(
            "chunk plan does not tile [{keep}, {file_size})"
        )));
    }
    let mut next_chunk = 0usize;

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(part)
        .await
        .map_err(|error| TransferFailure::Fatal(format!("opening {}: {error}", part.display())))?;
    file.set_len(keep)
        .await
        .map_err(|error| TransferFailure::Fatal(format!("truncating part file: {error}")))?;
    file.seek(SeekFrom::Start(keep))
        .await
        .map_err(|error| TransferFailure::Fatal(format!("seeking part file: {error}")))?;

    let mut written = keep;
    let mut pending: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut window: FuturesUnordered<ChunkFuture> = FuturesUnordered::new();

    loop {
        while next_chunk < planned.len()
            && can_schedule(
                window.len(),
                pending.len(),
                connections,
                planned[next_chunk].offset,
                written,
                part_size,
            )
        {
            let chunk = planned[next_chunk];
            next_chunk += 1;
            let slot = worker_index(chunk.offset, part_size, connections);
            let client = downloads.workers().get(slot).cloned().ok_or_else(|| {
                TransferFailure::Fatal(format!(
                    "no media sender for chunk slot {slot}/{connections}"
                ))
            })?;
            let media = media.clone();
            window.push(Box::pin(async move {
                (
                    chunk.offset,
                    fetch_chunk(client, media, chunk.offset, part_size, chunk.len, timeout).await,
                )
            }));
            // The budget includes both in-flight and buffered chunks; the
            // `can_schedule` guard must keep this invariant on every push.
            debug_assert!(window.len() + pending.len() <= connections);
        }

        if written >= file_size {
            break;
        }
        let Some((offset, outcome)) = window.next().await else {
            let _ = file.flush().await;
            return Err(TransferFailure::Unavailable(format!(
                "parallel window ended at byte {written} of {file_size}"
            )));
        };

        match outcome {
            Ok(data) => {
                // The chunk at `written` is consumed immediately; only genuinely
                // out-of-order completions enter `pending`. This keeps
                // `pending.len() <= connections - 1` even at the instant the
                // head chunk arrives.
                if offset == written {
                    write_chunk_at(&mut file, written, &data).await?;
                    written += data.len() as u64;
                } else {
                    pending.insert(offset, data);
                }
                while let Some(data) = pending.remove(&written) {
                    write_chunk_at(&mut file, written, &data).await?;
                    written += data.len() as u64;
                }
                debug_assert!(pending.len() < connections);
            }
            Err(ChunkError::Timeout(limit)) => {
                let _ = file.flush().await;
                return Err(TransferFailure::Timeout(format!(
                    "no chunk within {limit:?} at offset {offset}"
                )));
            }
            Err(ChunkError::BadShape { expected, actual }) => {
                let _ = file.flush().await;
                return Err(TransferFailure::Unavailable(format!(
                    "chunk at offset {offset} returned {actual} bytes, expected {expected}"
                )));
            }
            Err(ChunkError::Invocation(error)) => {
                let flood_seconds = grammers_rpc_flood_seconds(&error);
                if let Some(seconds) = flood_seconds {
                    let decision =
                        flood_decision(seconds, threshold, max_wait, attempt, max_attempts);
                    match decision {
                        FloodDecision::Stop => {
                            let _ = file.flush().await;
                            return Err(TransferFailure::FloodStop(format!(
                                "FloodWait of {seconds}s (threshold {threshold}s, max {max_wait}s, \
                                 attempt {attempt}/{max_attempts})"
                            )));
                        }
                        FloodDecision::Retry => {
                            let _ = file.flush().await;
                            return Err(TransferFailure::FloodRetry {
                                seconds,
                                reason: format!(
                                    "FloodWait of {seconds}s above the {threshold}s in-request threshold"
                                ),
                            });
                        }
                        FloodDecision::Absorb => {
                            // Same in-request absorption as the single-stream path:
                            // flush the valid prefix, sleep, reopen the window from
                            // `written` without spending an attempt.
                            flush_and_seek(&mut file, written).await?;
                            pending.clear();
                            window = FuturesUnordered::new();
                            planned = chunk_plan(file_size, part_size, written);
                            if !verify_coverage(&planned, file_size, written) {
                                return Err(TransferFailure::Fatal(format!(
                                    "chunk plan does not tile [{written}, {file_size})"
                                )));
                            }
                            next_chunk = 0;
                            tracing::warn!(
                                "Media FloodWait of {seconds}s absorbed (<= {threshold}s); \
                                 resuming at byte {written}"
                            );
                            tokio::time::sleep(flood_resume_delay(seconds)).await;
                            continue;
                        }
                    }
                }
                let reason = format!("{error}");
                let _ = file.flush().await;
                return Err(if should_refresh(&error) {
                    TransferFailure::Refresh(reason)
                } else if sender_unavailable(&error) {
                    TransferFailure::Unavailable(format!("sender connection unavailable: {reason}"))
                } else {
                    TransferFailure::Fatal(reason)
                });
            }
        }
    }

    if !pending.is_empty() || written != file_size {
        let _ = file.flush().await;
        return Err(TransferFailure::Unavailable(format!(
            "parallel coverage incomplete: {written} of {file_size} bytes, \
             {} chunk(s) buffered",
            pending.len()
        )));
    }
    file.flush()
        .await
        .map_err(|error| TransferFailure::Fatal(format!("flushing part file: {error}")))?;
    drop(file);
    Ok(())
}

/// `connection::flood_wait_seconds` reaches through grammers' io wrapper too.
fn grammers_rpc_flood_seconds(error: &InvocationError) -> Option<u64> {
    let rpc = crate::telegram::connection::rpc_error_in_chain(error)?;
    crate::telegram::connection::flood_wait_seconds(&InvocationError::Rpc(rpc.clone()))
}

/// A dedicated sender that cannot even carry a request (dead socket, dropped
/// pool, unknown DC, transport limit). Falling back to the primary single
/// stream is the safe response, matching Python's `ParallelDownloadUnavailable`.
fn sender_unavailable(error: &InvocationError) -> bool {
    // grammers sometimes wraps an RPC error inside `Io`; let refresh/FLOOD
    // classification inspect that inner error instead of dropping the sender.
    if crate::telegram::connection::rpc_error_in_chain(error).is_some() {
        return false;
    }
    matches!(
        error,
        InvocationError::Io(_)
            | InvocationError::Dropped(_)
            | InvocationError::InvalidDc
            | InvocationError::Transport(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_size_matches_telegram_get_file_constraints() {
        for valid in [4096, 8192, 16384, 32768, 65536, 131072, 262144, 524288] {
            assert!(valid_part_size(valid), "{valid} should be valid");
        }
        for invalid in [0, -4096, 1024, 4097, 6144, 524289, 1_048_576] {
            assert!(!valid_part_size(invalid), "{invalid} should be invalid");
        }
    }

    #[test]
    fn chunk_plan_tiles_every_byte_once() {
        for file_size in [1u64, 4095, 4096, 524_288, 524_289, 20 * 1024 * 1024 + 17] {
            for part_size in [4096u64, 65536, 262144, 524288] {
                let chunks = chunk_plan(file_size, part_size, 0);
                assert!(
                    verify_coverage(&chunks, file_size, 0),
                    "size {file_size} part {part_size}"
                );
                // A resumed plan must also tile exactly from `keep`.
                let keep = (file_size / 2 / part_size) * part_size;
                let resumed = chunk_plan(file_size, part_size, keep);
                assert!(
                    verify_coverage(&resumed, file_size, keep),
                    "resume size {file_size} part {part_size} keep {keep}"
                );
            }
        }
        assert!(chunk_plan(0, 4096, 0).is_empty());
        assert!(chunk_plan(1024, 4096, 1024).is_empty());
    }

    #[test]
    fn coverage_rejects_gaps_overlaps_and_short_files() {
        let good = [Chunk { offset: 0, len: 4 }, Chunk { offset: 4, len: 4 }];
        assert!(verify_coverage(&good, 8, 0));

        let gap = [Chunk { offset: 0, len: 4 }, Chunk { offset: 8, len: 4 }];
        assert!(!verify_coverage(&gap, 12, 0));

        let overlap = [Chunk { offset: 0, len: 4 }, Chunk { offset: 2, len: 4 }];
        assert!(!verify_coverage(&overlap, 6, 0));

        let short = [Chunk { offset: 0, len: 4 }];
        assert!(!verify_coverage(&short, 8, 0));

        let resumed = [Chunk { offset: 8, len: 4 }];
        assert!(verify_coverage(&resumed, 12, 8));
        assert!(!verify_coverage(&resumed, 12, 0));
    }

    #[test]
    fn first_window_maps_each_chunk_to_a_distinct_real_sender() {
        let part = 512 * 1024u64;
        for workers in 2..=8usize {
            let slots: Vec<usize> = (0..workers)
                .map(|i| worker_index(i as u64 * part, part, workers))
                .collect();
            let mut sorted = slots.clone();
            sorted.sort_unstable();
            assert_eq!(
                sorted,
                (0..workers).collect::<Vec<_>>(),
                "workers={workers} slots={slots:?}"
            );
            // A resumed transfer keeps the same static owner per chunk.
            assert_eq!(worker_index(workers as u64 * part, part, workers), 0);
        }
    }

    #[test]
    fn worker_index_is_stable_for_partial_last_chunk_and_zero_guards() {
        let part = 256 * 1024u64;
        assert_eq!(worker_index(0, part, 4), 0);
        assert_eq!(worker_index(part, part, 4), 1);
        assert_eq!(worker_index(7 * part, part, 3), 1);
        assert_eq!(worker_index(7 * part + 123, part, 3), 1);
        assert_eq!(worker_index(123, 0, 4), 0);
        assert_eq!(worker_index(123, part, 0), 0);
    }

    #[test]
    fn synthetic_run_never_puts_two_chunks_on_one_sender() {
        // Deterministic scheduler simulation: 40 chunks, 4 real senders, with a
        // deliberately slow head chunk so followers complete and buffer out of
        // order. Every scheduling step must keep at most one chunk per sender.
        let workers = 4usize;
        let part = 512 * 1024u64;
        let file_size = 40 * part;
        let plan = chunk_plan(file_size, part, 0);
        let mut window: Vec<usize> = Vec::new();
        let mut pending: Vec<usize> = Vec::new();
        let mut written = 0u64;
        let mut next = 0usize;
        let mut ticks = 0usize;

        loop {
            while next < plan.len()
                && can_schedule(
                    window.len(),
                    pending.len(),
                    workers,
                    plan[next].offset,
                    written,
                    part,
                )
            {
                let mut slots: Vec<usize> = window
                    .iter()
                    .chain(pending.iter())
                    .map(|index| worker_index(plan[*index].offset, part, workers))
                    .collect();
                slots.push(worker_index(plan[next].offset, part, workers));
                slots.sort_unstable();
                let unique = {
                    let mut copy = slots.clone();
                    copy.dedup();
                    copy.len()
                };
                assert_eq!(unique, slots.len(), "two chunks on one sender: {slots:?}");
                window.push(next);
                next += 1;
            }

            if window.is_empty() && pending.is_empty() {
                break;
            }

            // Complete a follower first (worst case for the head), otherwise
            // complete the contiguous head and drain whatever is ready.
            let position = if window.len() > 1 { 1 } else { 0 };
            let index = window.remove(position);
            if plan[index].offset == written {
                written += plan[index].len as u64;
                while let Some(position) = pending
                    .iter()
                    .position(|candidate| plan[*candidate].offset == written)
                {
                    let candidate = pending.remove(position);
                    written += plan[candidate].len as u64;
                }
            } else {
                pending.push(index);
            }

            ticks += 1;
            assert!(ticks < 10_000, "scheduler did not converge");
        }

        assert_eq!(written, file_size);
        assert_eq!(next, plan.len());
    }

    #[test]
    fn scheduling_budget_caps_in_flight_plus_buffered_chunks() {
        let connections = 4usize;
        let part = 512 * 1024u64;

        // Empty transfer: the first four window slots are schedulable, the
        // fifth is outside the fixed read-ahead window.
        assert!(can_schedule(0, 0, connections, 0, 0, part));
        assert!(can_schedule(0, 0, connections, 3 * part, 0, part));
        assert!(!can_schedule(0, 0, connections, 4 * part, 0, part));
        assert!(!can_schedule(0, 4, connections, 0, 0, part));
        assert!(!can_schedule(4, 0, connections, 4 * part, 0, part));

        // One slow head chunk in flight + two later chunks buffered: there is
        // one more slot; a third buffered chunk fills the budget.
        assert!(can_schedule(1, 2, connections, 3 * part, 0, part));
        assert!(!can_schedule(1, 3, connections, 3 * part, 0, part));
        assert!(!can_schedule(1, 3, connections, 4 * part, 0, part));

        // As `written` advances, the read-ahead window follows it.
        assert!(can_schedule(0, 0, connections, 5 * part, 2 * part, part));
        assert!(!can_schedule(0, 0, connections, 6 * part, 2 * part, part));
    }

    #[test]
    fn slow_head_buffers_at_most_connections_minus_one_chunks() {
        let connections = 4usize;
        let part = 512 * 1024u64;

        // Worst case: the chunk at `written` never completes, so every later
        // completion is buffered. The scheduler must stop after N-1 buffered
        // followers even though the window still has room for them.
        let mut buffered = 0usize;
        let mut next_offset = part;
        while can_schedule(1, buffered, connections, next_offset, 0, part) {
            buffered += 1;
            next_offset += part;
        }
        assert_eq!(buffered, connections - 1);
        assert!(!can_schedule(
            1,
            buffered,
            connections,
            next_offset,
            0,
            part
        ));

        // Memory bound in bytes: (connections - 1) * part_size.
        let peak = buffered as u64 * part;
        assert_eq!(peak, (connections as u64 - 1) * part);
    }

    #[test]
    fn gate_requires_enabled_probe_and_size_threshold() {
        let min = 20 * 1024 * 1024;
        assert!(gate(true, true, min, min));
        assert!(gate(true, true, min + 1, min));
        assert!(!gate(false, true, min, min));
        assert!(!gate(true, false, min, min));
        assert!(!gate(true, true, min - 1, min));
    }

    #[test]
    fn probe_rejects_invalid_part_size_or_too_few_connections() {
        assert!(probe_usable(512, 4));
        assert!(probe_usable(256, 2));
        assert!(!probe_usable(100, 4));
        assert!(!probe_usable(512, 1));
        assert!(!probe_usable(512, 20));
    }

    #[test]
    fn one_probe_failure_disables_the_run_without_retrying() {
        let state = AtomicBool::new(false);
        assert!(probe_with(&state, 512, 4));
        assert!(!state.load(Ordering::Relaxed));

        // First structural failure latches; a later valid config stays disabled.
        assert!(!probe_with(&state, 100, 4));
        assert!(state.load(Ordering::Relaxed));
        assert!(!probe_with(&state, 512, 4));
        assert!(state.load(Ordering::Relaxed));
    }

    #[test]
    fn parallel_and_single_stream_share_the_flood_decision_table() {
        let (threshold, max_wait, max_attempts) = (60, 3600, 3);
        assert_eq!(
            flood_decision(30, threshold, max_wait, 1, max_attempts),
            FloodDecision::Absorb
        );
        assert_eq!(
            flood_decision(120, threshold, max_wait, 1, max_attempts),
            FloodDecision::Retry
        );
        assert_eq!(
            flood_decision(120, threshold, max_wait, max_attempts, max_attempts),
            FloodDecision::Stop
        );
        assert_eq!(
            flood_decision(4000, threshold, max_wait, 1, max_attempts),
            FloodDecision::Stop
        );
    }

    #[test]
    fn io_wrapped_flood_is_classified_like_the_single_stream_path() {
        use grammers_client::sender::RpcError;

        let rpc = RpcError {
            code: 420,
            name: "FLOOD_WAIT".to_string(),
            value: Some(30),
            caused_by: None,
        };
        let wrapped = InvocationError::Io(std::io::Error::other(InvocationError::Rpc(rpc)));
        assert_eq!(grammers_rpc_flood_seconds(&wrapped), Some(30));
        assert_eq!(
            grammers_rpc_flood_seconds(&InvocationError::Io(std::io::Error::other("reset"))),
            None
        );
    }

    #[test]
    fn dead_sender_falls_back_instead_of_masking_a_refresh_error() {
        use grammers_client::sender::RpcError;

        let io = InvocationError::Io(std::io::Error::other("connection reset"));
        assert!(sender_unavailable(&io));
        assert!(sender_unavailable(&InvocationError::Dropped("pool gone")));
        assert!(sender_unavailable(&InvocationError::InvalidDc));
        assert!(!sender_unavailable(&InvocationError::Io(
            std::io::Error::other(InvocationError::Rpc(RpcError {
                code: 400,
                name: "FILE_REFERENCE_EXPIRED".to_string(),
                value: None,
                caused_by: None,
            }))
        )));
    }

    #[tokio::test]
    async fn failure_truncates_part_back_to_the_completed_prefix() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "t2-parallel-part-{}-{}.tmp",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);

        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)
            .await
            .expect("create part");
        for byte in 1u8..=8 {
            file.write_all(&[byte]).await.expect("write part");
        }
        file.flush().await.expect("flush part");

        // Only bytes 0..4 are a complete chunk; a failure must drop 4..8.
        flush_and_seek(&mut file, 4).await.expect("truncate");
        drop(file);
        assert_eq!(std::fs::metadata(&path).expect("stat").len(), 4);
        let content = std::fs::read(&path).expect("read");
        assert_eq!(content, vec![1, 2, 3, 4]);

        // A later resume starts exactly at the kept prefix.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("append")
            .write_all(&[5, 6])
            .expect("append bytes");
        assert_eq!(std::fs::metadata(&path).expect("stat").len(), 6);
        let kept = 4;
        let chunks = chunk_plan(10, 2, kept);
        assert!(verify_coverage(&chunks, 10, kept));

        let _ = std::fs::remove_file(&path);
    }
}
