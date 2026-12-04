"""On-demand thumbnail generation with disk caching.

Generates WebP thumbnails at whitelisted sizes, stored under
{cache_dir}/{size}/{folder}/{stem}.webp.
Pillow runs in a thread executor to avoid blocking the async event loop.

The cache directory is separate from the media root so thumbnails work
even when the media volume is mounted read-only.
"""

import asyncio
import hashlib
import logging
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from PIL import Image

from ..message_utils import describe_exception
from .media_utils import IMAGE_EXTENSIONS, THUMBNAIL_EXTENSIONS, VIDEO_EXTENSIONS, legacy_folder_alternates

logger = logging.getLogger(__name__)

# Limit decompression to prevent pixel-bomb OOM attacks (~50 megapixels)
Image.MAX_IMAGE_PIXELS = 50_000_000

THUMBNAIL_SIZE = 320
ALLOWED_SIZES: set[int] = {200, THUMBNAIL_SIZE, 400}
WEBP_QUALITY = 80
_MAX_SOURCE_BYTES = 50 * 1024 * 1024  # 50 MB
# Peak decode memory is set by pixel count, not by compressed size, so the byte
# gate above cannot bound it: a 12000x8000 PNG of flat colour is under 300 KB on
# disk and still costs ~390 MB to decode (Pillow holds ~4 bytes per pixel while
# resizing). Image.MAX_IMAGE_PIXELS is no help either -- Pillow only raises above
# TWICE that value, so everything up to 100 MP proceeds after a warning nobody
# reads. 25 MP caps what a single decode may cost, and the Semaphore(8) below
# caps how many decodes run at once, so peak thumbnail memory stays a small
# multiple of one capped decode instead of growing with request count -- and
# the cap still covers every Telegram-compressed photo and ordinary camera
# image. The image lane compares this against the size the image header
# declares, before draft() runs (see _generate_sync); the video lane passes it
# to ffmpeg as -max_pixels so the decoder itself refuses an oversized frame.
_MAX_SOURCE_PIXELS = 25_000_000

_IMAGE_EXTENSIONS: set[str] = {f".{ext}" for ext in IMAGE_EXTENSIONS}
_VIDEO_EXTENSIONS: set[str] = {f".{ext}" for ext in VIDEO_EXTENSIONS}

# Limit concurrent thumbnail generations to cap peak memory (see _MAX_SOURCE_PIXELS)
_generation_semaphore = asyncio.Semaphore(8)
# Video thumbnails are heavier (ffmpeg subprocess) — lower concurrency limit
_video_semaphore = asyncio.Semaphore(2)

_DEFAULT_CACHE_DIR = "/tmp/telegram-archive-thumbs"

# Remember recent generation failures. Nothing is written when generation fails,
# so without this an undecodable video re-runs ffmpeg (up to two 15s subprocess
# attempts, holding one of only two video slots) on every single request, for
# every viewer, forever. Time-bounded rather than permanent so a truncated
# download that later completes -- or a media volume that was briefly away --
# recovers on its own.
_FAILURE_TTL_SECONDS = 300.0
_MAX_FAILURE_ENTRIES = 1024
_recent_failures: dict[tuple[int, str], float] = {}

# Collapse duplicate concurrent generations: a cold gallery grid (or a reload
# during first render) fires many requests for the same missing thumbnail, and
# each one would decode the same source again — the semaphore caps how many run
# at once, not how many run. The first request generates; every concurrent
# duplicate waits on the same per-destination lock and then finds the finished
# file (or the cached failure). Entries are removed as soon as the generation
# settles, so the dict stays bounded by in-flight distinct thumbnails.
_inflight_tasks: dict[str, asyncio.Task] = {}


def _failure_cached(key: tuple[int, str]) -> bool:
    """True when this (size, source) failed recently enough to skip retrying."""
    expires_at = _recent_failures.get(key)
    if expires_at is None:
        return False
    if expires_at <= time.monotonic():
        _recent_failures.pop(key, None)
        return False
    return True


def _record_failure(key: tuple[int, str]) -> None:
    """Remember a failed generation for _FAILURE_TTL_SECONDS."""
    now = time.monotonic()
    if len(_recent_failures) >= _MAX_FAILURE_ENTRIES:
        for stale in [k for k, expires_at in _recent_failures.items() if expires_at <= now]:
            del _recent_failures[stale]
        if len(_recent_failures) >= _MAX_FAILURE_ENTRIES:
            # Dropping entries only costs a regeneration, never correctness.
            _recent_failures.clear()
    _recent_failures[key] = now + _FAILURE_TTL_SECONDS


def _save_webp_atomic(img: Image.Image, dest: Path) -> None:
    """Write the WebP through a temp file in dest's directory, then os.replace().

    Pillow streams straight into whatever path it is given, so writing to the
    cache path directly makes a half-written file visible to any concurrent
    request -- dest.exists() is the only completeness check there is, and the
    browser would store the truncated file with its ETag and reuse it on every
    304 until the file changes. os.replace() is atomic, so the cache path only
    ever appears fully written.
    """
    # Short fixed prefix: media names are already near the filesystem's
    # per-component byte budget, so embedding one here could overflow it.
    fd, tmp_name = tempfile.mkstemp(dir=dest.parent, prefix=".thumb-", suffix=".tmp")
    os.close(fd)
    tmp_path = Path(tmp_name)
    try:
        img.save(tmp_path, "WEBP", quality=WEBP_QUALITY)
        os.replace(tmp_path, dest)
    finally:
        tmp_path.unlink(missing_ok=True)


def resolve_cache_dir(media_root: Path | None) -> Path:
    """Determine the thumbnail cache directory.

    Priority: THUMBNAIL_CACHE_DIR env > {media_root}/.thumbs (if writable) > /tmp fallback.
    """
    env_dir = os.environ.get("THUMBNAIL_CACHE_DIR")
    if env_dir:
        p = Path(env_dir)
        p.mkdir(parents=True, exist_ok=True)
        return p

    if media_root:
        candidate = media_root / ".thumbs"
        try:
            candidate.mkdir(parents=True, exist_ok=True)
            # Verify actual write access (dir may exist on a read-only mount)
            probe = candidate / ".write_test"
            probe.touch()
            probe.unlink()
            return candidate
        except OSError:
            pass

    p = Path(_DEFAULT_CACHE_DIR)
    p.mkdir(parents=True, exist_ok=True)
    return p


def _is_image(filename: str) -> bool:
    return Path(filename).suffix.lower() in _IMAGE_EXTENSIONS


def _is_video(filename: str) -> bool:
    return Path(filename).suffix.lower() in _VIDEO_EXTENSIONS


_FFMPEG_AVAILABLE: bool | None = None


def _check_ffmpeg() -> bool:
    global _FFMPEG_AVAILABLE
    if _FFMPEG_AVAILABLE is None:
        _FFMPEG_AVAILABLE = shutil.which("ffmpeg") is not None
    return _FFMPEG_AVAILABLE


def _generate_video_sync(source: Path, dest: Path, size: int) -> bool:
    """Extract a frame from video and create thumbnail — blocking."""
    # No byte gate here, unlike the image lane: ffmpeg seeks with -ss before
    # -i, so it reads the index and the frames around the seek point, never
    # the whole file (a 256 MB clip with its index at the end took 0.07 s,
    # the same as a 60 MB one). The old gate
    # at 200 MB answered 404 for every larger video (#578). -max_pixels bounds
    # the decode and the timeout bounds the run.
    try:
        if not _check_ffmpeg():
            logger.debug("ffmpeg not available for video thumbnails")
            return False
        dest.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(suffix=".jpg", delete=False) as tmp:
            tmp_path = tmp.name
        try:
            # Try at 1s first; fall back to first frame for very short videos
            for seek_time in ("00:00:01", "00:00:00"):
                result = subprocess.run(
                    [
                        "ffmpeg",
                        "-y",
                        # The lane is chosen by the sender-controlled filename
                        # extension, and the byte gate above cannot see pixel
                        # cost, so a 96 MP still renamed .mp4 would otherwise
                        # drive ffmpeg's decoder to allocate a ~675 MB frame.
                        # -max_pixels makes the decoder refuse any frame over
                        # the cap (exit non-zero at ~16 MB, handled below),
                        # which bounds the child for both crafted stills and
                        # genuinely oversized video streams; ordinary videos
                        # decode normally.
                        "-max_pixels",
                        str(_MAX_SOURCE_PIXELS),
                        "-ss",
                        seek_time,
                        "-i",
                        str(source),
                        "-frames:v",
                        "1",
                        "-vf",
                        f"scale={size}:{size}:force_original_aspect_ratio=decrease",
                        tmp_path,
                    ],
                    capture_output=True,
                    timeout=15,
                )
                if result.returncode == 0 and Path(tmp_path).stat().st_size > 0:
                    break
            else:
                return False
            with Image.open(tmp_path) as img:
                _save_webp_atomic(img, dest)
            return True
        finally:
            Path(tmp_path).unlink(missing_ok=True)
    except Exception as e:
        logger.warning("Video thumbnail generation failed: %s", describe_exception(e))
        return False


def _thumb_filename(filename: str) -> str:
    # The original extension distinguishes media such as clip.jpg and clip.mp4.
    name = Path(filename).name
    encoded = os.fsencode(name)
    if len(encoded) + len(".webp") > 255:
        name = hashlib.sha256(encoded).hexdigest()
    return f"{name}.webp"


def _thumb_path(media_root: Path, size: int, folder: str, filename: str) -> Path:
    name = _thumb_filename(filename) if size == THUMBNAIL_SIZE else f"{Path(filename).stem}.webp"
    return media_root / ".thumbs" / str(size) / folder / name


def _legacy_still_is_unambiguous(folder: Path, filename: str) -> bool:
    """A legacy cache keyed by stem cannot distinguish two media with that stem."""
    prefix = f"{Path(filename).stem}."
    try:
        with os.scandir(folder) as entries:
            return not any(
                entry.name != filename
                and entry.name.startswith(prefix)
                and entry.name[len(prefix) :].lower() in THUMBNAIL_EXTENSIONS
                for entry in entries
            )
    except OSError:
        return False


def _resize_legacy_thumb_sync(source: Path, dest: Path, size: int) -> bool:
    """Downscale a pre-320 cache file instead of decoding the media again."""
    try:
        dest.parent.mkdir(parents=True, exist_ok=True)
        with Image.open(source) as img:
            img.thumbnail((size, size), Image.LANCZOS)
            _save_webp_atomic(img, dest)
        return True
    except Exception as e:
        logger.debug("Legacy thumbnail resize failed: %s", describe_exception(e))
        return False


def _generate_sync(source: Path, dest: Path, size: int) -> bool:
    """Blocking thumbnail generation -- meant for run_in_executor."""
    try:
        if source.stat().st_size > _MAX_SOURCE_BYTES:
            logger.warning("Source too large for thumbnail (%d bytes)", source.stat().st_size)
            return False
        dest.parent.mkdir(parents=True, exist_ok=True)
        with Image.open(source) as img:
            # Image.open() parses only the header, so nothing is decoded yet and
            # img.size is the size the file declares. Gate on that, for every
            # format, BEFORE draft(): draft() rewrites img.size to a reduced scale
            # that not every JPEG actually decodes at, so the drafted size can
            # understate what the decode really costs.
            pixels = img.size[0] * img.size[1]
            if pixels > _MAX_SOURCE_PIXELS:
                logger.warning("Source too large for thumbnail (%d pixels)", pixels)
                return False
            # Under the cap, draft() still spares a baseline JPEG its full-size
            # decode; size * 2 asks for the reduction thumbnail()'s reducing_gap would.
            img.draft(None, (size * 2, size * 2))
            img.thumbnail((size, size), Image.LANCZOS)
            _save_webp_atomic(img, dest)
        return True
    except Exception as e:
        logger.warning("Thumbnail generation failed: %s", describe_exception(e))
        return False


async def ensure_thumbnail(
    media_root: Path, size: int, folder: str, filename: str, *, cache_dir: Path | None = None, generate: bool = True
) -> tuple[Path, str] | None:
    """Return (thumb_path, resolved_folder) or None.

    resolved_folder is the actual folder the source was found in (may differ
    from the requested folder due to legacy ID fallback). Callers use this
    for ACL enforcement on the resolved path.

    When cache_dir is provided, thumbnails are written there instead of
    under {media_root}/.thumbs/ — this supports read-only media volumes.

    The 200 and 400 URL sizes are aliases for the 320 cache.
    With ``generate=False``, reuse an existing thumbnail, including a legacy
    video still, without writing to the cache.
    """
    if size not in ALLOWED_SIZES:
        return None

    is_img = _is_image(filename)
    is_vid = _is_video(filename)
    if not is_img and not is_vid:
        return None

    # Path traversal protection: resolve symlinks and "..", then require the
    # result to sit inside its root. The checks are written as os.path.realpath
    # plus str.startswith, inline, because that is the form CodeQL's
    # py/path-injection query recognises; it does not model Path.resolve() and
    # Path.is_relative_to(), so it kept reporting this function. Both sides end
    # in a separator, so the root itself still passes (as with is_relative_to)
    # and a sibling such as "media-evil" next to "media" does not. Path() drops
    # that trailing separator again.
    media_root_prefix = os.path.join(os.path.realpath(media_root), "")

    source_str = os.path.join(os.path.realpath(os.path.join(media_root, folder, filename)), "")
    if not source_str.startswith(media_root_prefix):
        return None
    source = Path(source_str)

    # Same layout as _thumb_path, under cache_dir when one is given.
    thumbs_root = cache_dir if cache_dir else media_root / ".thumbs"
    thumbs_root_prefix = os.path.join(os.path.realpath(thumbs_root), "")
    dest_str = os.path.join(
        os.path.realpath(os.path.join(thumbs_root, str(THUMBNAIL_SIZE), folder, _thumb_filename(filename))), ""
    )
    if not dest_str.startswith(thumbs_root_prefix):
        return None
    dest = Path(dest_str)

    resolved_folder = folder

    if dest.exists():
        return dest, resolved_folder
    if not generate and not is_vid:
        return None

    if not source.exists():
        alt_folders = legacy_folder_alternates(folder)
        found = False
        for alt in alt_folders:
            try:
                alt_str = os.path.join(os.path.realpath(os.path.join(media_root, alt, filename)), "")
                if not alt_str.startswith(media_root_prefix):
                    continue
                alt_source = Path(alt_str)
                if alt_source.exists():
                    logger.debug("Thumbnail legacy fallback resolved via alternate folder")
                    source = alt_source
                    resolved_folder = alt
                    found = True
                    break
            except OSError, RuntimeError:
                continue
        if not found:
            return None

    # Only migrate video stills. The 200 cache is too small, and the
    # stem-based 400 cache could belong to another file with the same stem.
    legacy_400 = None
    if is_vid:
        stem = Path(filename).stem
        legacy_str = os.path.join(os.path.realpath(os.path.join(thumbs_root, "400", folder, f"{stem}.webp")), "")
        folder_str = os.path.join(os.path.realpath(os.path.join(media_root, resolved_folder)), "")
        if legacy_str.startswith(thumbs_root_prefix) and folder_str.startswith(media_root_prefix):
            legacy = Path(legacy_str)
            if legacy.is_file() and await asyncio.to_thread(_legacy_still_is_unambiguous, Path(folder_str), filename):
                legacy_400 = legacy
    if not generate:
        return (legacy_400, resolved_folder) if legacy_400 else None

    failure_key = (THUMBNAIL_SIZE, str(source))
    if _failure_cached(failure_key):
        return None

    dest_key = str(dest)
    # ONE generation task per destination, shared by every concurrent caller.
    # The work runs in its own task so no waiter's cancellation can reach it
    # (a lock-based version had exactly that hole: a cancelled waiter popped
    # the map entry while the owner still generated, letting the next request
    # start a duplicate — and cancelling mid-executor released the semaphore
    # while the worker thread kept decoding). The entry is removed only when
    # the task settles, by the task's own done-callback.
    task = _inflight_tasks.get(dest_key)
    if task is None:
        task = asyncio.create_task(_generate_shared(source, dest, THUMBNAIL_SIZE, is_vid, failure_key, legacy_400))
        _inflight_tasks[dest_key] = task
        task.add_done_callback(lambda _t, key=dest_key: _inflight_tasks.pop(key, None))
    # shield: cancelling a waiter stops the WAIT, never the shared work.
    ok = await asyncio.shield(task)
    if not ok:
        return None
    return dest, resolved_folder


async def _generate_shared(
    source: Path, dest: Path, size: int, is_vid: bool, failure_key: tuple, legacy_400: Path | None = None
) -> bool:
    """The single shared generation for one destination.

    A duplicate that awaited the task finds the owner's result: the file for
    a success, the failure cache for a failure. Either way the wait replaces
    a second decode of the same source.
    """
    if dest.exists():
        return True
    if _failure_cached(failure_key):
        return False
    loop = asyncio.get_running_loop()
    sem = _video_semaphore if is_vid else _generation_semaphore
    async with sem:
        if legacy_400 is not None:
            if await loop.run_in_executor(None, _resize_legacy_thumb_sync, legacy_400, dest, size):
                return True
        gen_fn = _generate_video_sync if is_vid else _generate_sync
        ok = await loop.run_in_executor(None, gen_fn, source, dest, size)
    if not ok:
        _record_failure(failure_key)
    return ok
