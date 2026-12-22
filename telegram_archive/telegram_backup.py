"""
Main Telegram backup module.
Handles Telegram client connection, message fetching, and incremental backup logic.
"""

import asyncio
import inspect
import json
import logging
import os
import random
import time
from collections.abc import Callable
from contextlib import asynccontextmanager
from datetime import UTC, datetime, timedelta

from telethon import TelegramClient
from telethon.errors import (
    AuthKeyError,
    ChannelPrivateError,
    ChatAdminRequiredError,
    ChatForbiddenError,
    ChatIdInvalidError,
    FileReferenceExpiredError,
    FloodPremiumWaitError,
    FloodWaitError,
    PeerIdInvalidError,
    RPCError,
    UnauthorizedError,
    UserBannedInChannelError,
)
from telethon.tl.types import (
    Channel,
    Chat,
    InputDocumentFileLocation,
    InputPeerChannel,
    InputPeerChat,
    InputPeerSelf,
    InputPeerUser,
    Message,
    MessageActionChannelMigrateFrom,
    MessageActionChatMigrateTo,
    PeerChannel,
    PeerChat,
    PeerUser,
    PhotoSizeProgressive,
    User,
)
from telethon.utils import get_peer_id

from . import LOGIN_DOCS_URL
from .avatar_utils import avatar_photo_id, get_avatar_paths
from .config import AccountConfig, Config, sync_deletions_edits_older_budget, sync_deletions_edits_window
from .custom_emoji import CUSTOM_EMOJI_MAX_ATTEMPTS, CUSTOM_EMOJI_MAX_PER_RUN, fetch_custom_emoji
from .db import DatabaseAdapter, create_adapter
from .db.adapter import archive_has_one_account
from .db.cleaning import is_data_error, log_set_aside, safe_detail, setting_aside
from .db.models import account_metadata_key
from .folder_utils import (
    FolderChat,
    FolderPeers,
    FolderRules,
    resolve_folder_member_ids,
    resolve_include_folder_chat_ids,
)
from .map_preview import fetch_map_preview, map_point, map_preview_stem
from .media_errors import is_media_location_error
from .media_integrity import PRESENT, RESTORED, missing_under_root, repair_media_row, visible_media_root
from .message_utils import (
    MAP_NOT_SERVED_REASON,
    MAP_PREVIEW_TYPES,
    METADATA_ONLY_MEDIA_TYPES,
    PAYLOAD_BACKFILL_TYPES,
    VCARD_MAX_BYTES,
    ShortDownloadError,
    _photo_size_bytes,
    _text_with_entities_to_string,
    account_deleted,
    archived_sender,
    bare_peer_id,
    broken_shared_link_target,
    build_media_filename,
    chat_title_for_log,
    check_complete_download,
    classify_media_type,
    compute_file_hash_async,
    contact_payload_from_vcard,
    declared_document_size,
    describe_exception,
    download_and_shard_media,
    downloadable_media_payload,
    extract_forward_origin,
    extract_media_attributes,
    extract_media_payload,
    extract_media_poll,
    extract_reactions,
    extract_topic_id,
    extract_webpage_preview,
    fallback_media_filename,
    finalize_atomic_download,
    is_map_preview_name,
    is_youtube_preview_video,
    is_youtube_url,
    media_download_allowed,
    media_file_id,
    media_read_date,
    message_edit_hide,
    message_entities,
    message_plain_text,
    message_rich_payload,
    message_seen_at,
    place_copy,
    replace_short_file_or_keep_beside,
    resolve_shared_file_path,
    rich_message_of,
    service_action_type,
    service_message_text,
    short_file_behind,
    utcnow_naive,
)
from .parallel_download import (
    ParallelDownloader,
    ParallelDownloadUnavailable,
    supports_parallel_download,
)
from .session_lock import hold_session_lock_for
from .transcription import drain_transcriptions
from .web.media_utils import resolve_stored_media_path

logger = logging.getLogger(__name__)


def _get_int_env(name: str, default: int) -> int:
    raw = os.getenv(name)
    if raw is None:
        return default
    try:
        return int(raw)
    except ValueError:
        logger.warning("Invalid %s=%r, using default=%d", name, raw, default)
        return default


def _get_float_env(name: str, default: float) -> float:
    raw = os.getenv(name)
    if raw is None:
        return default
    try:
        return float(raw)
    except ValueError:
        logger.warning("Invalid %s=%r, using default=%.1f", name, raw, default)
        return default


MAX_FLOOD_RETRIES = _get_int_env("MAX_FLOOD_RETRIES", 5)
MAX_FLOOD_WAIT_SECONDS = _get_int_env("MAX_FLOOD_WAIT_SECONDS", 3600)
BACKOFF_MIN_SECONDS = _get_float_env("BACKOFF_MIN_SECONDS", 2.0)
BACKOFF_MAX_SECONDS = _get_float_env("BACKOFF_MAX_SECONDS", 300.0)

# Re-sweep flood handling (#224): after a FloodWait the re-sweep pauses (nothing
# sleeps, nothing retries) until the server-requested window plus this margin has
# elapsed, then resumes within the same run. After this many floods in a single
# run the remainder defers outright — repeated floods signal a degraded bucket
# that should be left alone until the next scheduled run.
RESWEEP_FLOOD_RESUME_MARGIN_SECONDS = 2.0
RESWEEP_MAX_FLOODS_PER_RUN = 3
FLOOD_WAIT_LOG_THRESHOLD = _get_int_env("FLOOD_WAIT_LOG_THRESHOLD", 10)
# Bounded re-fetch+retry for transient media errors (expired reference / location
# unavailable). After this many download attempts the item is left for the next
# scheduled backup run instead of being retried indefinitely.
# backfill-details: ids per get_messages call (Telegram's own cap) and the
# pause between two calls, so a long run stays well under the flood limits.
PAYLOAD_BACKFILL_BATCH = 100
PAYLOAD_BACKFILL_PAUSE_SECONDS = 1.0
# backfill-details: map pictures fetched per run and account, one request
# each. The rest are counted as deferred and wait for the next run.
MAP_PREVIEW_BACKFILL_MAX_PER_RUN = 500
MEDIA_REFRESH_MAX_ATTEMPTS = _get_int_env("MEDIA_REFRESH_MAX_ATTEMPTS", 3)
# Upper bound on a single message-refresh round-trip so it can never hang.
MEDIA_REFRESH_TIMEOUT_SECONDS = _get_int_env("MEDIA_REFRESH_TIMEOUT_SECONDS", 120)
# Hard wall-clock bound on the #234 whitelist dialog scan — the count limit alone
# cannot prevent a wedged-connection hang, which is what #95 was about.
WHITELIST_RESOLVE_SWEEP_TIMEOUT_SECONDS = 300
# Bounded retry for a message _process_message cannot handle (#286 follow-up).
# Holding the sync cursor behind a failure is right for a TRANSIENT one, but a
# PERMANENT one would hold it there forever: every later run would re-fetch and
# re-commit the entire tail of that chat — a window that keeps growing — and the
# chat's recorded progress would never advance again. After this many separate
# runs have failed on the SAME message the cursor is allowed past it.
MESSAGE_MAX_PROCESS_ATTEMPTS = 2
# Cap on the ids kept in a chat's give-up record so it cannot grow without bound.
# The running total is stored separately and stays exact.
MESSAGE_GIVE_UP_RECORD_LIMIT = 500
# Bound on the instance-lifetime sender-fingerprint memo (~200 bytes/entry);
# cleared wholesale when exceeded rather than LRU-tracked.
SENDER_CACHE_MAX_ENTRIES = 50_000


def _media_retry_backoff_seconds(attempt: int) -> float:
    """Bounded exponential backoff (+jitter) between media-refresh retries.

    Location errors are transient server-side conditions, so we pause before
    retrying rather than hammering ``upload.GetFile`` (which risks a FloodWait).
    """
    base = min(BACKOFF_MAX_SECONDS, BACKOFF_MIN_SECONDS * (2.0**attempt))
    return base + random.uniform(0.5, 1.5)


def _is_non_retryable_media_op(exc: BaseException) -> bool:
    """Errors the media-download loop handles itself, so ``call_with_flood_retry``
    must re-raise them rather than retry: location errors (the outer loop refreshes
    and backs off) and a per-operation ``TimeoutError`` (the outer loop decides).

    Keeping these out of ``call_with_flood_retry`` also means the per-operation
    timeout never wraps — and so never cancels — its FloodWait sleeps. One
    caveat since #232: floods absorbed inside Telethon by ``absorb_media_floods``
    (up to MEDIA_FLOOD_SLEEP_THRESHOLD seconds each) DO sleep inside the
    per-operation timeout; only above-threshold floods still raise before the
    timeout can cancel them.
    """
    return is_media_location_error(exc) or isinstance(exc, TimeoutError)


# Peak decode memory is set by pixel count, not compressed size, so the byte
# gate in _pre_generate_thumbnail cannot bound it: a 12000x8000 flat-colour PNG
# is well under 1 MB on disk and still costs ~370 MB to decode inside the
# backup process. Image.MAX_IMAGE_PIXELS is no help either -- Pillow only
# refuses above TWICE that value, so everything up to 100 MP proceeds after a
# warning nobody reads. Mirrors _MAX_SOURCE_PIXELS in telegram_archive/web/thumbnails.py;
# keep the two in step.
_MAX_SOURCE_PIXELS = 25_000_000


def _telegram_video_thumb(document) -> object | None:
    """The largest usable server-side thumbnail for a video document."""
    from telethon.tl import types

    thumbs = getattr(document, "thumbs", None) or []
    candidates = [
        thumb
        for thumb in thumbs
        if isinstance(thumb, (types.PhotoSize, types.PhotoSizeProgressive))
        and max(getattr(thumb, "w", 0), getattr(thumb, "h", 0)) >= 200
    ]
    if not candidates:
        return None
    return max(candidates, key=lambda thumb: max(getattr(thumb, "w", 0), getattr(thumb, "h", 0)))


def _video_thumb_cache_path(source_path: str, media_root: str):
    """The 320px cache destination for a stored video."""
    from pathlib import Path

    from telegram_archive.web.thumbnails import _thumb_path

    source = Path(source_path)
    root = Path(media_root)
    try:
        relative = source.relative_to(root)
    except ValueError:
        return None
    folder = str(relative.parent)
    if not folder or folder == ".":
        return None
    return _thumb_path(root, 320, folder, source.name)


def _write_telegram_thumb_webp(data: bytes, dest320) -> None:
    """Decode Telegram's JPEG/WebP thumb and write the 320px WebP cache."""
    import io

    from PIL import Image

    from telegram_archive.web.thumbnails import _save_webp_atomic

    dest320.parent.mkdir(parents=True, exist_ok=True)
    with Image.open(io.BytesIO(data)) as img:
        img.load()
        if img.mode not in ("RGB", "RGBA"):
            img = img.convert("RGB")
        img.thumbnail((320, 320), Image.LANCZOS)
        _save_webp_atomic(img, dest320)


async def _cache_telegram_video_thumb(client, message, source_path: str, media_root: str, media_type: str) -> bool:
    """Try Telegram's own 320px thumbnail before generating one locally.

    The official apps show the server's document thumb. Downloading that
    small file is cheaper than decoding the video, and it is the frame the
    sender saw. A missing, too-small, stripped or unreachable thumb is not
    an error: the caller immediately falls back to the local 320px still.
    """
    if media_type not in ("video", "animation", "video_note"):
        return False
    try:
        payload = downloadable_media_payload(getattr(message, "media", None))
        document = getattr(payload, "document", None)
        if document is None:
            return False
        thumb = _telegram_video_thumb(document)
        if thumb is None:
            return False
        dest320 = _video_thumb_cache_path(source_path, media_root)
        if dest320 is None:
            return False
        if dest320.exists():
            return True
        if isinstance(thumb, PhotoSizeProgressive):
            # Telethon's document helper expects a scalar .size. Progressive
            # sizes carry byte offsets instead, with the full size last.
            data = await client.download_file(
                InputDocumentFileLocation(
                    id=document.id,
                    access_hash=document.access_hash,
                    file_reference=document.file_reference,
                    thumb_size=thumb.type,
                ),
                file=bytes,
                file_size=_photo_size_bytes(thumb),
                dc_id=document.dc_id,
            )
        else:
            data = await client.download_media(message, file=bytes, thumb=thumb)
        if not isinstance(data, bytes) or not data:
            return False
        await asyncio.to_thread(_write_telegram_thumb_webp, data, dest320)
        return dest320.exists()
    except asyncio.CancelledError:
        raise
    except Exception as e:
        logger.debug("Telegram video thumbnail unavailable: %s", describe_exception(e))
        return False


def _pre_generate_thumbnail(source_path: str, media_root: str) -> None:
    """Pre-generate the 320px WebP thumbnail after a media download.

    One size serves the gallery, the chat bubbles, albums and the HTML export.
    A server thumb written by ``_cache_telegram_video_thumb`` means this
    function does nothing for videos and never runs ffmpeg.
    """
    try:
        import tempfile
        from pathlib import Path

        from PIL import Image

        from telegram_archive.web.thumbnails import (
            _IMAGE_EXTENSIONS,
            _MAX_SOURCE_BYTES,
            _VIDEO_EXTENSIONS,
            WEBP_QUALITY,
            _generate_video_sync,
            _thumb_path,
        )

        Image.MAX_IMAGE_PIXELS = 50_000_000

        source = Path(source_path)
        if not source.exists():
            return

        suffix = source.suffix.lower()
        is_image = suffix in _IMAGE_EXTENSIONS
        is_video = suffix in _VIDEO_EXTENSIONS
        if not is_image and not is_video:
            return

        # Videos have no byte gate: _generate_video_sync reads only what it seeks to.
        if is_image and source.stat().st_size > _MAX_SOURCE_BYTES:
            return

        media_root_path = Path(media_root)
        if not source.is_relative_to(media_root_path):
            return

        rel = source.relative_to(media_root_path)
        folder = str(rel.parent)
        dest = _thumb_path(media_root_path, 320, folder, source.name)

        if dest.exists():
            return

        if is_video:
            # A server thumb written by _cache_telegram_video_thumb already
            # fills dest; reaching here means A was unavailable or failed. The
            # whole guard stack — ffmpeg availability, -max_pixels, the atomic
            # temp+replace save — lives inside _generate_video_sync. A False
            # costs nothing: the viewer's request-time path remains the fallback.
            _generate_video_sync(source, dest, 320)
            return

        dest.parent.mkdir(parents=True, exist_ok=True)
        with Image.open(source) as img:
            # Image.open() parses only the header, so the dimensions are known
            # before a single pixel is decoded -- refuse pixel bombs here, not
            # after, and for every format: img.thumbnail() drafts JPEGs to a
            # reduced scale, but not every JPEG actually decodes at that scale,
            # so exempting JPEG would let its full-size cost through. Same gate,
            # same reason, as _generate_sync in telegram_archive/web/thumbnails.py.
            pixels = img.size[0] * img.size[1]
            if pixels > _MAX_SOURCE_PIXELS:
                logger.debug("Thumbnail pre-generation refused oversized source (%d pixels)", pixels)
                return
            img.thumbnail((320, 320), Image.LANCZOS)
            # The viewer treats dest.exists() as "complete", so saving straight
            # to dest would let a concurrent reader see -- and cache -- a
            # half-written file. Write to a unique temp file in the same
            # directory and os.replace() it: dest only ever appears whole.
            fd, tmp_name = tempfile.mkstemp(dir=dest.parent, prefix=".thumb-", suffix=".tmp")
            os.close(fd)
            tmp = Path(tmp_name)
            try:
                img.save(tmp, "WEBP", quality=WEBP_QUALITY)
                os.replace(tmp, dest)
            finally:
                tmp.unlink(missing_ok=True)
    except Exception as e:
        logger.debug("Thumbnail pre-generation failed: %s", describe_exception(e))


def _client_like(obj: object | None) -> bool:
    """True for anything exposing the client half of the reconnect contract."""
    return callable(getattr(obj, "is_connected", None)) and callable(getattr(obj, "connect", None))


def _retry_client(coro_fn, explicit: object | None) -> object | None:
    """Find the TelegramClient behind a retried call, for reconnect purposes.

    Every call shape this repo actually uses must resolve, or that path silently
    keeps the pre-#265 behaviour of retrying a dead client:

    * ``call_with_flood_retry(self.client.download_media, ...)`` — a bound method
      of the client, so ``__self__`` IS the client (this is the shape in the
      reported log).
    * ``call_with_flood_retry(self.client, GetContactsRequest(...))`` — Telethon
      invokes a raw request by *calling the client*, so ``coro_fn`` itself is the
      client and there is no ``__self__`` at all.
    * ``call_with_flood_retry(self._fetch_media_bytes_bounded, ...)`` — a bound
      method of a component that owns a client.

    A locally-defined closure (``_get_messages_once``) has no owner to inspect;
    those call sites pass ``client=`` explicitly.
    """
    if explicit is not None:
        return explicit
    if _client_like(coro_fn):
        return coro_fn
    owner = getattr(coro_fn, "__self__", None)
    if owner is None:
        return None
    if _client_like(owner):
        return owner
    return getattr(owner, "client", None)


async def _reconnect_before_retry(client: object | None, call_name: object) -> bool:
    """Re-establish a dropped Telegram connection before spending a retry (#265).

    "Cannot send requests while disconnected" is not fixed by waiting: without
    this, a network blip burned the entire retry budget on a client that could
    never succeed, and the log showed no reconnection attempt at all — which is
    half the bug, since an operator cannot tell a silent retry loop from a stuck
    one. Best-effort by design: it never raises, so a still-down network simply
    fails the next attempt and backs off exactly as before, and Telethon's own
    reconnect (when it wins the race) leaves this a no-op.
    """
    if client is None:
        return False
    if not _client_like(client):
        return False
    is_connected = client.is_connected
    connect = client.connect
    try:
        connected = is_connected()
        if inspect.isawaitable(connected):
            connected = await connected
        if connected:
            return False
        logger.warning("Connection is down — reconnecting before retrying %s", call_name)
        await connect()
    except Exception as exc:  # noqa: BLE001 — reconnect is best effort, never fatal
        logger.warning("Reconnect before retrying %s failed: %s", call_name, exc)
        return False
    logger.info("Reconnected to Telegram before retrying %s", call_name)
    return True


async def call_with_flood_retry(
    coro_fn,
    *args,
    max_retries=MAX_FLOOD_RETRIES,
    non_retryable: Callable[[BaseException], bool] | None = None,
    client: object | None = None,
    **kwargs,
):
    """Retry a single async call on FloodWaitError with bounded sleep and
    general transient errors with configurable exponential backoff and jitter.

    Use this for one-shot Telegram API calls (``get_dialogs``, ``get_me``, etc.)
    that are not async iterators.  For ``iter_messages`` use
    ``iter_messages_with_flood_retry`` instead.

    ``non_retryable`` is an optional predicate; when it returns ``True`` for a
    raised exception, that exception is re-raised immediately instead of being
    retried here, letting the caller handle it (e.g. refresh a stale media
    reference and retry with its own backoff).

    ``client`` overrides the client this helper reconnects between transient
    retries; by default it is inferred from ``coro_fn`` (see ``_retry_client``).
    """
    retries = 0
    while True:
        try:
            return await coro_fn(*args, **kwargs)
        except (FloodWaitError, FloodPremiumWaitError) as e:
            retries += 1
            if retries > max_retries:
                logger.error(
                    "FloodWait: exceeded %d retries on %s, giving up",
                    max_retries,
                    getattr(coro_fn, "__name__", coro_fn),
                )
                raise
            if e.seconds > MAX_FLOOD_WAIT_SECONDS:
                logger.error(
                    "FloodWait: required wait %ss exceeds MAX_FLOOD_WAIT_SECONDS=%s on %s",
                    e.seconds,
                    MAX_FLOOD_WAIT_SECONDS,
                    getattr(coro_fn, "__name__", coro_fn),
                )
                raise
            wait_seconds = max(0, e.seconds)
            # Exponential backoff: use at least the Telegram-required wait,
            # but escalate on repeated hits so we don't hammer the server.
            backoff = min(BACKOFF_MAX_SECONDS, BACKOFF_MIN_SECONDS * (2.0 ** (retries - 1)))
            effective_wait = max(wait_seconds, backoff)
            jitter = random.uniform(0.5, 2.0)
            sleep_duration = effective_wait + jitter
            logger.warning(
                "FloodWait: sleeping %.2fs (wait=%ss, backoff=%.0fs, jitter=%.2fs) before retrying %s (retry=%d/%d)",
                sleep_duration,
                wait_seconds,
                backoff,
                jitter,
                getattr(coro_fn, "__name__", coro_fn),
                retries,
                max_retries,
            )
            await asyncio.sleep(sleep_duration)
        except (TimeoutError, ConnectionError, OSError, RPCError) as exc:
            # If it is a FloodWaitError, FileReferenceExpiredError, or terminal RPC error,
            # raise it to let the prior except block or the calling scope catch it specifically
            # without wasting retries.
            # UnauthorizedError (session revoked/expired, account deactivated) and
            # AuthKeyError (key duplicated/unregistered) are process-wide and permanent:
            # Telegram returns them identically forever, and the transport is still up so
            # reconnecting cannot help. Retrying burns ~65s of backoff per call for nothing.
            if isinstance(
                exc,
                (
                    FloodWaitError,
                    FileReferenceExpiredError,
                    ChannelPrivateError,
                    ChatForbiddenError,
                    ChatIdInvalidError,
                    PeerIdInvalidError,
                    UnauthorizedError,
                    AuthKeyError,
                    UserBannedInChannelError,
                ),
            ):
                raise exc
            if non_retryable is not None and non_retryable(exc):
                # Caller handles this error itself (e.g. refresh the message and
                # retry), so don't burn this retry budget on it here.
                raise exc

            retries += 1
            if retries > max_retries:
                logger.error(
                    "Transient Error: exceeded %d retries on %s, giving up: %s",
                    max_retries,
                    getattr(coro_fn, "__name__", coro_fn),
                    exc,
                )
                raise

            # Exponential backoff: backoff = min(backoff_max, backoff_min * (2 ** (retries - 1)))
            backoff = min(BACKOFF_MAX_SECONDS, BACKOFF_MIN_SECONDS * (2.0 ** (retries - 1)))
            jitter = random.uniform(0.5, 1.5)
            sleep_duration = backoff + jitter

            logger.warning(
                "Transient Error (%s): sleeping %.2fs before retrying %s (retry=%d/%d): %s",
                exc.__class__.__name__,
                sleep_duration,
                getattr(coro_fn, "__name__", coro_fn),
                retries,
                max_retries,
                exc,
            )
            await asyncio.sleep(sleep_duration)
            # Reconnect AFTER the backoff so the network has had the pause to come
            # back, and immediately BEFORE the next attempt, which is what the
            # retry actually needs (#265).
            await _reconnect_before_retry(_retry_client(coro_fn, client), getattr(coro_fn, "__name__", coro_fn))


@asynccontextmanager
async def absorb_media_floods(client, threshold):
    """Temporarily raise the client's flood_sleep_threshold for a call.

    Despite the name (kept for backwards compatibility - it predates its
    second use), this is a generic, client-wide flood absorption window: any
    caller whose retry-from-scratch would otherwise be wasteful under
    flood_sleep_threshold=0 can use it. Used by media downloads (#232,
    MEDIA_FLOOD_SLEEP_THRESHOLD) and by ``_get_dialogs()`` (#295,
    DIALOG_FLOOD_SLEEP_THRESHOLD).

    With the app-wide ``flood_sleep_threshold=0`` (#124) a FloodWait aborts
    the wrapped call entirely and the outer retry restarts from scratch - for
    media downloads that means byte 0 (#232); for get_dialogs() it means
    re-walking every already-successful page before re-tripping the same
    later page (#295). Inside this context Telethon absorbs floods up to
    ``threshold`` seconds: it sleeps and re-issues the SAME request, so a
    media transfer resumes at its current offset and get_dialogs() resumes
    its current page (Telethon logs each absorbed sleep at INFO on its own
    logger). Floods above the threshold still raise and follow the normal
    ``call_with_flood_retry`` path.

    The threshold is a client-wide attribute and the client is shared with the
    real-time listener, so a request that floods on another task while a media
    transfer holds this context is absorbed too — a deliberate, bounded
    dilution of #124's per-call visibility (Telethon's ``__call__`` drops its
    per-request threshold kwarg, so the client attribute is the only lever).
    Ref-counted so overlapping transfers (sweep + listener) restore correctly;
    the counter updates have no awaits between read and write, so the single-
    threaded event loop keeps them atomic. When contexts overlap, the FIRST
    (outermost) threshold stays in effect — a nested different value is
    deliberately ignored. No-ops for a non-positive or non-int threshold
    (keeps MagicMock-config tests inert).
    """
    if not isinstance(threshold, int) or threshold <= 0:
        yield
        return
    depth = getattr(client, "_ta_media_flood_depth", 0)
    if not isinstance(depth, int):
        depth = 0  # Mock clients auto-create attributes; normalize to a real counter
    if depth == 0:
        client._ta_media_flood_base = client.flood_sleep_threshold
        client.flood_sleep_threshold = threshold
        logger.debug("Media flood absorption active (threshold=%ss)", threshold)
    client._ta_media_flood_depth = depth + 1
    try:
        yield
    finally:
        # Re-read the live counter — using the value captured at entry would
        # corrupt the count when transfers overlap (sweep + listener).
        depth = client._ta_media_flood_depth - 1
        client._ta_media_flood_depth = depth
        if depth == 0:
            client.flood_sleep_threshold = client._ta_media_flood_base
            logger.debug("Media flood absorption restored")


async def iter_messages_with_flood_retry(client, entity, *, min_id=0, with_receipt=False, **kwargs):
    """Wrap ``client.iter_messages`` so FloodWaitError is logged and retried.

    With ``flood_sleep_threshold=0`` on the client, every flood-wait bubbles up
    as an exception (media downloads are the one scoped exception: they raise
    the threshold via ``absorb_media_floods`` for the transfer window — #232).
    We log the wait and resume iteration from the last yielded message id so
    progress isn't lost.

    Bounded retries: the inner ``while`` is capped at ``MAX_FLOOD_RETRIES``
    *consecutive* flood-waits without progress, and the counter resets every
    time iteration yields a message. Without the cap, an account-restricted
    Telegram session would loop forever on one chat and block every later one.

    Bounded sleep: waits above ``MAX_FLOOD_WAIT_SECONDS`` abort the current
    operation instead of retrying before Telegram's required wait has elapsed.

    The ``FLOOD_WAIT_LOG_THRESHOLD`` env var (default 10) suppresses log
    output for short waits — those are routine and noisy in healthy backfills.
    Set to 0 to log every wait.

    Dropped connections are handled the same way (#265). A long backfill easily
    outlives Telethon's internal reconnect budget (5 attempts, then it marks the
    sender disconnected and stops retrying by itself), after which every request
    raises ``ConnectionError("Cannot send requests while disconnected")``. That
    used to abort the whole chat on the first such error, and — because nothing
    ever called ``connect()`` again — every later chat in the sweep died the same
    way. Now the connection is re-established and iteration resumes from the last
    yielded id, sharing the same bounded retry budget. Errors Telegram raises for
    a permanent condition (``RPCError`` and friends) still propagate untouched.

    Note: resume tracking uses ``max(resume_from, msg.id)`` which is only
    correct for ascending iteration (``reverse=True``).
    """
    if not kwargs.get("reverse", False):
        raise ValueError("iter_messages_with_flood_retry only supports reverse=True (ascending) iteration")
    resume_from = min_id
    retries = 0
    while True:
        try:
            messages = client.iter_messages(entity, min_id=resume_from, **kwargs)
            previous_page = received_at = None
            async for msg in messages:
                if with_receipt:
                    # Telethon 1.x RequestIter replaces its buffer on each RPC.
                    # The first yield follows the response without another await.
                    # Keep the list itself so object ID reuse cannot join pages.
                    page = getattr(messages, "buffer", None)
                    if not isinstance(page, list) or page is not previous_page:
                        previous_page = page
                        received_at = utcnow_naive()
                    yield msg, received_at
                else:
                    yield msg
                if getattr(msg, "id", None) is not None:
                    resume_from = max(resume_from, msg.id)
                retries = 0
            return
        except (FloodWaitError, FloodPremiumWaitError) as e:
            retries += 1
            if retries > MAX_FLOOD_RETRIES:
                logger.error(
                    "FloodWait: exceeded %d retries without progress, giving up (last_msg_id=%s)",
                    MAX_FLOOD_RETRIES,
                    resume_from,
                )
                raise
            if e.seconds > MAX_FLOOD_WAIT_SECONDS:
                logger.error(
                    "FloodWait: required wait %ss exceeds MAX_FLOOD_WAIT_SECONDS=%s; aborting (last_msg_id=%s)",
                    e.seconds,
                    MAX_FLOOD_WAIT_SECONDS,
                    resume_from,
                )
                raise
            wait_seconds = max(0, e.seconds)
            # Exponential backoff: use at least the Telegram-required wait,
            # but escalate on repeated hits so we don't hammer the server.
            backoff = min(BACKOFF_MAX_SECONDS, BACKOFF_MIN_SECONDS * (2.0 ** (retries - 1)))
            effective_wait = max(wait_seconds, backoff)
            jitter = random.uniform(0.5, 2.0)
            sleep_duration = effective_wait + jitter
            if e.seconds >= FLOOD_WAIT_LOG_THRESHOLD or retries > 1:
                logger.warning(
                    "FloodWait: sleeping %.2fs (wait=%ss, backoff=%.0fs, jitter=%.2fs) before resuming (last_msg_id=%s, retry=%d/%d)",
                    sleep_duration,
                    wait_seconds,
                    backoff,
                    jitter,
                    resume_from,
                    retries,
                    MAX_FLOOD_RETRIES,
                )
            await asyncio.sleep(sleep_duration)
        except (TimeoutError, ConnectionError, OSError) as exc:
            # Connection-shaped failures only: RPCError and other Telegram-level
            # errors keep propagating to the caller exactly as before, so a
            # permanent condition is never retried five times first.
            retries += 1
            if retries > MAX_FLOOD_RETRIES:
                logger.error(
                    "Transient Error: exceeded %d retries without progress while iterating, giving up: %s",
                    MAX_FLOOD_RETRIES,
                    exc,
                )
                raise
            backoff = min(BACKOFF_MAX_SECONDS, BACKOFF_MIN_SECONDS * (2.0 ** (retries - 1)))
            jitter = random.uniform(0.5, 1.5)
            sleep_duration = backoff + jitter
            logger.warning(
                "Transient Error (%s): sleeping %.2fs before resuming iteration (retry=%d/%d): %s",
                exc.__class__.__name__,
                sleep_duration,
                retries,
                MAX_FLOOD_RETRIES,
                exc,
            )
            await asyncio.sleep(sleep_duration)
            # Reconnect after the backoff and immediately before the next
            # attempt, mirroring call_with_flood_retry (#265).
            await _reconnect_before_retry(client, "iter_messages")


async def complete_rich_message(client, message) -> bool:
    """Swap the whole block tree into a Rich Text Editor message that arrived truncated.

    Telegram ships a long Rich Text Editor message with a partial tree marked
    ``part=True``; ``messages.getRichMessage`` returns all of it. The fetched
    tree replaces ``message.rich_message`` in place, so every writer renders
    the whole text, but only when it is the same message (id), at the same
    edit (``edit_date``), complete, and starts with the text that arrived (the
    date has one-second resolution). Never raises for a Telegram message: on
    any failure the partial tree stays, which still beats none.

    Called directly, not through call_with_flood_retry: the rest of a tree is
    not worth stalling a sweep message or a listener event through FloodWait
    sleeps. A FloodWait pauses the fetch on that client (shared by the backup
    and the listener) for as long as Telegram asked; meanwhile partial trees
    stay partial without a request.

    Returns False only when a partial tree stays partial.
    """
    rich = rich_message_of(message)
    if rich is None or getattr(rich, "part", None) is not True:
        return True
    paused_until = getattr(client, "_ta_rich_message_paused_until", 0.0)
    if isinstance(paused_until, float) and time.monotonic() < paused_until:
        return False  # isinstance: mock clients auto-create attributes
    from telethon.tl.functions.messages import GetRichMessageRequest

    try:
        result = await client(GetRichMessageRequest(peer=message.peer_id, id=message.id))
    except (FloodWaitError, FloodPremiumWaitError) as e:
        # Read again: a request in flight beside this one may have set a longer pause.
        now = time.monotonic()
        paused_until = getattr(client, "_ta_rich_message_paused_until", 0.0)
        paused_until = max(paused_until if isinstance(paused_until, float) else 0.0, now + e.seconds)
        client._ta_rich_message_paused_until = paused_until
        logger.warning(f"Partial rich messages stay partial for {round(paused_until - now)}s after a FloodWait")
        return False
    except Exception as e:
        # Type only: an RPC error can name the peer.
        logger.warning(f"Could not fetch the rest of a partial rich message: {type(e).__name__}")
        return False
    arrived = message_plain_text(message)
    for fetched in getattr(result, "messages", None) or []:
        whole = rich_message_of(fetched)
        if (
            getattr(fetched, "id", None) == message.id
            and getattr(fetched, "edit_date", None) == getattr(message, "edit_date", None)
            and whole is not None
            and getattr(whole, "part", None) is not True
            and message_plain_text(fetched).startswith(arrived)
        ):
            message.rich_message = whole
            return True
    return False


def _failed_media_row(
    media_id: str,
    media_type: str,
    message_id: int,
    chat_id: int,
    telegram_file_id: str | None = None,
    *,
    keeps_flag: bool = False,
) -> dict:
    """The value-less media row a failed download leaves behind.

    downloaded=0 is what makes the failure retryable: the pending-media drain
    only sees rows, so a failure that leaves none is permanently silent. The
    file's identity is kept, so a later edit that replaces the media is seen.
    ``keeps_flag`` leaves the stored flag alone (no ``downloaded`` key, see
    ``insert_media``): the row says downloaded and its file is not provably
    gone."""
    row = {
        "id": media_id,
        "type": media_type,
        "message_id": message_id,
        "chat_id": chat_id,
        "telegram_file_id": telegram_file_id,
    }
    if not keeps_flag:
        row["downloaded"] = False
    return row


class TelegramBackup:
    """Main class for managing Telegram backups."""

    def __init__(
        self,
        config: Config,
        db: DatabaseAdapter,
        client: TelegramClient | None = None,
        *,
        account_id: int | None = None,
        account: AccountConfig | None = None,
        account_resolver=None,
    ):
        """
        Initialize Telegram backup manager.

        Args:
            config: Configuration object
            db: Async database adapter (must be initialized before passing)
            client: Optional existing TelegramClient to use (for shared connection).
                   If not provided, will create a new client in connect().
            account_id: accounts.id every row written by this backup belongs to.
                May be None only when ``account_resolver`` is given.
            account: The configured account this backup captures with (session
                file and API credentials for the own-client path). Defaults to
                ``config.accounts[0]`` — the synthesized legacy account in a
                zero-config deployment.
            account_resolver: Optional ``async (client, db) -> int`` awaited by
                connect() once the client is proven authorized, yielding the
                accounts.id. This exists because the own-client path cannot know
                the row id before a client exists: the row is keyed on the
                Telegram user id, which only a logged-in client can produce.
        """
        if account_id is None and account_resolver is None:
            raise ValueError("account_id or account_resolver is required")
        self.config = config
        self.config.validate_credentials()
        self.db = db
        self.account_id = account_id
        self.account = account if account is not None else config.accounts[0]
        self._account_resolver = account_resolver
        self.client: TelegramClient | None = client
        self._owns_client = client is None  # Track if we created the client
        self._cleaned_media_chats: set[int] = set()  # Track chats already cleaned this session
        # Lazily-built parallel downloader (issue #183). Stays None until the
        # first large file when the feature is enabled; disabled for the rest of
        # the run if the client lacks the required Telethon internals.
        self._parallel_downloader: ParallelDownloader | None = None
        self._parallel_download_disabled = False
        # Marked ids of supergroups adopted after a group→supergroup migration
        # (#228). Loaded from the metadata KV at the start of each backup_all run
        # when FOLLOW_CHAT_MIGRATIONS is on; merged into the effective sweep scope.
        self._followed_migration_ids: set[int] = set()
        # Ids of downloaded media rows this run found behind a broken link into
        # _shared. Reset by each backup_all run, which ends with one count-only
        # warning pointing at check-media.
        self._broken_links_met: set[str] = set()

        logger.info("TelegramBackup initialized")

    def _get_marked_id(self, entity) -> int:
        """
        Get the marked ID for an entity (with -100 prefix for channels/supergroups).

        Telegram uses different ID formats:
        - Users: positive ID (e.g., 123456789)
        - Basic groups (Chat): negative ID (e.g., -123456789)
        - Supergroups/Channels: marked with -100 prefix (e.g., -1001234567890)

        This ensures IDs match what users see in Telegram and configure in env vars.
        """
        return get_peer_id(entity)

    async def _load_followed_migrations(self) -> None:
        """Load adopted-supergroup ids from the metadata KV (#228).

        Populates ``self._followed_migration_ids`` from the ``followed_migrations``
        metadata key (a JSON list of marked ids). Only consulted when
        FOLLOW_CHAT_MIGRATIONS is on; when off the set stays empty so nothing is
        treated as followed and the sweep only warns. Never raises — a missing or
        malformed value degrades to "nothing followed yet".
        """
        self._followed_migration_ids = set()
        if not self.config.follow_chat_migrations:
            return
        try:
            raw = await self.db.get_metadata(account_metadata_key("followed_migrations", self.account_id))
        except Exception as e:
            logger.warning("Could not load followed migrations: %s", type(e).__name__)
            return
        if not raw:
            return
        try:
            loaded = json.loads(raw)
        except ValueError, TypeError:
            logger.warning("Malformed followed_migrations metadata; ignoring")
            return
        if isinstance(loaded, list):
            self._followed_migration_ids = {x for x in loaded if isinstance(x, int)}

    def _is_followed_migration(self, chat_id: int) -> bool:
        """True if ``chat_id`` was adopted via FOLLOW_CHAT_MIGRATIONS (#228)."""
        return self.config.follow_chat_migrations and chat_id in self._followed_migration_ids

    async def _resolve_whitelist_entity(self, cid: int):
        """Resolve a configured whitelist id, falling back to an unambiguous session lookup.

        Telethon's SQLiteSession.get_input_entity sets ``exact=True`` for any
        negative integer (``memory.py``), so a mis-marked negative id (e.g.
        ``-100<user_id>`` or ``-<user_id>`` for a DM, or ``-<channel_id>`` for
        a channel) misses the on-disk ``entities`` table even when the peer's
        access_hash is already cached under its canonical marked id. Check each
        alternate canonical peer form individually (``exact=True`` via ``Peer*``
        objects, zero network calls) and accept a match only when exactly one
        candidate is cached so ambiguous bare-id collisions stay unresolved.
        """
        try:
            return await call_with_flood_retry(self.client.get_entity, cid)
        except Exception as first_err:
            if not isinstance(cid, int) or cid >= 0:
                raise
            bare = bare_peer_id(cid)
            session = getattr(self.client, "session", None)
            if bare <= 0 or bare == cid or session is None or not hasattr(session, "get_input_entity"):
                raise
            # Use PeerUser(bare) for the positive user id (so MemorySession
            # sets exact=True instead of scanning all three forms) and negative
            # marked ints for chat/channel (PeerChat would short-circuit via
            # utils.get_input_peer without checking the session table).
            candidates = (
                (bare, PeerUser(bare)),
                (-bare, -bare),
                (-1000000000000 - bare, -1000000000000 - bare),
            )
            matches = []
            for marked_id, peer_obj in candidates:
                try:
                    cached = session.get_input_entity(peer_obj)
                    if inspect.isawaitable(cached):
                        cached = await cached
                except Exception:
                    continue
                if isinstance(cached, (InputPeerUser, InputPeerChat, InputPeerChannel)):
                    if marked_id == cid:
                        raise first_err from None
                    matches.append(cached)
            if len(matches) != 1:
                raise first_err from None
            return await call_with_flood_retry(self.client.get_entity, matches[0])

    async def _load_whitelist_unresolved(self) -> tuple[int, set[int]]:
        """Load whitelist ids that already failed the #234 dialog-scan fallback.

        Stored under the ``whitelist_unresolved_ids`` metadata key as a JSON
        object ``{"limit": N, "ids": [...]}`` so a dead CHAT_IDS entry (deleted
        account, typo) does not re-trigger the bounded dialog scan on every
        run. ``limit`` records the scan bound the absence was proven under:
        callers must discard the suppression when the configured limit is now
        HIGHER (a bigger scan may find the peer — this is what makes the
        "raise WHITELIST_RESOLVE_DIALOG_LIMIT" advice in the warning actually
        work). Returns ``(proof_limit, ids)``; never raises — a missing,
        legacy-format, or malformed value degrades to ``(0, ids-if-parseable)``
        and a zero proof-limit always invalidates.
        """
        try:
            raw = await self.db.get_metadata(account_metadata_key("whitelist_unresolved_ids", self.account_id))
        except Exception as e:
            logger.debug("Could not load unresolved whitelist ids (%s)", type(e).__name__)
            return 0, set()
        if not isinstance(raw, str) or not raw:
            return 0, set()
        try:
            data = json.loads(raw)
        except ValueError, TypeError:
            return 0, set()
        if isinstance(data, dict):
            ids = data.get("ids")
            limit = data.get("limit")
            return (
                limit if isinstance(limit, int) and limit > 0 else 0,
                {x for x in ids if isinstance(x, int)} if isinstance(ids, list) else set(),
            )
        if isinstance(data, list):  # legacy plain-list format: proof bound unknown
            return 0, {x for x in data if isinstance(x, int)}
        return 0, set()

    async def _save_whitelist_unresolved(self, ids: set[int], limit: int) -> None:
        """Persist the still-unresolvable whitelist ids (#234). Never raises.

        ``limit`` is the scan bound the ids' absence was proven under (see
        ``_load_whitelist_unresolved``).
        """
        try:
            await self.db.set_metadata(
                account_metadata_key("whitelist_unresolved_ids", self.account_id),
                json.dumps({"limit": limit, "ids": sorted(ids)}),
            )
        except Exception as e:
            logger.debug("Could not persist unresolved whitelist ids (%s)", type(e).__name__)

    async def _reconcile_migrations(self, dialogs: list, backed_up_chat_ids: set[int]) -> None:
        """Detect group→supergroup migrations and warn or follow them (#228).

        Migration is invisible to the live handlers (Telethon surfaces the
        ``MessageActionChatMigrateTo``/``ChannelMigrateFrom`` service message to
        neither NewMessage nor ChatAction), so the scheduled sweep is the only
        sound detection point. Two sources are combined:

        * PRIMARY — the migrated basic group's ``Chat`` entity is still returned
          in the dialog list and carries ``.migrated_to`` (an InputChannel).
        * SECONDARY — a stored ``chat_migrate_to`` service marker, which covers
          migrations that happened while the archiver was offline (the dead
          basic group may no longer surface as a dialog).

        For each new supergroup id NOT already captured this run / configured /
        followed: when FOLLOW_CHAT_MIGRATIONS is on it is adopted (persisted to
        the metadata KV and backed up immediately this run); otherwise a
        count-only warning fires — re-emitted every run until acted on, so the
        silent capture-stop can never go unnoticed. PII: counts only, never ids.
        """
        try:
            migrations: dict[int, int] = {}

            # PRIMARY: entities the sweep already fetched this run.
            for dialog in dialogs:
                entity = getattr(dialog, "entity", None)
                migrated_to = getattr(entity, "migrated_to", None)
                channel_id = getattr(migrated_to, "channel_id", None) if migrated_to is not None else None
                if channel_id is None:
                    continue
                old_id = self._get_marked_id(entity)
                migrations[old_id] = get_peer_id(PeerChannel(channel_id))

            # SECONDARY: stored markers (migrations that happened while offline).
            try:
                for old_id, new_id in await self.db.get_migration_markers(account_id=self.account_id):
                    migrations.setdefault(old_id, new_id)
            except Exception as e:
                logger.warning("Migration marker lookup failed: %s", type(e).__name__)

            if not migrations:
                return

            # Ids the user already arranged to capture (explicit config) or
            # explicitly opted out of (exclude lists take priority — no nag).
            configured = (
                self.config.chat_ids
                | self.config.global_include_ids
                | self.config.groups_include_ids
                | self.config.channels_include_ids
            )
            excluded = (
                self.config.global_exclude_ids | self.config.groups_exclude_ids | self.config.channels_exclude_ids
            )

            out_of_scope: set[int] = set()
            for new_id in migrations.values():
                if new_id in excluded:
                    continue  # user opted the new supergroup out
                if new_id in backed_up_chat_ids or new_id in configured:
                    continue  # already in scope and captured
                # A migrated supergroup is always a megagroup, so ask the
                # type-based filter directly: in all-groups mode (no include
                # list) the new supergroup is naturally in scope and will be
                # captured on its own, so warning about it would be spurious.
                if self.config.should_backup_chat(new_id, is_user=False, is_group=True, is_channel=False, is_bot=False):
                    continue
                if self.config.follow_chat_migrations and new_id in self._followed_migration_ids:
                    continue  # already adopted on a previous run
                out_of_scope.add(new_id)

            if not out_of_scope:
                return

            if self.config.follow_chat_migrations:
                # Adopt: persist first (durable), then capture this run.
                self._followed_migration_ids |= out_of_scope
                try:
                    await self.db.set_metadata(
                        account_metadata_key("followed_migrations", self.account_id),
                        json.dumps(sorted(self._followed_migration_ids)),
                    )
                except Exception as e:
                    logger.warning("Could not persist followed migrations: %s", type(e).__name__)
                captured = 0
                for new_id in out_of_scope:
                    try:
                        if await self._backup_followed_migration(new_id):
                            backed_up_chat_ids.add(new_id)
                            captured += 1
                    except Exception as e:
                        logger.warning("Could not capture a newly-followed supergroup: %s", type(e).__name__)
                logger.info(
                    "FOLLOW_CHAT_MIGRATIONS: adopted %d migrated supergroup(s), captured %d this run",
                    len(out_of_scope),
                    captured,
                )
            else:
                logger.warning(
                    "%d tracked group(s) migrated to a supergroup not in scope; capture stops for them "
                    "until you add the new id to GROUPS_INCLUDE_CHAT_IDS or enable FOLLOW_CHAT_MIGRATIONS",
                    len(out_of_scope),
                )
        except Exception as e:
            logger.warning("Migration reconciliation failed: %s", type(e).__name__)

    async def _backup_followed_migration(self, new_id: int) -> bool:
        """Fetch and back up a newly-adopted supergroup this run (#228).

        Returns True when the supergroup was fetched and backed up, False when it
        is inaccessible (caught and count-only-logged so the sweep never crashes).
        """
        try:
            entity = await call_with_flood_retry(self.client.get_entity, new_id)
        except Exception as e:
            logger.warning("Followed supergroup is inaccessible this run: %s", type(e).__name__)
            return False

        class _FollowedDialog:
            def __init__(self, followed_entity):
                self.entity = followed_entity
                self.date = datetime.now()

        await self._backup_dialog(_FollowedDialog(entity), is_archived=False)
        return True

    @classmethod
    async def create(
        cls,
        config: Config,
        client: TelegramClient | None = None,
        *,
        account_id: int | None = None,
        account: AccountConfig | None = None,
        account_resolver=None,
    ) -> TelegramBackup:
        """
        Factory method to create TelegramBackup with initialized database.

        Args:
            config: Configuration object
            client: Optional existing TelegramClient to use (for shared connection)
            account_id: accounts.id every row written by this backup belongs to
                (omit only when ``account_resolver`` is given)
            account: The configured account to capture with (see ``__init__``)
            account_resolver: Deferred accounts.id resolution (see ``__init__``)

        Returns:
            Initialized TelegramBackup instance
        """
        db = await create_adapter()
        return cls(config, db, client=client, account_id=account_id, account=account, account_resolver=account_resolver)

    async def connect(self):
        """
        Connect to Telegram and authenticate.

        If a client was provided in __init__, verifies it's connected.
        Otherwise, creates a new client and connects.
        """
        # If using shared client, just verify it's connected
        if self.client is not None and not self._owns_client:
            if not self.client.is_connected():
                raise RuntimeError("Shared client is not connected")
            # Connected is not the same as authorized: a revoked session stays
            # connected and fails every request. The listener's shared-client
            # branch asks this question too; without it here the backup would
            # accept a client the listener rejects.
            if not await self.client.is_user_authorized():
                raise RuntimeError("Shared client session is not authorized")
            logger.debug("Using shared Telegram client")
        else:
            # Create new client
            # Every client that owns a session holds its lock (library callers too).
            hold_session_lock_for(self.account.session_path)
            logger.info(f"Using Telethon session database: {self.account.session_path}.session")
            self.client = TelegramClient(
                self.account.session_path,
                self.account.api_id,
                self.account.api_hash,
                **self.config.get_telegram_client_kwargs(),
            )
            self._owns_client = True

            # Fix for database locked errors: Enable WAL mode for session DB
            # This is critical for concurrency when the viewer is also running
            try:
                if hasattr(self.client.session, "_conn"):
                    # Ensure connection is open
                    if self.client.session._conn is None:
                        # Trigger connection if lazy loaded (though usually it's open)
                        pass

                    if self.client.session._conn:
                        self.client.session._conn.execute("PRAGMA journal_mode=WAL")
                        self.client.session._conn.execute("PRAGMA busy_timeout=30000")
                        logger.info("Enabled WAL mode for Telethon session database")
            except Exception as e:
                logger.warning(f"Could not enable WAL mode for session DB: {e}")

            # Connect without starting interactive flow
            await self.client.connect()

            # Check authorization status
            if not await self.client.is_user_authorized():
                logger.error("❌ Session not authorized!")
                logger.error("Log in to Telegram once before the archiver can run:")
                logger.error("  Compose:  docker compose run --rm telegram-backup python -m telegram_archive auth")
                logger.error("  Any other Docker host, Unraid included: run the image once with")
                logger.error("    -it, the same env and the same volumes, and the command")
                logger.error("    python -m telegram_archive auth")
                logger.error("  pip install:  telegram-archive --data-dir <your data dir> auth")
                logger.error("  No terminal:  python scripts/auth_noninteractive.py send")
                logger.error("  %s", LOGIN_DOCS_URL)
                raise RuntimeError("Session not authorized. Please run authentication setup.")

            # No get_me() here: authorization is already proven by the check above,
            # and the account's name and phone must not be logged (#272). Telethon's
            # get_me() would not add a guarantee anyway — it returns None on an
            # unauthorized session rather than raising.
            logger.info("Connected")

        # Resolve which accounts row this login writes under, now that the
        # client is proven authorized. Runs before any capture write and logs
        # nothing at INFO, so the single-account startup output is unchanged.
        if self._account_resolver is not None and self.account_id is None:
            self.account_id = await self._account_resolver(self.client, self.db)

    async def disconnect(self):
        """
        Disconnect from Telegram.

        Only disconnects if we own the client (created it ourselves).
        Shared clients are managed by the connection owner.
        """
        if self.client and self._owns_client:
            await self.client.disconnect()
            logger.info("Disconnected from Telegram")

    def _is_explicitly_excluded(self, chat_id: int, entity) -> bool:
        """True when the user put this chat in an exclude list (not merely filtered out).

        THE single copy of the predicate: the regular and archived dialog
        passes must agree, or exclusion means "purge" in one Telegram folder
        and "keep forever" in the other.
        """
        is_bot = isinstance(entity, User) and entity.bot
        is_user = isinstance(entity, User) and not entity.bot
        is_group = isinstance(entity, Chat) or (isinstance(entity, Channel) and entity.megagroup)
        is_channel = isinstance(entity, Channel) and not entity.megagroup
        return (
            chat_id in self.config.global_exclude_ids
            or ((is_user or is_bot) and chat_id in self.config.private_exclude_ids)
            or (is_group and chat_id in self.config.groups_exclude_ids)
            or (is_channel and chat_id in self.config.channels_exclude_ids)
        )

    async def backup_all(self):
        """
        Perform backup of all configured chats.
        This is the main entry point for scheduled backups.
        """
        self._description_fetch_paused = False  # a FloodWait pauses the fetch until the next run
        self._map_previews_paused = False  # same rule for the map pictures
        self._broken_links_met = set()
        try:
            logger.info("Starting backup process...")

            # Connect to Telegram
            logger.info("Connecting to Telegram...")
            await self.client.start(phone=self.config.phone)

            # Get current user info
            me = await self.client.get_me()
            # `me.id` is stored below as owner_id because is_outgoing needs it;
            # it is not logged, and neither is the account name.
            logger.info("Logged in")

            # Store owner ID and backfill is_outgoing for existing messages
            await self.db.set_metadata("owner_id", str(me.id))
            await self.db.backfill_is_outgoing(me.id, account_id=self.account_id)

            start_time = datetime.now()

            # Store last backup time in UTC at the START of backup (not when it finishes)
            last_backup_time = utcnow_naive().isoformat() + "Z"
            await self.db.set_metadata("last_backup_time", last_backup_time)

            # Mark a backup as in progress so the viewer can show a "backing up"
            # indicator and treat partial stats as expected (issue #200). Cleared
            # in the finally block below, even if the backup raises.
            await self.db.set_metadata("backup_in_progress", "1")

            # Reset the reaction re-sweep pacing state and load the cycle cursor
            # (which chats already completed after a deferred run — #224).
            await self._load_resweep_cycle()

            # Load the set of supergroups we already adopted after a group→
            # supergroup migration (#228) so they are treated as in-scope this
            # run. Only when FOLLOW_CHAT_MIGRATIONS is on — when off nothing is
            # ever persisted and this stays empty (warning-only behaviour).
            await self._load_followed_migrations()

            # Reclaim YouTube link-preview videos a previous run downloaded (#440).
            # Once per run, not per dialog: the same video is referenced from every
            # chat the link was posted in, so the shared blob can only be reaped
            # after all of its rows are gone.
            await self._cleanup_youtube_videos()

            # Voice notes an earlier classifier filed twice (#426 residue): the Voice
            # tab showed each one twice. Rows only, and only where both twins name
            # the same file, so nothing on disk is touched.
            try:
                removed = await self.db.delete_voice_note_audio_twins(account_id=self.account_id)
                if removed:
                    logger.info(f"Removed {removed} duplicate audio row(s) shadowing voice notes")
            except Exception as e:
                logger.warning(f"Could not remove duplicate voice-note rows: {describe_exception(e)}")

            # Auto-correct filter ids missing the -100 marked prefix, against
            # this account's archived chats — the capture-side twin of the
            # viewer's DISPLAY_CHAT_IDS normalization. Runs before any
            # filtering below so a corrected exclude applies THIS run; an id
            # whose chat is not archived yet corrects on the next run (same
            # convergence the viewer accepted). Counts only, never ids (PII).
            try:
                archived_ids = {c["id"] for c in await self.db.get_all_chats(account_id=self.account_id)}
                corrected, unresolved = self.config.normalize_filter_ids(archived_ids)
                if corrected:
                    logger.warning(
                        f"Capture filters: auto-corrected {corrected} id entr{'y' if corrected == 1 else 'ies'} "
                        "to canonical peer format"
                    )
                if unresolved:
                    logger.info(
                        f"Capture filters: {unresolved} configured id entr{'y' if unresolved == 1 else 'ies'} "
                        "not in the archive yet"
                    )
            except Exception as e:
                # MagicMock configs in tests land here too; normalization is
                # strictly best-effort and must never block a backup.
                logger.debug("Filter id normalization skipped: %s", type(e).__name__)

            # Refresh *_INCLUDE_FOLDER_IDS membership before any filtering
            # decision below reads it (no-ops when the feature is unused).
            await self._sync_folder_include_filters(me.id)

            # Whitelist mode: skip expensive get_dialogs() and fetch only the
            # specified chats directly.  For accounts with many dialogs the full
            # dialog fetch can hang indefinitely (see #95).
            if self.config.whitelist_mode:
                logger.info(f"Whitelist mode: fetching {len(self.config.chat_ids)} chat(s) directly")
                filtered_dialogs = []
                archived_chat_ids = set()
                archived_dialogs = []
                explicitly_excluded_chat_ids = set()
                seen_chat_ids = set()
                # Adopted-migration supergroups (#228) are captured even in
                # whitelist mode so a followed group keeps flowing after upgrade.
                # Honor the exclude lists for the followed additions (the explicit
                # CHAT_IDS whitelist itself is never exclude-filtered). Only touch
                # the exclude sets when there is actually something followed.
                followed_to_fetch = self._followed_migration_ids
                if followed_to_fetch:
                    followed_to_fetch = followed_to_fetch - (
                        self.config.global_exclude_ids
                        | self.config.groups_exclude_ids
                        | self.config.channels_exclude_ids
                    )

                class SimpleDialog:
                    def __init__(self, entity):
                        self.entity = entity
                        self.date = datetime.now()

                all_whitelist_ids = self.config.chat_ids | followed_to_fetch
                limit = getattr(self.config, "whitelist_resolve_dialog_limit", 0)
                scan_enabled = isinstance(limit, int) and limit > 0

                unresolved: set[int] = set()
                for cid in all_whitelist_ids:
                    try:
                        entity = await self._resolve_whitelist_entity(cid)
                        filtered_dialogs.append(SimpleDialog(entity))
                        seen_chat_ids.add(cid)
                        logger.info("  → Fetched chat")
                    except Exception as e:
                        # Type only: Telethon's peer-resolution ValueError spells the id out
                        # ("Could not find the input entity for PeerUser(user_id=...)").
                        # Keep per-id first-pass misses at DEBUG; the fallback or
                        # scan-disabled branch below emits a single summary line.
                        logger.debug("  → Could not fetch chat on first pass: %s", e.__class__.__name__)
                        unresolved.add(cid)

                # Fallback for unresolved entries (#234): a bare positive user id
                # (a DM) only resolves once the session has the peer's access_hash
                # cached — channels get a hash-0 probe, users don't — so a DM the
                # session has never "seen" silently never archives. One bounded
                # iter_dialogs pass persists every seen entity's access_hash into
                # the session (a permanent self-heal) and adopts matching dialogs
                # directly. Guard order is load-bearing: `unresolved` first (most
                # runs never get here), isinstance before any comparison
                # (MagicMock ordering comparisons raise TypeError). Strictly
                # best-effort: nothing below may escape the whitelist branch.
                if scan_enabled:
                    proof_limit, known_failed = await self._load_whitelist_unresolved()
                    if limit > proof_limit:
                        # The stored ids' absence was only proven under a smaller
                        # scan bound — a bigger scan may find them. Discarding the
                        # suppression here is what makes the warning's "raise
                        # WHITELIST_RESOLVE_DIALOG_LIMIT" advice actually work.
                        known_failed = set()
                if unresolved and scan_enabled:
                    # Only NEW failures justify a scan — ids that already failed
                    # a COMPLETED scan at this bound must not re-trigger one
                    # every run. The running sweep still matches ALL unresolved
                    # ids, incl. known-failed ones: that extra coverage is free.
                    to_sweep = unresolved - known_failed
                    pending = set(unresolved)
                    pending_by_bare: dict[int, set[int]] = {}
                    for cid in pending:
                        if isinstance(cid, int):
                            pending_by_bare.setdefault(bare_peer_id(cid), set()).add(cid)
                    ambiguous_bare_ids = {bare for bare, cids in pending_by_bare.items() if len(cids) > 1}
                    resolved_in_sweep = 0
                    # Only a sweep that ran to completion (iterator exhausted, or
                    # every pending id found) PROVES absence up to `limit`. An
                    # aborted sweep (flood/timeout/error) proves nothing — its
                    # unfound ids must not be suppressed, or one unlucky run
                    # would permanently disarm this fallback and reintroduce the
                    # #234 silent skip.
                    sweep_completed = False
                    if to_sweep:
                        logger.info(
                            "Whitelist: %d of %d configured chat(s) unresolved; "
                            "scanning up to %d dialogs to warm the entity cache (#234)",
                            len(unresolved),
                            len(all_whitelist_ids),
                            limit,
                        )

                        async def _sweep() -> None:
                            nonlocal resolved_in_sweep, sweep_completed
                            # No folder/archived kwarg ON PURPOSE: with folder
                            # unspecified, Telethon returns ALL dialogs including
                            # archived ones — an unresolved DM may well be
                            # archived (#234). Do NOT reuse _get_dialogs() here:
                            # it pins folder=0/folder=1.
                            async for dialog in self.client.iter_dialogs(limit=limit):
                                matched: list[int] = []
                                if dialog.id in pending:
                                    matched = [dialog.id]
                                elif isinstance(dialog.id, int):
                                    bare = bare_peer_id(dialog.id)
                                    bare_matches = None if bare in ambiguous_bare_ids else pending_by_bare.get(bare)
                                    if bare_matches and len(bare_matches) == 1:
                                        matched = [m for m in bare_matches if m in pending]
                                if matched:
                                    # The dialog already carries the entity
                                    # get_entity would return — grab it directly
                                    # and skip a second API call.
                                    filtered_dialogs.append(SimpleDialog(dialog.entity))
                                    seen_chat_ids.add(dialog.id)
                                    for mcid in matched:
                                        pending.discard(mcid)
                                        if isinstance(mcid, int):
                                            bucket = pending_by_bare.get(bare_peer_id(mcid))
                                            if bucket is not None:
                                                bucket.discard(mcid)
                                                if not bucket:
                                                    pending_by_bare.pop(bare_peer_id(mcid), None)
                                    resolved_in_sweep += len(matched)
                                    if not pending:
                                        sweep_completed = True
                                        break
                            else:
                                sweep_completed = True

                        try:
                            await asyncio.wait_for(_sweep(), timeout=WHITELIST_RESOLVE_SWEEP_TIMEOUT_SECONDS)
                        except FloodWaitError, FloodPremiumWaitError:
                            logger.warning(
                                "Whitelist resolve: dialog scan hit a FloodWait; recovered %d chat(s) before stopping",
                                resolved_in_sweep,
                            )
                        except TimeoutError:
                            logger.warning(
                                "Whitelist resolve: dialog scan timed out after %ss; recovered %d chat(s)",
                                WHITELIST_RESOLVE_SWEEP_TIMEOUT_SECONDS,
                                resolved_in_sweep,
                            )
                        except Exception as e:
                            logger.warning(
                                "Whitelist resolve: dialog scan failed (%s); recovered %d chat(s)",
                                type(e).__name__,
                                resolved_in_sweep,
                            )
                        finally:
                            # Telethon's SQLiteSession.process_entities() writes
                            # seen entities without committing (sqlite.py:302-321);
                            # flush now so warmed access hashes survive a restart.
                            session = getattr(self.client, "session", None)
                            save_fn = getattr(session, "save", None)
                            if callable(save_fn):
                                try:
                                    saved = save_fn()
                                    if inspect.isawaitable(saved):
                                        await saved
                                except Exception as e:
                                    logger.debug("Whitelist resolve: session.save() skipped (%s)", type(e).__name__)

                    # Cheap per-id retry — even when the sweep was suppressed:
                    # the scan (or any other traffic, e.g. the listener caching
                    # the sender of an incoming DM) may have warmed the entity
                    # cache since the first pass, so a known-failed id
                    # self-heals here permanently.
                    still_failed: set[int] = set()
                    resolved_in_retry = 0
                    for cid in sorted(pending):
                        try:
                            entity = await self._resolve_whitelist_entity(cid)
                            filtered_dialogs.append(SimpleDialog(entity))
                            seen_chat_ids.add(cid)
                            resolved_in_retry += 1
                        except Exception:
                            still_failed.add(cid)

                    # Persist the suppression set. Resolved ids drop out either
                    # way. New ids are added only when the sweep COMPLETED (their
                    # absence is proven up to `limit`); after an abort only the
                    # previously-proven ids are retained, at their original proof
                    # bound. Followed-migration ids are never persisted: they are
                    # not CHAT_IDS entries (the operator guidance below does not
                    # apply to them) and an unresolvable one stays eligible for
                    # the next run's scan instead.
                    still_failed_config = still_failed & self.config.chat_ids
                    if sweep_completed:
                        await self._save_whitelist_unresolved(still_failed_config, limit)
                    else:
                        await self._save_whitelist_unresolved(still_failed_config & known_failed, proof_limit)
                    if resolved_in_sweep or resolved_in_retry:
                        logger.info(
                            "Whitelist: resolved %d of %d unresolved chat(s) (sweep %d, retry %d)",
                            resolved_in_sweep + resolved_in_retry,
                            len(unresolved),
                            resolved_in_sweep,
                            resolved_in_retry,
                        )
                    if still_failed_config:
                        logger.warning(
                            "Whitelist: %d configured chat(s) remain unresolvable and were "
                            "skipped this run. A DM (positive user id) becomes resolvable once "
                            "this account has seen the peer — message them once, add them to "
                            "contacts, or run once without CHAT_IDS; it then self-heals "
                            "permanently. If the entry is stale (deleted account or a typo), "
                            "remove it from CHAT_IDS. A dormant peer older than the newest %d "
                            "dialogs may need a higher WHITELIST_RESOLVE_DIALOG_LIMIT. "
                            "See issue #234.",
                            len(still_failed_config),
                            limit,
                        )
                    still_failed_followed = still_failed - self.config.chat_ids
                    if still_failed_followed:
                        logger.warning(
                            "Whitelist: %d followed chat(s) remain unresolvable and were skipped this run",
                            len(still_failed_followed),
                        )
                elif unresolved:
                    logger.warning(
                        "Whitelist: %d of %d configured chat(s) could not be fetched (dialog scan disabled)",
                        len(unresolved),
                        len(all_whitelist_ids),
                    )
                elif scan_enabled and known_failed:
                    # Everything resolved in the direct pass — clear stale
                    # suppressions so an id that later goes cache-cold again
                    # (e.g. after a session reset) gets a fresh scan instead of
                    # being silently retry-only forever.
                    await self._save_whitelist_unresolved(set(), limit)

            else:
                # Type-based mode: fetch full dialog list and filter
                logger.info("Fetching dialog list...")
                dialogs = await self._get_dialogs()
                logger.info(f"Found {len(dialogs)} total dialogs")

                # v6.2.0: Fetch archived dialogs
                logger.info("Fetching archived dialogs...")
                archived_dialogs = await self._get_dialogs(archived=True)
                logger.info(f"Found {len(archived_dialogs)} archived dialogs")

                # Build set of archived chat IDs for fast lookup.
                # Only trust this for chats NOT found in the regular dialog list,
                # since Telegram's API may occasionally return a chat in both lists.
                archived_chat_ids = set()
                for dialog in archived_dialogs:
                    archived_chat_ids.add(self._get_marked_id(dialog.entity))
                archived_matching_includes = archived_chat_ids & (
                    self.config.global_include_ids
                    | self.config.private_include_ids
                    | self.config.groups_include_ids
                    | self.config.channels_include_ids
                )
                logger.info(f"Archived chats matching includes: {len(archived_matching_includes)}")

                # Filter dialogs based on chat type and ID filters
                # Also delete explicitly excluded chats from database
                filtered_dialogs = []
                explicitly_excluded_chat_ids = set()
                seen_chat_ids = set()  # Track which IDs we've processed from dialogs

                for dialog in dialogs:
                    entity = dialog.entity
                    # Use marked ID (with -100 prefix for channels/supergroups) to match user config
                    chat_id = self._get_marked_id(entity)
                    seen_chat_ids.add(chat_id)

                    is_bot = isinstance(entity, User) and entity.bot
                    is_user = isinstance(entity, User) and not entity.bot
                    is_group = isinstance(entity, Chat) or (isinstance(entity, Channel) and entity.megagroup)
                    is_channel = isinstance(entity, Channel) and not entity.megagroup

                    if self._is_explicitly_excluded(chat_id, entity):
                        # Chat is explicitly excluded - mark for deletion
                        explicitly_excluded_chat_ids.add(chat_id)
                    elif self.config.should_backup_chat(chat_id, is_user, is_group, is_channel, is_bot):
                        # Chat should be backed up
                        filtered_dialogs.append(dialog)
                    elif self._is_followed_migration(chat_id):
                        # Adopted after a group→supergroup migration (#228): in
                        # scope even though it is not in any user include list.
                        filtered_dialogs.append(dialog)

                # The SAME exclusion must purge a chat wherever it lives:
                # this set was built from the regular dialog list only, so a
                # chat the user had archived in Telegram was skipped by the
                # archived loop below but never deleted — exclusion silently
                # meant "keep everything" for exactly those chats, and the
                # storage the user tried to reclaim never was.
                for dialog in archived_dialogs:
                    chat_id = self._get_marked_id(dialog.entity)
                    if chat_id not in explicitly_excluded_chat_ids and self._is_explicitly_excluded(
                        chat_id, dialog.entity
                    ):
                        explicitly_excluded_chat_ids.add(chat_id)

                # Fetch explicitly included chats that weren't in dialogs
                # This handles cases where chats don't appear in the dialog list
                # (newly created, archived, or not recently messaged)
                all_include_ids = (
                    self.config.global_include_ids
                    | self.config.private_include_ids
                    | self.config.groups_include_ids
                    | self.config.channels_include_ids
                )
                # Followed migrations (#228) are fetched explicitly too, so an
                # adopted supergroup that no longer surfaces in the dialog list
                # (e.g. not recently active) is still captured.
                missing_include_ids = (
                    (all_include_ids | self._followed_migration_ids) - seen_chat_ids - explicitly_excluded_chat_ids
                )

                if missing_include_ids:
                    logger.info(f"Fetching {len(missing_include_ids)} explicitly included chats not in regular dialogs")
                    for include_id in missing_include_ids:
                        is_in_archive = include_id in archived_chat_ids
                        try:
                            entity = await call_with_flood_retry(self.client.get_entity, include_id)

                            class SimpleDialog:
                                def __init__(self, entity):
                                    self.entity = entity
                                    self.date = datetime.now()

                            filtered_dialogs.append(SimpleDialog(entity))
                            logger.info(
                                f"  → Added chat{' [in archive]' if is_in_archive else ' [not in any dialog list]'}"
                            )
                        except Exception as e:
                            logger.warning(f"  → Could not fetch included chat: {e.__class__.__name__}")

                # Excluded chats are skipped either way; their archived rows and
                # files are deleted only when EXCLUDE_DELETE_EXISTING asks for it.
                # Count only, never chat ids (PII).
                if explicitly_excluded_chat_ids and not self.config.exclude_delete_existing:
                    logger.info(
                        f"{len(explicitly_excluded_chat_ids)} excluded chat(s) keep their archived rows and files "
                        "(EXCLUDE_DELETE_EXISTING=false)"
                    )
                elif explicitly_excluded_chat_ids:
                    logger.info(
                        f"Deleting {len(explicitly_excluded_chat_ids)} explicitly excluded chats from database..."
                    )
                    for chat_id in explicitly_excluded_chat_ids:
                        try:
                            await self.db.delete_chat_and_related_data(
                                chat_id, self.config.media_path, account_id=self.account_id
                            )
                        except Exception as e:
                            logger.error(f"Error deleting chat: {e}", exc_info=True)

            logger.info(f"Backing up {len(filtered_dialogs)} dialogs after filtering")

            if not filtered_dialogs:
                logger.info("No dialogs to back up after filtering")
                return

            # Sort dialogs: priority chats first, then by most recently active
            # Priority chats (PRIORITY_CHAT_IDS) are always processed first
            # Use .timestamp() to avoid comparing timezone-aware vs naive datetimes
            # (Saved Messages chat has UTC timezone, others may be naive)
            # Fixes: https://github.com/GeiserX/Telegram-Archive/issues/12
            priority_ids = self.config.priority_chat_ids

            def dialog_sort_key(d):
                chat_id = self._get_marked_id(d.entity)
                is_priority = chat_id in priority_ids
                timestamp = (getattr(d, "date", None) or datetime.min.replace(tzinfo=UTC)).timestamp()
                # Sort by: (not is_priority, -timestamp) so priority=True sorts first, then by recency
                return (not is_priority, -timestamp)

            filtered_dialogs.sort(key=dialog_sort_key)

            # Log priority chats if any
            if priority_ids:
                priority_count = sum(1 for d in filtered_dialogs if self._get_marked_id(d.entity) in priority_ids)
                if priority_count > 0:
                    logger.info(f"📌 {priority_count} priority chat(s) will be processed first")

            # Whitelist mode resolves entities without any dialog listing
            # (#95: the full fetch can hang), so archived-folder membership
            # comes from one batched GetPeerDialogs pass over exactly the
            # resolved peers. None means the probe failed: no is_archived is
            # written at all, preserving stored values instead of forcing a
            # wrong 0 on every run.
            archived_membership: set[int] | None = None
            if self.config.whitelist_mode and filtered_dialogs:
                archived_membership = await self._fetch_archived_membership([d.entity for d in filtered_dialogs])

            # Backup each dialog
            # v6.2.0: Check archived_chat_ids so chats in both INCLUDE_CHAT_IDS
            # and the archived folder get the correct is_archived flag immediately.
            # A chat found in the regular dialog list (seen_chat_ids) is NEVER
            # archived, even if Telegram's API also returns it in folder=1.
            total_messages = 0
            backed_up_chat_ids = set()
            for i, dialog in enumerate(filtered_dialogs, 1):
                entity = dialog.entity
                chat_id = self._get_marked_id(entity)
                if self.config.whitelist_mode:
                    is_archived = None if archived_membership is None else (chat_id in archived_membership)
                else:
                    is_archived = chat_id in archived_chat_ids and chat_id not in seen_chat_ids
                    if chat_id in archived_chat_ids and chat_id in seen_chat_ids:
                        logger.warning(
                            "  Chat appears in both regular and archived dialog lists - treating as NOT archived"
                        )
                logger.info(
                    f"[{i}/{len(filtered_dialogs)}] Backing up"
                    f"{' (archived)' if is_archived else ''}{chat_title_for_log(entity, self.config)}"
                )

                try:
                    message_count = await self._backup_dialog(dialog, is_archived=is_archived)
                    total_messages += message_count
                    backed_up_chat_ids.add(chat_id)
                    logger.info(f"  → Backed up {message_count} new messages")

                    # Optimization: after initial full run, if the most recently
                    # active chat has no new messages, we assume the rest don't either.

                except (ChannelPrivateError, ChatForbiddenError, UserBannedInChannelError) as e:
                    logger.warning(f"  → Skipped (no access): {e.__class__.__name__}")
                except Exception as e:
                    logger.error(f"  → Error backing up chat: {safe_detail(e, e)}", exc_info=not is_data_error(e))

            # v6.2.0: Backup archived dialogs that weren't already processed above.
            # Apply the same chat type/ID filters so we don't back up unintended chats.
            archived_to_backup = []
            for dialog in archived_dialogs:
                entity = dialog.entity
                chat_id = self._get_marked_id(entity)
                if chat_id in backed_up_chat_ids:
                    continue  # Already backed up with correct is_archived flag
                if chat_id in explicitly_excluded_chat_ids:
                    continue

                is_bot = isinstance(entity, User) and entity.bot
                is_user = isinstance(entity, User) and not entity.bot
                is_group = isinstance(entity, Chat) or (isinstance(entity, Channel) and entity.megagroup)
                is_channel = isinstance(entity, Channel) and not entity.megagroup

                if self.config.should_backup_chat(
                    chat_id, is_user, is_group, is_channel, is_bot
                ) or self._is_followed_migration(chat_id):
                    archived_to_backup.append(dialog)

            if archived_to_backup:
                logger.info(f"Backing up {len(archived_to_backup)} additional archived dialogs...")
                for i, dialog in enumerate(archived_to_backup, 1):
                    entity = dialog.entity
                    chat_id = self._get_marked_id(entity)
                    logger.info(f"  [Archived {i}/{len(archived_to_backup)}]{chat_title_for_log(entity, self.config)}")

                    try:
                        message_count = await self._backup_dialog(dialog, is_archived=True)
                        total_messages += message_count
                        backed_up_chat_ids.add(chat_id)
                        if message_count > 0:
                            logger.info(f"    → Backed up {message_count} new messages")
                    except (ChannelPrivateError, ChatForbiddenError, UserBannedInChannelError) as e:
                        logger.warning(f"    → Skipped (no access): {e.__class__.__name__}")
                    except Exception as e:
                        logger.error(f"    → Error: {safe_detail(e, e)}", exc_info=not is_data_error(e))
            else:
                logger.info("No additional archived dialogs to back up")

            # Persist (deferred run) or complete (clean run) the re-sweep cycle
            # (#224) — directly after the dialog loops, so a later failure in
            # topics/folders/statistics cannot drop the cursor update.
            await self._finalize_resweep_cycle()

            # Rotating full deletion and edit pass over older messages (#641),
            # only over the chats this run backed up. Its progress is saved per
            # batch, and a failure here must never cost the run its folders/stats.
            if sync_deletions_edits_older_budget(self.config) > 0:
                rotation_entities: dict[int, object] = {}
                for dialog in list(filtered_dialogs) + list(archived_to_backup):
                    dialog_chat_id = self._get_marked_id(dialog.entity)
                    if dialog_chat_id in backed_up_chat_ids:
                        rotation_entities.setdefault(dialog_chat_id, dialog.entity)
                try:
                    await self._rotate_full_sync(rotation_entities)
                except Exception as e:
                    logger.error(f"Older-message rotation failed (resumes next run): {describe_exception(e)}")

            # Reconcile group→supergroup migrations (#228): warn (count-only)
            # about tracked groups that migrated out of scope, and — when
            # FOLLOW_CHAT_MIGRATIONS is on — adopt + capture the new supergroup.
            # Guarded internally so it can never abort folders/stats below.
            await self._reconcile_migrations(list(filtered_dialogs) + list(archived_to_backup), backed_up_chat_ids)

            # v6.2.0: Backup forum topics for forum-enabled chats.
            # Idempotent backstop to the early per-dialog fetch in _backup_dialog
            # (issue #200): re-runs after messages exist so the message-inference
            # fallback can fill in any topics the API path missed.
            logger.info("Checking for forum topics...")
            all_backed_up_dialogs = list(filtered_dialogs) + list(archived_to_backup)
            for dialog in all_backed_up_dialogs:
                entity = dialog.entity
                if isinstance(entity, Channel) and getattr(entity, "forum", False):
                    chat_id = self._get_marked_id(entity)
                    try:
                        await self._backup_forum_topics(chat_id, entity)
                    except Exception as e:
                        # Don't let a topic-fetch failure abort folders/stats below.
                        logger.warning(
                            f"End-of-run forum-topic fetch failed (will retry next run): {e.__class__.__name__}"
                        )

            # v6.2.0: Backup user's chat folders
            logger.info("Backing up chat folders...")
            await self._backup_folders()

            # Calculate and cache statistics (also updates metadata for the viewer)
            duration = (datetime.now() - start_time).total_seconds()
            stats = await self.db.calculate_and_store_statistics(storage_path=self.config.backup_path)

            # Note: last_backup_time is stored at the START of backup (see beginning of backup_all)

            logger.info("=" * 60)
            logger.info("Backup completed successfully!")
            logger.info(f"Duration: {duration:.2f} seconds")
            logger.info(f"New messages: {total_messages}")
            logger.info(f"Total chats: {stats['chats']}")
            logger.info(f"Total messages: {stats['messages']}")
            logger.info(f"Total media files: {stats['media_files']}")
            logger.info(f"Total storage: {stats['total_size_mb']} MB")
            logger.info("=" * 60)

            # Retry previously failed media downloads
            await self._retry_pending_media_downloads()

            # The files of custom emoji seen in reactions: always fetched, like
            # profile photos, so DOWNLOAD_MEDIA does not gate them.
            await self._fetch_custom_emoji()

            # Run media verification if enabled
            if self.config.verify_media:
                await self._verify_and_redownload_media()

            # Transcribe what TRANSCRIPTION_TYPES names and every file whose button was pressed
            await self._drain_transcriptions()

        except Exception as e:
            # No exc_info here either — same reason. Losing the stack on a rare
            # failure is the accepted cost of the logging rule.
            logger.error(f"Backup failed: {describe_exception(e)}")
            raise
        finally:
            self._warn_broken_media_links()
            # Always clear the in-progress flag, even on failure, so the viewer
            # doesn't show a stuck "backing up" indicator after a crash (#200).
            try:
                await self.db.set_metadata("backup_in_progress", "0")
            except Exception as e:
                logger.warning(f"Failed to clear backup_in_progress flag: {e}")

    async def _fetch_custom_emoji(self) -> dict | None:
        """Fetch the files of pending custom emoji (custom_emoji.py); never fails the run.

        Skipped when the media folder is not visibly there, so a file never
        lands beside a missing volume. The table is shared by every account:
        the second account of a run finds nothing pending.
        """
        media_root = self._visible_media_root()
        if media_root is None:
            return None
        try:
            counts = await fetch_custom_emoji(self.client, self.db, media_root, call=call_with_flood_retry)
        except Exception as e:
            logger.warning(f"Custom emoji fetch failed: {type(e).__name__}")
            return None
        if counts["asked"]:
            logger.info(
                f"Custom emoji: {counts['saved']} saved, {counts['present']} already there, "
                f"{counts['unavailable']} unavailable, {counts['unsupported'] + counts['oversize']} skipped, "
                f"{counts['failed']} failed, {counts['deferred']} deferred"
            )
        if counts["flood_wait_seconds"]:
            logger.warning(f"Custom emoji paused for {counts['flood_wait_seconds']}s after a FloodWait; next run")
        return counts

    async def _drain_transcriptions(self) -> None:
        """Send new media of TRANSCRIPTION_TYPES, and every pressed file, to the transcription server.

        Runs after the two media sweeps so a file downloaded this run is
        transcribed this run (docs/TRANSCRIPTION.md). A transcription problem
        is never a backup failure: the archive is the system of record and
        the next run's drain picks up whatever this one left.
        """
        if getattr(self.config, "transcription_enabled", False) is not True:
            return
        try:
            await drain_transcriptions(self.config, self.db, account_id=self.account_id)
        except Exception as e:
            logger.warning(f"Transcription drain failed: {describe_exception(e)}")

    async def _get_dialogs(self, archived: bool = False) -> list:
        """
        Get all dialogs (chats) from Telegram.

        Args:
            archived: If True, fetch archived dialogs (folder=1)

        Returns:
            List of dialog objects

        Note: folder=0 explicitly fetches non-archived dialogs only.
        Without folder parameter, Telethon returns ALL dialogs including
        archived ones, which causes overlap with the folder=1 results.

        ``get_dialogs()`` paginates internally (~100 dialogs/page via repeated
        ``GetDialogsRequest`` calls). With the app-wide ``flood_sleep_threshold=0``
        (#124), a FloodWait on any single page aborts the whole call, and
        ``call_with_flood_retry`` restarts pagination from page 1 - so an account
        with enough dialogs to reliably trip a page's FloodWait can never finish:
        the restart re-walks the same already-successful early pages and re-trips
        the same later page every time, regardless of retry count or how far apart
        scheduled runs are (#295). ``absorb_media_floods`` (despite the name, a
        generic ref-counted threshold-raise, not media-specific) is reused here so
        Telethon absorbs floods up to ``dialog_flood_sleep_threshold`` seconds in
        place instead of raising - the same fix #232 applied to media downloads.
        """
        threshold = getattr(self.config, "dialog_flood_sleep_threshold", 0)
        async with absorb_media_floods(self.client, threshold):
            if archived:
                dialogs = await call_with_flood_retry(self.client.get_dialogs, folder=1)
            else:
                dialogs = await call_with_flood_retry(self.client.get_dialogs, folder=0)
        return dialogs

    async def reclassify_round_videos(self, chat_id: int | None = None, dry_run: bool = False) -> dict:
        """Re-type archived round videos that were captured before we could see them.

        Until 8.5.0 neither capture lane inspected ``round_message``, so every
        circular video message was archived as a plain ``video``. Roundness is
        an MTProto document attribute: it is not in the stored file, and the
        archive never kept the attributes, so it cannot be recovered offline.
        Guessing from the dimensions would circle-crop ordinary square video.

        So we ask Telegram, and cheaply: ``InputMessagesFilterRoundVideo`` is a
        server-side search that returns only round videos, so a chat with none
        costs one request. Matching rows are corrected in place -- no re-key, no
        download, no deletion.
        """
        from telethon.tl.types import InputMessagesFilterRoundVideo

        chats = (
            [chat_id]
            if chat_id is not None
            else await self.db.get_chats_with_media_type("video", account_id=self.account_id)
        )
        summary = {"chats_scanned": 0, "round_videos_found": 0, "rows_retyped": 0, "errors": 0}
        logger.info(f"Reclassifying round videos across {len(chats)} chat(s)...")

        for chat in chats:
            summary["chats_scanned"] += 1
            try:
                entity = await call_with_flood_retry(self.client.get_entity, chat)
                # iter_messages_with_flood_retry owns the flood handling for this
                # walk; it resumes from the last id it yielded rather than
                # restarting the search.
                message_ids = []
                async for message in iter_messages_with_flood_retry(
                    self.client, entity, min_id=0, reverse=True, filter=InputMessagesFilterRoundVideo()
                ):
                    message_ids.append(message.id)
                summary["round_videos_found"] += len(message_ids)
                if not message_ids:
                    continue
                if dry_run:
                    logger.info(f"[DRY RUN] would re-type {len(message_ids)} row(s) in one chat")
                    continue
                moved = await self.db.retype_media_for_messages(
                    chat, message_ids, "video_note", account_id=self.account_id
                )
                summary["rows_retyped"] += moved
                logger.info(f"Re-typed {moved} round video(s) in one chat")
            except Exception as e:
                # Chat id stays out of the log line (PII), type only.
                summary["errors"] += 1
                logger.warning(f"Could not reclassify a chat: {describe_exception(e)}")

        logger.info(
            f"Round-video reclassification done: {summary['rows_retyped']} row(s) re-typed "
            f"across {summary['chats_scanned']} chat(s), {summary['errors']} error(s)"
        )
        return summary

    def _fill_broken_row_path(self, existing: dict | None, result: dict | None) -> dict | None:
        """Put a fresh download under the broken link the row already names.

        A repair marks a row not downloaded and keeps its ``file_path``: the
        link whose ``_shared`` file is gone. The download names its file after
        the current Telegram file name, which can differ from the name that
        link holds (legacy or renamed files), so the bytes are also placed at
        the link's own target. That link, and every other link to the same
        target, resolve again, and the row keeps the path it had.
        """
        if not isinstance(existing, dict) or not isinstance(result, dict) or not result.get("downloaded"):
            return result
        if is_map_preview_name(result.get("file_name")):
            # A map picture is a new file of its own, never the bytes the old
            # ``.bin`` link of a location row named: it keeps its own path.
            return result
        old_path = resolve_stored_media_path(existing.get("file_path"), self.config.media_path)
        missing_target = self._broken_shared_link(old_path)
        new_path = resolve_stored_media_path(result.get("file_path"), self.config.media_path)
        if not missing_target or not new_path or not os.path.isfile(new_path):
            return result
        try:
            place_copy(new_path, missing_target)
        except FileExistsError:
            pass  # restored meanwhile
        except OSError as e:
            # Type only: the path carries the chat-id folder.
            logger.warning(f"Could not restore the file behind a broken media link: {type(e).__name__}")
            return result
        return {**result, "file_path": existing["file_path"]}

    def _broken_shared_link(self, path: str | None) -> str | None:
        """The missing ``_shared`` entry behind a broken chat-folder link, or None."""
        if not path:
            return None
        return broken_shared_link_target(path, os.path.join(self.config.media_path, "_shared"))

    def _warn_broken_media_links(self) -> None:
        """Tell the operator once per run that downloaded rows sit behind broken links.

        Only the rows this run read are counted; nothing scans the table. An
        archive that stored channel media before 4.0.5 can hold many more, and
        without VERIFY_MEDIA nothing else tells the operator. With VERIFY_MEDIA
        every row is checked and repaired each run, so there is nothing to add.
        Count only: never a path, chat id or file name.
        """
        met = len(getattr(self, "_broken_links_met", ()))
        if not met or getattr(self.config, "verify_media", False) is True:
            return
        logger.warning(
            f"This run met {met} downloaded media file(s) whose link into media/_shared points at nothing. "
            "An archive can hold more: run `telegram-archive check-media` to count them, "
            "then `telegram-archive check-media --repair` to restore them."
        )

    def _visible_media_root(self) -> str | None:
        """The real path of the media root when the archive's disk is visibly there, else None.

        See ``media_integrity.visible_media_root``: every path that could read a
        file as gone, and act on it, asks this first.
        """
        return visible_media_root(self.config.media_path)

    @staticmethod
    def _missing_under_root(path: str, media_root: str) -> bool:
        """True when ``path`` is missing (or a dangling link) inside a visible media root.

        See ``media_integrity.missing_under_root``.
        """
        return missing_under_root(path, media_root)

    def _leftover_path_action(self, row: dict, media_root: str | None) -> tuple[str, dict | None]:
        """What to do with a metadata-only row's leftover ``file_path``: ("clear" | "keep", recovered contact).

        Releases up to v7.28.0 gave geo, contact and poll rows a ``.bin``
        path. For geo and poll the file was never written. For a contact,
        Telethon wrote a vCard there, which may be the last copy of a contact
        Telegram no longer serves. So the path is cleared when the payload is
        kept, when the file is missing, empty or a dangling link, or when a
        contact's vCard has just been read into a payload. A non-empty file
        that does not parse keeps its path. ``media_root`` is
        ``_visible_media_root()``: with no visible media root every path is
        kept, and a file counts as missing only inside it
        (``_missing_under_root``). Nothing on disk is changed, and nothing
        read is logged.
        """
        if media_root is None:
            return "keep", None
        if row["has_payload"]:
            return "clear", None
        path = resolve_stored_media_path(row["file_path"], self.config.media_path)
        if path is None:
            return "keep", None
        if self._missing_under_root(path, media_root):
            return "clear", None
        if not os.path.isfile(path):
            return "keep", None
        try:
            size = os.path.getsize(path)
        except OSError:
            return "keep", None
        if size == 0:
            return "clear", None
        if row["type"] != "contact" or size > VCARD_MAX_BYTES:
            return "keep", None
        try:
            with open(path, "rb") as handle:
                data = handle.read(VCARD_MAX_BYTES + 1)
        except OSError:
            return "keep", None
        contact = contact_payload_from_vcard(data)
        if contact is None:
            return "keep", None
        return "clear", contact

    async def backfill_details(self, chat_id: int | None = None, apply: bool = False) -> dict:
        """Re-read from Telegram what older releases did not keep: media payloads and edit flags.

        Two work lists, read in one pass per chat:

        - Messages archived before locations, venues, live locations,
          contacts and polls were kept have a media row of the kind and no
          payload. Only the missing ``raw_data`` key is added, through
          ``add_missing_raw_data_keys``: text, dates, reactions and every key
          already there stay as they are. The leftover ``.bin`` path of these
          rows is cleared too (``_leftover_path_action``); the disk is never
          touched.
        - Messages archived before migration 034 have an ``edit_date`` and no
          ``edit_hide``, so a reaction Telegram hid shows as an edit. The flag
          is filled through ``fill_edit_hide``, the write the sync uses, and
          only when Telegram returns the ``edit_date`` the archive holds. A
          later edit time is counted (``date_changed``) and left for the
          sync, which records it as an edit.

        A third list rides on the same reads: a location, a venue or a live
        location with a point and no map picture gets its picture
        (``_backfill_map``), at most ``MAP_PREVIEW_BACKFILL_MAX_PER_RUN`` per
        run and only where DOWNLOAD_MEDIA and SKIP_MEDIA_CHAT_IDS let the
        backup fetch media and the media folder is there. The rest are counted
        as deferred and stay on the list.

        A message on every list is asked for once. Without ``apply`` it reads
        and counts but writes nothing, and fetches no picture.

        A row Telegram never answered (its batch failed, or its chat could
        not be reached for a reason other than a refusal) stays on the work
        list and keeps its path this run, so a transient error never turns
        into a vCard read in place of the full payload. A FloodWait that
        ``call_with_flood_retry`` could not sleep out stops the run for this
        account (``flood_wait_seconds``) rather than send more requests
        Telegram will refuse.

        The rows still missing a key or a flag are the work list, so an
        interrupted run resumes by running again and a second run fills
        nothing new. Counts only are logged: a location or a phone number is
        message content.
        """
        groups = await self.db.get_payload_backfill_rows(account_id=self.account_id, chat_id=chat_id)
        self._map_backfill_attempts = 0
        self._map_previews_paused = False  # a FloodWait pauses the pictures until the next run
        # Rows read this run that may fetch a picture. A row listed only for
        # its picture is read only while this is under the cap, so a run past
        # the cap reads no message it would fetch nothing for.
        map_slots_taken = 0
        if chat_id is not None:
            chats = {chat_id}
        else:
            # The chats table drives the edit list, one bounded query per chat.
            chats = set(await self.db.get_chats_with_messages(account_id=self.account_id))
        summary = _empty_backfill_summary()
        kinds, edits, maps = summary["kinds"], summary["edits"], summary["maps"]
        prefix = "" if apply else "[DRY RUN] "
        logger.info(f"{prefix}Backfilling details across {len(chats | set(groups))} chat(s)...")
        media_root = self._visible_media_root()
        if media_root is None:
            logger.warning(
                f"{prefix}The media folder is missing, unreadable or empty here; every leftover path is kept "
                "and no map picture is fetched"
            )
        first_call = True

        for chat in sorted(chats | set(groups)):
            rows = groups.get(chat, [])
            # {message_id: the edit_date the archive holds}
            unflagged = dict(await self.db.get_edit_hide_backfill_rows(chat, account_id=self.account_id))
            if not rows and not unflagged:
                continue
            if not self._map_backfill_allowed(chat, media_root):
                if media_root is None:
                    # Left for a run that can store them, so counted as
                    # deferred: a run here must not read as "all done".
                    maps["deferred"] += sum(1 for row in rows if row.get("needs_map"))
                # No picture is fetched here, so a row listed for one only is not read.
                rows = [row for row in rows if not row.get("needs_map") or not row["has_payload"] or row["file_path"]]
                for row in rows:
                    row["needs_map"] = False
                    row["maps_allowed"] = False
                if not rows and not unflagged:
                    continue
            summary["chats_scanned"] += 1
            for row in rows:
                if row["has_payload"] and row["file_path"]:
                    kinds[row["type"]]["already_present"] += 1
            missing = [row for row in rows if not row["has_payload"]]
            payload_rows: dict[int, list[dict]] = {}
            for row in rows:
                map_only = row["has_payload"] and not row["file_path"] and row.get("needs_map")
                if map_only and map_slots_taken >= MAP_PREVIEW_BACKFILL_MAX_PER_RUN:
                    # Its picture waits for the next run, and so does its read.
                    maps["deferred"] += 1
                    continue
                if row.get("needs_map") or (not row["has_payload"] and row["type"] in MAP_PREVIEW_TYPES):
                    map_slots_taken += 1
                if not row["has_payload"] or row.get("needs_map"):
                    payload_rows.setdefault(row["message_id"], []).append(row)
            # Each message once, whichever lists it is on.
            ids = sorted(set(payload_rows) | set(unflagged))
            # Message ids Telegram never answered for: their paths stay this run.
            unanswered: set[int] = set()
            entity = None
            if ids:
                try:
                    entity = await call_with_flood_retry(self.client.get_entity, chat)
                except (FloodWaitError, FloodPremiumWaitError) as e:
                    summary["flood_wait_seconds"] = e.seconds
                    break
                except (ChannelPrivateError, ChatAdminRequiredError) as e:
                    # A refusal: Telegram answered that it no longer serves this chat.
                    # Type name only: the error text can name the peer.
                    summary["chats_unavailable"] += 1
                    for row in missing:
                        kinds[row["type"]]["not_served"] += 1
                    maps["not_served"] += sum(1 for row in rows if row.get("needs_map"))
                    edits["not_served"] += len(unflagged)
                    logger.warning(f"A chat is no longer served by Telegram ({type(e).__name__}); skipped")
                except Exception as e:
                    summary["errors"] += 1
                    unanswered.update(ids)
                    logger.warning(f"Could not reach a chat ({type(e).__name__}); its rows stay for the next run")
            if entity is not None:
                for start in range(0, len(ids), PAYLOAD_BACKFILL_BATCH):
                    batch = ids[start : start + PAYLOAD_BACKFILL_BATCH]
                    if not first_call:
                        await asyncio.sleep(PAYLOAD_BACKFILL_PAUSE_SECONDS)
                    first_call = False
                    try:
                        messages = await call_with_flood_retry(self.client.get_messages, entity, ids=batch)
                    except (FloodWaitError, FloodPremiumWaitError) as e:
                        summary["flood_wait_seconds"] = e.seconds
                        unanswered.update(ids[start:])
                        break
                    except Exception as e:
                        # The rows stay on the work list for the next run.
                        summary["errors"] += 1
                        unanswered.update(batch)
                        logger.warning(f"Could not read a batch of messages ({type(e).__name__})")
                        continue
                    # Matched by id, never by position.
                    by_id = {getattr(m, "id", None): m for m in messages or [] if m is not None}
                    for message_id in batch:
                        message = by_id.get(message_id)
                        for row in payload_rows.get(message_id, ()):
                            listed_for_payload = not row["has_payload"]
                            if listed_for_payload:
                                await self._backfill_payload(chat, row, message, apply, kinds)
                            if row.get("maps_allowed", True) and not summary["flood_wait_seconds"]:
                                await self._backfill_map(chat, row, message, apply, summary, listed_for_payload)
                        if message_id in unflagged:
                            await self._backfill_edit_hide(
                                chat, message_id, unflagged[message_id], message, apply, edits
                            )
                    if summary["flood_wait_seconds"]:
                        # A map picture met a FloodWait too long to sleep out:
                        # the batches not read keep their paths, as above.
                        unanswered.update(ids[start + len(batch) :])
                        break

            for row in rows:
                if not row["file_path"] or row["message_id"] in unanswered:
                    continue
                action, contact = self._leftover_path_action(row, media_root)
                if action == "keep":
                    summary["paths_kept"] += 1
                    continue
                if contact is not None:
                    if apply and not await self._store_recovered_contact(chat, row["message_id"], contact):
                        # The content is in neither raw_data nor anywhere else: the path stays.
                        summary["paths_kept"] += 1
                        continue
                    summary["vcards_recovered"] += 1
                if row.get("map_saved"):
                    # The map picture took the leftover path's place on the row.
                    summary["paths_cleared"] += 1
                elif apply:
                    # Only while the row still holds the listed path: a picture
                    # stored meanwhile is never cleared.
                    if await self.db.clear_metadata_media_path(
                        chat, row["media_id"], account_id=self.account_id, file_path=row["file_path"]
                    ):
                        summary["paths_cleared"] += 1
                else:
                    summary["paths_cleared"] += 1

            if summary["flood_wait_seconds"]:
                break

        try:
            await self._backfill_custom_emoji(chat_id, apply, media_root, summary)
        except Exception as e:
            summary["errors"] += 1
            logger.warning(f"{prefix}Custom emoji backfill failed ({type(e).__name__}); run again later")

        if summary["flood_wait_seconds"]:
            logger.warning(
                f"{prefix}Details backfill stopped after a FloodWait of {summary['flood_wait_seconds']}s; "
                "run again later"
            )
        filled = sum(k["filled"] for k in kinds.values())
        not_served = sum(k["not_served"] for k in kinds.values())
        logger.info(
            f"{prefix}Details backfill done: {filled} payload(s) filled, {not_served} not served by Telegram; "
            f"edit flags: {edits['hidden']} hidden, {edits['shown']} shown, {edits['date_changed']} with a later "
            f"edit time, {edits['not_served']} not served; {summary['chats_unavailable']} chat(s) unavailable, "
            f"{summary['paths_cleared']} leftover path(s) cleared, {summary['paths_kept']} kept, "
            f"{summary['errors']} error(s); map pictures: {maps['saved']} saved, {maps['not_served']} not served, "
            f"{maps['no_point']} with no point, {maps['deferred']} deferred, {maps['errors']} error(s); "
            f"custom emoji: {summary['emoji']['collected']} collected, {summary['emoji']['saved']} saved, "
            f"{summary['emoji']['unavailable']} unavailable, {summary['emoji']['deferred']} deferred"
        )
        return summary

    async def _backfill_custom_emoji(
        self, chat_id: int | None, apply: bool, media_root: str | None, summary: dict
    ) -> None:
        """Collect the custom emoji this account's archive holds and fetch their files.

        The ids come from its reactions and their history, and from the
        entities of its messages and their earlier versions.

        Every id found gets a ``custom_emoji`` row if it has none, and a row
        not downloaded whose skip reason may change (none, 'unavailable',
        'failed') is marked for a new download: attempts back to 0. Nothing is
        deleted. With ``apply`` the same bounded fetch the backup runs follows;
        the dry run only counts (``saved`` is what a run would fetch).
        """
        emoji = summary["emoji"]
        ids = await self.db.get_reaction_custom_emoji_ids(account_id=self.account_id, chat_id=chat_id)
        ids |= await self.db.get_text_custom_emoji_ids(account_id=self.account_id, chat_id=chat_id)
        emoji["collected"] = len(ids)
        if not apply:
            rows = await self.db.get_custom_emoji(ids)
            wanted = sum(
                1
                for document_id in ids
                if document_id not in rows
                or (
                    not rows[document_id]["downloaded"]
                    and rows[document_id]["skip_reason"] in (None, "unavailable", "failed")
                )
            )
            emoji["saved"] = min(wanted, CUSTOM_EMOJI_MAX_PER_RUN)
            emoji["deferred"] = wanted - emoji["saved"]
            return
        await self.db.note_custom_emoji(ids)
        await self.db.rearm_custom_emoji(ids)
        if media_root is None or summary["flood_wait_seconds"]:
            # Left for a run that can store them or that Telegram will answer.
            emoji["deferred"] = await self.db.count_pending_custom_emoji(CUSTOM_EMOJI_MAX_ATTEMPTS)
            return
        counts = await fetch_custom_emoji(self.client, self.db, media_root, call=call_with_flood_retry)
        emoji["saved"] = counts["saved"] + counts["present"]
        emoji["unavailable"] = counts["unavailable"]
        emoji["deferred"] = counts["deferred"]
        if counts["flood_wait_seconds"]:
            summary["flood_wait_seconds"] = counts["flood_wait_seconds"]

    def _map_backfill_allowed(self, chat: int, media_root: str | None) -> bool:
        """True when backfill-details may fetch map pictures for this chat.

        The gate the backup's own media row passes (DOWNLOAD_MEDIA,
        SKIP_MEDIA_CHAT_IDS), and a media folder that is visibly there, so a
        picture never lands beside a missing volume.
        """
        return media_root is not None and bool(self.config.should_download_media_for_chat(chat))

    async def _backfill_map(
        self, chat: int, row: dict, message: object | None, apply: bool, summary: dict, listed_for_payload: bool
    ) -> None:
        """Fetch and store the map picture of one listed location row, and count it.

        Only for a location, a venue or a live location that holds its
        payload now and no picture yet, read back as the same kind. The
        picture goes on the row as its file (``insert_media``), which also
        takes the place of a leftover path. A row read only for its payload
        that Telegram did not serve is already counted there.
        """
        maps = summary["maps"]
        if row["type"] not in MAP_PREVIEW_TYPES or is_map_preview_name(row.get("file_name")) or not row["has_payload"]:
            return
        media = getattr(message, "media", None) if message is not None else None
        built = extract_media_payload(media, seen_at=message_seen_at(message)) if media is not None else None
        if built is None or built[0] != row["type"]:
            if not listed_for_payload:
                maps["not_served"] += 1
                await self._mark_map_not_served(chat, row, apply)
            return
        if map_point(media) is None:
            maps["no_point"] += 1
            await self._mark_map_not_served(chat, row, apply)
            return
        attempted = getattr(self, "_map_backfill_attempts", 0)
        if attempted >= MAP_PREVIEW_BACKFILL_MAX_PER_RUN:
            maps["deferred"] += 1
            return
        self._map_backfill_attempts = attempted + 1
        if not apply:
            maps["saved"] += 1
            return
        if attempted:
            await asyncio.sleep(PAYLOAD_BACKFILL_PAUSE_SECONDS)
        result = await self._map_preview(media, chat)
        status = result.get("status")
        if status == "flood":
            summary["flood_wait_seconds"] = result.get("seconds") or 1
            return
        if status in ("not_served", "no_point"):
            maps[status] += 1
            await self._mark_map_not_served(chat, row, apply)
            return
        if status != "saved":
            maps["errors"] += 1
            return
        written = await self.db.insert_media(
            {
                "id": row["media_id"],
                "type": row["type"],
                "message_id": row["message_id"],
                "chat_id": chat,
                "file_name": result["file_name"],
                "file_path": result["file_path"],
                "file_size": result["file_size"],
                "mime_type": result["mime_type"],
                "width": result["width"],
                "height": result["height"],
                "downloaded": True,
                "download_date": utcnow_naive(),
            },
            account_id=self.account_id,
        )
        if written is None:
            maps["errors"] += 1
            return
        maps["saved"] += 1
        row["file_name"] = result["file_name"]
        row["map_saved"] = True

    async def _mark_map_not_served(self, chat: int, row: dict, apply: bool) -> None:
        """Mark a location row Telegram serves no picture for, so later runs do not ask again.

        Only ``skip_reason`` is written: no file field and no ``downloaded``
        key, so insert_media keeps everything the row holds. A picture stored
        later clears the mark (insert_media with ``downloaded``).
        """
        if not apply:
            return
        await self.db.insert_media(
            {
                "id": row["media_id"],
                "type": row["type"],
                "message_id": row["message_id"],
                "chat_id": chat,
                "skip_reason": MAP_NOT_SERVED_REASON,
            },
            account_id=self.account_id,
        )

    async def _backfill_payload(self, chat: int, row: dict, message: object | None, apply: bool, kinds: dict) -> None:
        """Add the payload Telegram returned for one listed media row, and count it."""
        built = extract_media_payload(message.media, seen_at=message_seen_at(message)) if message is not None else None
        if built is None or built[0] != row["type"]:
            kinds[row["type"]]["not_served"] += 1
            return
        key, payload = built
        added = True
        if apply:
            added = await self.db.add_missing_raw_data_keys(
                chat, row["message_id"], {key: payload}, account_id=self.account_id
            )
        kinds[row["type"]]["filled" if added else "already_present"] += 1
        row["has_payload"] = True

    async def _backfill_edit_hide(
        self, chat: int, message_id: int, stored_edit_date: datetime, message: object | None, apply: bool, edits: dict
    ) -> None:
        """Fill the unknown edit flag of one listed row from Telegram's read, and count it.

        Only for the edit_date the archive holds: a later one is a new edit
        the sync records, and its flag belongs to that edit.
        """
        if message is None:
            edits["not_served"] += 1
            return
        remote_edit_date = message.edit_date
        if remote_edit_date is not None and remote_edit_date.tzinfo is not None:
            remote_edit_date = remote_edit_date.replace(tzinfo=None)
        if remote_edit_date != stored_edit_date:
            edits["date_changed"] += 1
            return
        edit_hide = message_edit_hide(message)
        if apply and not await self.db.fill_edit_hide(
            chat, message_id, remote_edit_date, edit_hide, account_id=self.account_id
        ):
            # Another writer filled the flag or moved the edit since the list was read.
            edits["already_filled"] += 1
            return
        edits["hidden" if edit_hide else "shown"] += 1

    async def _store_recovered_contact(self, chat: int, message_id: int, contact: dict) -> bool:
        """Add a contact read from its vCard file; True when the row now holds a ``contact`` key.

        A concurrent writer that stored the key first also counts: the
        content is in raw_data either way. Anything else (the message row is
        gone, its raw_data does not parse) is False, and the path must stay.
        """
        if await self.db.add_missing_raw_data_keys(chat, message_id, {"contact": contact}, account_id=self.account_id):
            return True
        return await self.db.raw_data_has_key(chat, message_id, "contact", account_id=self.account_id)

    async def _verify_and_redownload_media(self) -> None:
        """
        Verify all media files on disk and re-download missing/corrupted ones.

        This method:
        1. Queries all media records marked as downloaded
        2. Checks if files exist on disk
        3. Optionally verifies file size matches DB record
        4. Re-downloads missing/corrupted files from Telegram

        Edge cases handled:
        - File missing on disk: re-download
        - File is 0 bytes: re-download (interrupted download)
        - File size mismatch: re-download (corrupted)
        - Message deleted on Telegram: log warning, skip
        - Chat inaccessible: log warning, skip chat
        - Media expired: log warning, skip
        """
        logger.info("=" * 60)
        logger.info("Starting media verification...")
        if self._visible_media_root() is None:
            # Every stored path would read as missing, and each would be fetched
            # again and, on failure, marked not downloaded.
            logger.warning(
                "Media verification skipped: the media folder is missing, unreadable or empty here. Nothing was changed"
            )
            logger.info("=" * 60)
            return

        missing_files = []
        corrupted_files = []
        skipped_symlinks = 0
        broken_links = 0
        checked = 0

        # Phase 1: stream batches and keep only the records needing a
        # re-download. The full-table materialization this replaces held every
        # row in memory at once and OOM-killed the 256m backup container on
        # large archives; the issue lists stay bounded by actual damage.
        async for batch in self.db.iter_media_for_verification(account_id=self.account_id):
            for record in batch:
                checked += 1
                # Resolve BEFORE stat()ing. A Telegram Desktop import stores
                # file_path relative to the media root, so the raw value used to
                # resolve against the process CWD and every imported file was
                # judged missing and re-downloaded (#310). Stash the resolved
                # value on the record: Phase 2 and the recovery path must stat
                # exactly the file Phase 1 judged.
                file_path = resolve_stored_media_path(record.get("file_path"), self.config.media_path)
                record["_resolved_path"] = file_path
                if not file_path:
                    continue
                # A location, contact or poll has no file to check. Older
                # releases gave some such rows a .bin path and a link; that
                # path is a leftover, not a missing file.
                if record.get("type") in METADATA_ONLY_MEDIA_TYPES:
                    continue

                # Detect "truly missing" via lexists so an existing symlink
                # whose ultimate target is unreachable (e.g. git-annex object
                # outside the bind mount) is not flagged for re-download.
                # Re-downloading it would atomic-rename a regular file on top
                # of the symlink, mutating an archived working tree (issue #143).
                if not os.path.lexists(file_path):
                    missing_files.append(record)
                    continue

                # Trust symlinks: their content is managed externally and may
                # be unreachable from this process. We cannot meaningfully
                # check size or emptiness without following the link. A link
                # into _shared whose _shared entry is gone is the one
                # exception: nothing anywhere holds its bytes, and trusting it
                # is how such links survived unnoticed for months.
                if os.path.islink(file_path):
                    if self._broken_shared_link(file_path):
                        broken_links += 1
                        missing_files.append(record)
                    else:
                        skipped_symlinks += 1
                    continue

                # Check if file is empty (interrupted download)
                if os.path.getsize(file_path) == 0:
                    corrupted_files.append(record)
                    continue

                # Check file size matches (if we have the expected size)
                expected_size = record.get("file_size")
                if expected_size and expected_size > 0:
                    actual_size = os.path.getsize(file_path)
                    # Allow 1% tolerance for size differences (encoding variations)
                    if abs(actual_size - expected_size) > expected_size * 0.01:
                        corrupted_files.append(record)

        logger.info(f"Checked {checked} media records to verify")

        # A missing file is first looked for on disk: under its name elsewhere
        # in _shared, in the chat's other id-form folder, or at another row
        # with the same content hash. Only what has no copy goes to Telegram.
        restored = 0
        if missing_files:
            still_missing = []
            for record in missing_files:
                outcome = await repair_media_row(
                    self.db, record, self.config.media_path, account_id=self.account_id, refetch=False
                )
                if outcome in (RESTORED, PRESENT):
                    restored += 1
                else:
                    still_missing.append(record)
            missing_files = still_missing
            logger.info(f"Restored {restored} missing media files from copies on disk ({broken_links} broken links)")

        total_issues = len(missing_files) + len(corrupted_files)
        if total_issues == 0:
            msg = "✓ All media files verified - no issues found"
            if skipped_symlinks:
                msg += f" ({skipped_symlinks} symlink entries skipped)"
            logger.info(msg)
            logger.info("=" * 60)
            return

        logger.info(f"Found {len(missing_files)} missing files, {len(corrupted_files)} corrupted files")
        logger.info("Starting re-download process...")

        # Phase 2: Re-download missing/corrupted files
        files_to_redownload = missing_files + corrupted_files

        # Group by chat_id for efficient fetching
        by_chat: dict[int, list[dict]] = {}
        for record in files_to_redownload:
            chat_id = record.get("chat_id")
            if chat_id:
                by_chat.setdefault(chat_id, []).append(record)

        redownloaded = 0
        failed = 0

        for chat_id, records in by_chat.items():
            # Skip media verification for chats in skip list
            if chat_id in self.config.skip_media_chat_ids:
                logger.debug("Skipping media verification for chat (in SKIP_MEDIA_CHAT_IDS)")
                continue

            try:
                # Get message IDs to fetch
                message_ids = [r["message_id"] for r in records if r.get("message_id")]
                if not message_ids:
                    continue

                # Fetch messages from Telegram in batch
                try:
                    messages = await call_with_flood_retry(self.client.get_messages, chat_id, ids=message_ids)
                except Exception as e:
                    logger.warning(f"Cannot access chat for media verification: {e.__class__.__name__}")
                    failed += len(records)
                    continue

                # Create a map of message_id -> message
                msg_map = {}
                for msg in messages:
                    if msg:  # msg can be None if message was deleted
                        msg_map[msg.id] = msg

                # Re-download each file
                for record in records:
                    msg_id = record.get("message_id")
                    msg = msg_map.get(msg_id)

                    if not msg:
                        logger.warning("Message was deleted - cannot recover media")
                        failed += 1
                        continue

                    if not msg.media:
                        logger.warning("Message no longer has media - cannot recover")
                        failed += 1
                        continue

                    backup_path = None
                    try:
                        # An edit replaced this message's media since the record
                        # was written: the record is kept as a media version with
                        # the file it names, and the new media is downloaded into
                        # a new row by _process_media below. Its file is not the
                        # one to replace, so it is not sidestepped.
                        replaced = await self._keep_replaced_media(msg, chat_id, "backup")
                        if replaced:
                            # The edit that replaced it moves edit_date, as the
                            # sync and the listener move it: the next sync sees
                            # the new media already in place and moves nothing.
                            await self._apply_edit(msg, chat_id, "backup", media_changed=True)
                        # A corrupted file is sidestepped, never pre-deleted: the
                        # replacement must be in hand before the original goes.
                        # Pre-deleting meant a failed re-download left the file
                        # destroyed while the row kept claiming downloaded=1
                        # (9t6.5.12) — and for media that cannot be re-fetched at
                        # all (HTML-imported, #310) it was guaranteed loss.
                        # lexists catches dangling symlinks.
                        # The resolved path, not the raw one: the comment above
                        # names HTML-imported media as the reason this sidestep
                        # exists, yet the raw value never resolved for exactly
                        # those rows, so the net was inert where it mattered most.
                        file_path = record.get("_resolved_path") or resolve_stored_media_path(
                            record.get("file_path"), self.config.media_path
                        )
                        # A broken link is not sidestepped: it holds nothing, and
                        # the download fills its _shared entry in place.
                        if (
                            not replaced
                            and file_path
                            and os.path.lexists(file_path)
                            and not self._broken_shared_link(file_path)
                        ):
                            backup_path = file_path + ".verify-bak"
                            os.replace(file_path, backup_path)

                        # Re-download using existing method
                        result = await self._process_media(msg, chat_id)
                        if result and result.get("downloaded"):
                            # Insert media record (message already exists for re-downloads)
                            await self.db.insert_media(result, account_id=self.account_id)
                            redownloaded += 1
                            # Best-effort only: once the replacement is inserted,
                            # nothing may fall into the recovery path — restoring
                            # the sidestepped file NOW would put corrupted bytes
                            # over the fresh ones while the row names the new file.
                            if backup_path and os.path.lexists(backup_path):
                                try:
                                    os.remove(backup_path)
                                except OSError as e:
                                    logger.debug(f"Could not remove sidestep backup: {type(e).__name__}")
                            logger.debug("Re-downloaded media for message")
                        else:
                            failed += 1
                            await self._recover_failed_verification(record, backup_path)
                            logger.warning("Failed to re-download media for message")
                    except Exception as e:
                        failed += 1
                        await self._recover_failed_verification(record, backup_path)
                        logger.error(f"Error re-downloading media for message: {describe_exception(e)}")

            except Exception as e:
                logger.error(f"Error processing chat for media verification: {describe_exception(e)}")
                failed += len(records)

        logger.info("=" * 60)
        logger.info("Media verification completed!")
        logger.info(f"Re-downloaded: {redownloaded} files")
        logger.info(f"Failed/Unrecoverable: {failed} files")
        logger.info("=" * 60)

    async def _recover_failed_verification(self, record: dict, backup_path: str | None) -> None:
        """Best-effort recovery when a verification re-download failed.

        A sidestepped original goes back where it was — a corrupted file beats
        a missing one, and for media Telegram can no longer serve it is the
        only copy in existence. A genuinely missing file flips its row to
        downloaded=0 via mark_media_for_redownload, so the pending-download
        retry owns it instead of the row lying about a file that is not there.
        Never raises: recovery failing must not abort the verification sweep.
        """
        file_path = record.get("_resolved_path") or resolve_stored_media_path(
            record.get("file_path"), self.config.media_path
        )
        if backup_path and file_path and os.path.lexists(backup_path):
            try:
                os.replace(backup_path, file_path)
                return  # original preserved; the row stays truthful
            except OSError as e:
                logger.warning(f"Could not restore sidestepped media file: {type(e).__name__}")
        # Nothing was sidestepped and the file is still there: the re-download
        # failed for its own reasons (deleted upstream, expired, inaccessible),
        # not because the archive lost bytes. Flipping downloaded=0 here would
        # discard a good file's pointer and queue a pointless retry — which is
        # what every imported row got, since none of them ever resolved (#310).
        if file_path and os.path.lexists(file_path) and not self._broken_shared_link(file_path):
            return
        # Only a file provably gone is handed back: the media folder is visibly
        # there and the row's folder exists under it. A share that dropped
        # mid-run makes every file read as missing.
        if not self._missing_under_root(file_path, self._visible_media_root()):
            return
        media_id = record.get("id")
        if media_id is None:
            return
        try:
            # A broken link keeps its path, so the download fills its target.
            await self.db.mark_media_for_redownload(
                media_id, account_id=self.account_id, keep_path=bool(self._broken_shared_link(file_path))
            )
        except Exception as e:
            logger.warning(f"Could not mark media for re-download: {type(e).__name__}")

    async def _retry_pending_media_downloads(self) -> None:
        """Retry downloading media that previously failed.

        Picks up records with downloaded=0 (excluding metadata-only types
        like contact/geo/poll) and re-attempts the download from Telegram.
        Respects MAX_MEDIA_SIZE_BYTES — files that still exceed the limit
        are skipped silently.
        """
        # Settle which not-downloaded rows are the operator's own choice
        # (size cap, media-type whitelist, SKIP_MEDIA_CHAT_IDS) before the
        # drain, so the viewer calls them skipped rather than pending, and
        # un-marks rows a relaxed setting now covers (#465). Rows from before
        # 030 get classified here.
        reasons = await self.db.reconcile_media_skip_reasons(
            self.config.get_max_media_size_bytes(),
            account_id=self.account_id,
            media_types=self.config.download_media_types,
            document_mime_types=self.config.download_document_mime_types,
            document_mime_extensions=self.config.download_document_mime_extensions,
            skip_media_chat_ids=self.config.skip_media_chat_ids,
        )
        # isinstance: the drain's tests wire ``db`` as a bare AsyncMock.
        if isinstance(reasons, dict) and any(reasons.values()):
            logger.info(
                "Media skip reasons: %d over the size cap, %d outside the media filter, %d cleared",
                reasons["oversize"],
                reasons["filtered"],
                reasons["cleared"],
            )
        pending = await self.db.get_pending_media_downloads(
            self.config.get_max_media_size_bytes(),
            self.config.max_media_download_attempts,
            exclude_chat_ids=self.config.skip_media_chat_ids,
            account_id=self.account_id,
            media_types=self.config.download_media_types,
            document_mime_types=self.config.download_document_mime_types,
            document_mime_extensions=self.config.download_document_mime_extensions,
        )
        # Surface (don't silently swallow) files given up after hitting the retry cap —
        # the silent-loss failure mode #212 was about. Count only (no chat/file names, PII).
        capped = await self.db.count_capped_media_downloads(
            self.config.max_media_download_attempts, account_id=self.account_id
        )
        if capped:
            logger.warning(
                f"{capped} media file(s) permanently skipped after "
                f"{self.config.max_media_download_attempts} failed download attempts "
                f"(raise MEDIA_MAX_DOWNLOAD_ATTEMPTS to retry them)"
            )
        if not pending:
            return

        logger.info("=" * 60)
        logger.info(f"Retrying {len(pending)} pending media downloads...")

        # Group by chat_id for efficient batch fetching
        by_chat: dict[int, list[dict]] = {}
        for record in pending:
            chat_id = record.get("chat_id")
            if chat_id:
                by_chat.setdefault(chat_id, []).append(record)

        downloaded = 0
        skipped = 0
        failed = 0
        twins_removed = 0

        for chat_id, records in by_chat.items():
            if chat_id in self.config.skip_media_chat_ids:
                skipped += len(records)
                continue

            try:
                message_ids = [r["message_id"] for r in records if r.get("message_id")]
                if not message_ids:
                    continue

                try:
                    messages = await call_with_flood_retry(self.client.get_messages, chat_id, ids=message_ids)
                except Exception as e:
                    logger.warning(f"Cannot access chat for pending media retry: {e.__class__.__name__}")
                    failed += len(records)
                    continue

                msg_map = {}
                for msg in messages:
                    if msg:
                        msg_map[msg.id] = msg

                for record in records:
                    msg_id = record.get("message_id")
                    msg = msg_map.get(msg_id)

                    if not msg:
                        # The message is gone on Telegram — the one provably
                        # permanent failure. Count it, or this row re-requests
                        # the id on every run forever and never converges on
                        # MEDIA_MAX_DOWNLOAD_ATTEMPTS (#212's cap).
                        await self.db.increment_media_download_attempts(record["id"], account_id=self.account_id)
                        skipped += 1
                        continue

                    if not msg.media:
                        # Still exists but no longer carries media: equally
                        # permanent for this pending row.
                        await self.db.increment_media_download_attempts(record["id"], account_id=self.account_id)
                        skipped += 1
                        continue

                    if not self.config.download_youtube_videos and is_youtube_preview_video(msg.media):
                        # Declined by configuration, not failing: charging it an
                        # attempt would walk this row to MEDIA_MAX_DOWNLOAD_ATTEMPTS
                        # and have the run warn that it gave up on a file nobody
                        # asked it to fetch. Left pending, so turning
                        # DOWNLOAD_YOUTUBE_VIDEOS on downloads it on the next run.
                        skipped += 1
                        continue

                    # A row declined by DOWNLOAD_MEDIA_TYPES / DOWNLOAD_DOCUMENT_MIME_TYPES
                    # or by MAX_MEDIA_SIZE_MB is configuration, not failure: no attempt
                    # charge, so relaxing the setting picks it up. _process_media makes
                    # that call against the live message and returns the skip row with
                    # its reason and the metadata (name, MIME, size) the SQL mirror
                    # lacked, so reconcile_media_skip_reasons can classify it next run
                    # and the viewer stops promising a download (#465). Before, the
                    # decline wrote nothing and such a row stayed "pending" forever.
                    #
                    # Re-attempt _process_media (which handles size checks internally).
                    # Count each unsuccessful re-attempt so a permanently-failing file
                    # (e.g. a filename too long for the target filesystem, #212) stops
                    # being re-fetched once it hits MEDIA_MAX_DOWNLOAD_ATTEMPTS.
                    try:
                        result = await self._process_media(msg, chat_id)
                        if result and result.get("replaced") is True:
                            # This read's edit replaced the media: its edit_date
                            # moves, as the sync and the listener move it.
                            await self._apply_edit(msg, chat_id, "backup", media_changed=True)
                        if result and result.get("skip_reason"):
                            await self.db.insert_media(result, account_id=self.account_id)
                            skipped += 1
                        elif result and result.get("downloaded"):
                            await self.db.insert_media(result, account_id=self.account_id)
                            removed = 0
                            if result.get("id") != record["id"]:
                                # The message's file is held by ANOTHER row: _process_media
                                # resolves a message to its canonical row (downloaded first,
                                # then lowest id), so this pending row is a leftover twin
                                # from before #426 made the row, not the type, the identity.
                                # Counting it as downloaded left it pending with its attempt
                                # counter untouched, so it was re-requested from Telegram on
                                # every run and reported as a download that never happened.
                                # Only the row goes; the file belongs to the canonical row.
                                # When an edit replaced the media, this row was kept as a
                                # media version and re-keyed: nothing is left under its id,
                                # nothing is removed, and the download counts as one.
                                removed = await self.db.delete_media_records([record["id"]], account_id=self.account_id)
                            if removed:
                                twins_removed += 1
                            else:
                                downloaded += 1
                        else:
                            await self.db.increment_media_download_attempts(record["id"], account_id=self.account_id)
                            skipped += 1
                    except Exception as e:
                        logger.debug(f"Retry failed for pending media: {e}")
                        await self.db.increment_media_download_attempts(record["id"], account_id=self.account_id)
                        failed += 1

            except Exception as e:
                logger.error(f"Error retrying pending media for chat: {e}")
                failed += len(records)

        if downloaded > 0 or failed > 0 or twins_removed > 0:
            summary = f"Pending media retry: {downloaded} downloaded, {skipped} skipped, {failed} failed"
            if twins_removed:
                summary += f", {twins_removed} duplicate row(s) removed"
            logger.info(summary)
        else:
            logger.info("Pending media retry: no actionable items")
        logger.info("=" * 60)

    @staticmethod
    def _message_failure_key(chat_id: int, account_id: int) -> str:
        """Metadata KV key holding one (account, chat) message-failure record.

        Chat ids collide across accounts since 8.0, so the key carries the
        account; account 1 keeps the bare legacy key (#313 review).
        """
        return account_metadata_key(f"message_failures_{chat_id}", account_id)

    async def _load_message_failures(self, chat_id: int) -> dict:
        """Load the durable per-chat message-failure record from the metadata KV.

        Two independent facts live in it:

        ``frozen_id``/``runs``
            which message the sync cursor is currently parked behind, and how
            many separate runs have already failed on it. This is what bounds
            the retry: without a count that survives the process, a permanently
            unprocessable message freezes the cursor forever.
        ``given_up_total``/``given_up_ids``
            the record of messages the cursor was eventually allowed past, so a
            skip is never silent. ``detect_message_gaps`` cannot stand in for
            it: it only reports holes larger than ``GAP_THRESHOLD`` (50), so a
            single passed-over message is invisible to it by construction.

        An id stays in the record even if a later run archives it successfully —
        it is a log of what was given up on, not of what is missing now.

        Never raises: a missing or malformed value degrades to "nothing recorded
        yet", which costs one more retry and never skips anything early.
        """
        state: dict = {"frozen_id": 0, "runs": 0, "given_up_total": 0, "given_up_ids": set()}
        try:
            raw = await self.db.get_metadata(self._message_failure_key(chat_id, self.account_id))
        except Exception as e:
            logger.debug("Could not load the message-failure record (%s)", type(e).__name__)
            return state
        if not isinstance(raw, str) or not raw:
            return state
        try:
            loaded = json.loads(raw)
        except ValueError, TypeError:
            logger.debug("Malformed message-failure record; starting a fresh one")
            return state
        if not isinstance(loaded, dict):
            return state
        for field in ("frozen_id", "runs", "given_up_total"):
            value = loaded.get(field)
            if isinstance(value, int) and value > 0:
                state[field] = value
        ids = loaded.get("given_up_ids")
        if isinstance(ids, list):
            state["given_up_ids"] = {i for i in ids if isinstance(i, int)}
        return state

    async def _save_message_failures(self, chat_id: int, state: dict) -> bool:
        """Persist one chat's message-failure record. Never raises.

        Returns whether the record actually landed on disk: the give-up branch
        must not let the cursor pass a message whose record did not.

        Only the most recent ``MESSAGE_GIVE_UP_RECORD_LIMIT`` ids are kept (ids
        grow over time, so the highest are the newest); ``given_up_total`` counts
        every give-up regardless.
        """
        try:
            await self.db.set_metadata(
                self._message_failure_key(chat_id, self.account_id),
                json.dumps(
                    {
                        "frozen_id": state["frozen_id"],
                        "runs": state["runs"],
                        "given_up_total": state["given_up_total"],
                        "given_up_ids": sorted(state["given_up_ids"])[-MESSAGE_GIVE_UP_RECORD_LIMIT:],
                    }
                ),
            )
        except Exception as e:
            logger.debug("Could not persist the message-failure record (%s)", type(e).__name__)
            return False
        return True

    async def _backup_dialog(self, dialog, is_archived: bool | None = False) -> int:
        """
        Backup a single dialog (chat).

        Args:
            dialog: Dialog object from Telegram
            is_archived: Whether this dialog is from the archived folder;
                None means unknown — the chat row keeps its stored value

        Returns:
            Number of new messages backed up
        """
        entity = dialog.entity
        # Use marked ID (with -100 prefix for channels/supergroups) for consistency
        chat_id = self._get_marked_id(entity)

        # Save chat information
        chat_data = self._extract_chat_data(entity, is_archived=is_archived)

        if self.config.download_chat_description:
            chat_data.update(await self._fetch_chat_description(entity))
        await self.db.upsert_chat(chat_data, account_id=self.account_id)
        # A deleted account sends no more messages, so the sender path never
        # writes its users row again. Record the deletion there from the dialog.
        # Best effort: a failed users row must never cost the chat its messages.
        if chat_data.get("account_deleted") is True:
            try:
                await self._save_sender(entity)
            except Exception as e:
                logger.warning(f"Could not record the deleted account on its user row: {e.__class__.__name__}")

        # Fetch forum topics early (cheap, message-independent API call) so the viewer
        # shows the topic list immediately, before the slow media backfill (issue #200).
        # Same forum-detection guard as the end-of-run backstop loop in backup_all.
        if isinstance(entity, Channel) and getattr(entity, "forum", False):
            try:
                await self._backup_forum_topics(chat_id, entity)
            except Exception as e:
                logger.warning(
                    f"Early forum-topic fetch failed for chat (will retry at end of run): {e.__class__.__name__}"
                )

        # Clean up existing media if this chat is in the skip list (once per session)
        if (
            chat_id in self.config.skip_media_chat_ids
            and self.config.skip_media_delete_existing
            and chat_id not in self._cleaned_media_chats
        ):
            await self._cleanup_existing_media(chat_id)
            self._cleaned_media_chats.add(chat_id)

        # Ensure profile photos for users and groups/channels are backed up.
        # This runs on every dialog backup but only downloads new files when
        # Telegram reports a different profile photo.
        try:
            await self._ensure_profile_photo(entity, chat_id)
        except Exception as e:
            logger.error(f"Error downloading profile photo: {e}", exc_info=True)

        # Get last synced message ID for incremental backup
        last_message_id = await self.db.get_last_message_id(chat_id, account_id=self.account_id)

        # Fetch and process messages in batches with periodic checkpointing.
        # sync_status is updated every checkpoint_interval batches so that
        # a crash/restart only re-fetches messages since the last checkpoint
        # instead of restarting the entire chat from scratch.
        batch_data: list[dict] = []
        batch_size = self.config.batch_size
        checkpoint_interval = self.config.checkpoint_interval
        grand_total = 0
        uncheckpointed_count = 0
        batches_since_checkpoint = 0
        running_max_id = last_message_id
        # One unprocessable message must never abort the dialog, and the cursor must
        # not move past it: the message stays retryable on the next run instead of
        # being silently skipped. Messages arrive oldest-first, so freezing the
        # cursor at the first failure is enough to keep it behind that id.
        #
        # That freeze needs a way out, or a PERMANENTLY unprocessable message parks
        # the cursor forever and every run re-fetches the whole (ever-growing) tail
        # behind it. So the failure is counted across runs in the metadata KV, and
        # once the same message has failed MESSAGE_MAX_PROCESS_ATTEMPTS times the
        # cursor is let past it and its id is recorded as given up on.
        failed_messages = 0
        given_up_messages = 0
        cursor_frozen = False
        cursor_passed_failure = False
        # Loaded lazily: a dialog with no failures must not pay for a read.
        failures: dict | None = None

        async for message, received_at in iter_messages_with_flood_retry(
            self.client, entity, min_id=last_message_id, reverse=True, with_receipt=True
        ):
            # Skip messages belonging to excluded forum topics
            if self.config.should_skip_topic(chat_id, extract_topic_id(message)):
                if not cursor_frozen:
                    running_max_id = max(running_max_id, message.id)
                continue

            try:
                msg_data = await self._process_message(message, chat_id)
                if "reactions" in msg_data:
                    msg_data["_reactions_observed_at"] = received_at
            except Exception as e:
                logger.debug(f"Message could not be processed: {type(e).__name__}")
                if failures is None:
                    failures = await self._load_message_failures(chat_id)
                # Only the message the cursor is parked behind carries a count;
                # anything else is failing for the first time as far as we know.
                prior_runs = failures["runs"] if failures["frozen_id"] == message.id else 0

                if message.id in failures["given_up_ids"] or prior_runs + 1 >= MESSAGE_MAX_PROCESS_ATTEMPTS:
                    # The exit from the freeze. Re-checking the recorded ids is what
                    # makes it stick: if a previous run gave up here but died before
                    # its checkpoint landed, this message would otherwise start its
                    # count again and the chat would never get past it.
                    if message.id not in failures["given_up_ids"]:
                        failures["given_up_ids"].add(message.id)
                        failures["given_up_total"] += 1
                    if failures["frozen_id"] == message.id:
                        failures["frozen_id"] = 0
                        failures["runs"] = 0
                    # Written before the cursor is allowed to move. A batch
                    # checkpoint later in this run can commit a cursor past this
                    # id, so persisting only at the end of the dialog leaves a
                    # window where the process dies having skipped the message
                    # with nothing on disk saying so — the silent skip this
                    # whole mechanism exists to prevent.
                    if await self._save_message_failures(chat_id, failures):
                        given_up_messages += 1
                        if not cursor_frozen:
                            running_max_id = max(running_max_id, message.id)
                            cursor_passed_failure = True
                    else:
                        # No record on disk means no give-up: the freeze holds
                        # for one more run, and the next run whose write lands
                        # completes it. The message did fail this run too, so
                        # it belongs in the retried-next-run count.
                        failed_messages += 1
                        cursor_frozen = True
                    continue

                failed_messages += 1
                if not cursor_frozen:
                    cursor_frozen = True
                    # Persisted here rather than at the end of the dialog: this run
                    # may not reach the end, and without the count on disk the next
                    # run restarts the message at attempt one, forever.
                    failures["frozen_id"] = message.id
                    failures["runs"] = prior_runs + 1
                    await self._save_message_failures(chat_id, failures)
                continue

            if failures is not None and failures["frozen_id"] == message.id:
                # The message the cursor was parked behind finally made it, so a
                # record still naming it would describe a freeze that is over.
                # Persisted by whichever failure-record write comes next; a run
                # with none leaves the disk record for the end-of-dialog check.
                failures["frozen_id"] = 0
                failures["runs"] = 0
            if not cursor_frozen:
                running_max_id = max(running_max_id, message.id)
            batch_data.append(msg_data)

            if len(batch_data) >= batch_size:
                await self._commit_batch(batch_data, chat_id)
                count = len(batch_data)
                # A message set aside in it: the final checkpoint must run even
                # when the batch stored nothing else.
                cursor_passed_failure |= count < batch_size
                grand_total += count
                uncheckpointed_count += count
                batches_since_checkpoint += 1
                logger.info(f"  → Processed {grand_total} messages...")

                if batches_since_checkpoint >= checkpoint_interval:
                    await self.db.update_sync_status(
                        chat_id, running_max_id, uncheckpointed_count, account_id=self.account_id
                    )
                    uncheckpointed_count = 0
                    batches_since_checkpoint = 0

                batch_data = []

        # Flush remaining messages
        if batch_data:
            pending = len(batch_data)
            await self._commit_batch(batch_data, chat_id)
            count = len(batch_data)
            cursor_passed_failure |= count < pending
            grand_total += count
            uncheckpointed_count += count

        if failed_messages:
            logger.warning(
                f"  → {failed_messages} message(s) could not be processed; "
                f"the sync cursor stays behind them so they are retried next run"
            )

        if given_up_messages and failures is not None:
            # Written before the checkpoint below, never after: if only one of the
            # two lands it must be this one. A cursor that moved past a message
            # with no record of which message is exactly the silent skip this
            # whole mechanism exists to avoid.
            await self._save_message_failures(chat_id, failures)
            given_up_total = failures["given_up_total"]
            logger.warning(
                f"  → {given_up_messages} message(s) failed on {MESSAGE_MAX_PROCESS_ATTEMPTS} separate runs "
                f"and were passed over so the chat can move on ({given_up_total} recorded for it in total); "
                f"their ids are kept in the backup metadata"
            )

        # Final checkpoint: persist when there are un-checkpointed messages, when the
        # cursor was let past a message given up on (otherwise the give-up is lost and
        # the next run starts it over), OR when the cursor advanced purely from skipped
        # (topic-filtered) messages that were never counted in uncheckpointed_count.
        if uncheckpointed_count > 0 or cursor_passed_failure or (grand_total == 0 and running_max_id > last_message_id):
            await self.db.update_sync_status(chat_id, running_max_id, uncheckpointed_count, account_id=self.account_id)

        # A frozen_id the cursor has moved past — the message finally processed,
        # or it no longer exists — describes a freeze that is over and must not
        # outlive it. A run with a failure refreshed the record above, so this
        # costs one read only when the cursor made progress without one; a
        # chat's first sync pays nothing, keeping clean dialogs read-free.
        if failures is None and last_message_id > 0 and running_max_id > last_message_id:
            failures = await self._load_message_failures(chat_id)
            if failures["frozen_id"] and failures["frozen_id"] <= running_max_id:
                failures["frozen_id"] = 0
                failures["runs"] = 0
                await self._save_message_failures(chat_id, failures)

        # Sync deletions and edits if enabled (expensive!)
        if self.config.sync_deletions_edits:
            await self._sync_deletions_and_edits(chat_id, entity)

        # Always sync pinned messages to keep them up-to-date
        await self._sync_pinned_messages(chat_id, entity)

        # Bounded reaction re-sweep (opt-in): recover self-reactions Telegram never
        # pushed to this session by re-checking the last N days of messages (#221).
        if self.config.reaction_resweep_days > 0:
            await self._resweep_reactions(entity, chat_id)

        return grand_total

    async def _commit_batch(self, batch_data: list[dict], chat_id: int) -> None:
        """Persist a batch of processed messages, their media and reactions to the DB.

        A message, file row or reaction the database refuses for its value is
        logged and set aside; such a message is taken out of ``batch_data``.
        """
        refused = await self.db.insert_messages_batch(batch_data, account_id=self.account_id)
        if refused:
            for message_id, reason in refused.items():
                log_set_aside("message", chat_id, message_id, reason, self.config)
            batch_data[:] = [msg for msg in batch_data if msg["id"] not in refused]

        for msg in batch_data:
            if msg.get("_media_data"):
                with setting_aside("file row", chat_id, msg["id"], self.config):
                    await self.db.insert_media(msg["_media_data"], account_id=self.account_id)

        # Reconcile reactions for every processed message, including those whose
        # snapshot is empty ([]), so removals-to-zero on re-fetched messages
        # persist instead of leaving stale rows (#219). reconcile_reactions is
        # idempotent (a stable message re-scans to a no-op) and preserves
        # created_at. A None snapshot means extraction FAILED (shape drift) —
        # skip rather than tombstone valid rows. An empty snapshot can only
        # tombstone when stored rows exist, so one batched probe replaces the
        # per-message lock+scan for the reaction-free majority, where the
        # reconcile was a guaranteed no-op. A min snapshot is partial (it may
        # leave out this account's own reaction), so it is stored only when the
        # message has no rows yet: then it can add reactions and never mark one
        # as taken back. With rows it waits for a full snapshot.
        probe_ids: list[int] = []
        for msg in batch_data:
            observed = msg.get("reactions")
            if msg.get("_reactions_min"):
                if observed:
                    probe_ids.append(msg["id"])
            elif observed == []:
                probe_ids.append(msg["id"])
        stored_ids: set[int] = set()
        if probe_ids:
            stored_ids = await self.db.get_message_ids_with_reaction_rows(
                chat_id, probe_ids, account_id=self.account_id
            )
        for msg in batch_data:
            observed = msg.get("reactions")
            if observed is None:
                continue
            if msg.get("_reactions_min"):
                if not observed or msg["id"] in stored_ids:
                    continue
            elif not observed and msg["id"] not in stored_ids:
                continue
            # The receipt time, not this write's: a listener event received
            # while the batch downloaded media stays newer than this snapshot.
            received = msg.get("_reactions_observed_at")
            timing = {"observed_at": received} if received is not None else {}
            with setting_aside("reaction", chat_id, msg["id"], self.config):
                await self.db.reconcile_reactions(
                    msg["id"],
                    chat_id,
                    observed,
                    mark_removed=True,
                    account_id=self.account_id,
                    source="backup",
                    **timing,
                )

    async def _fill_gap_range(self, entity, chat_id: int, gap_start: int, gap_end: int) -> int:
        """
        Fetch and store messages for a single gap range.

        Args:
            entity: Telegram entity for the chat
            chat_id: Chat identifier
            gap_start: Last message ID before the gap
            gap_end: First message ID after the gap

        Returns:
            Number of recovered messages
        """
        batch_data: list[dict] = []
        batch_size = self.config.batch_size
        recovered = 0
        # Same per-message isolation as _backup_dialog: one unprocessable message must
        # not abandon the rest of the gap. Gap-fill keeps no cursor, so a failed message
        # is simply left in the gap and re-attempted on the next scan.
        failed_messages = 0

        async for message, received_at in iter_messages_with_flood_retry(
            self.client, entity, min_id=gap_start, max_id=gap_end, reverse=True, with_receipt=True
        ):
            # Skip messages belonging to excluded forum topics
            if self.config.should_skip_topic(chat_id, extract_topic_id(message)):
                continue

            try:
                msg_data = await self._process_message(message, chat_id)
                if "reactions" in msg_data:
                    msg_data["_reactions_observed_at"] = received_at
            except Exception as e:
                failed_messages += 1
                logger.debug(f"Gap-fill: message could not be processed: {type(e).__name__}")
                continue

            batch_data.append(msg_data)

            if len(batch_data) >= batch_size:
                await self._commit_batch(batch_data, chat_id)
                recovered += len(batch_data)
                batch_data = []

        # Flush remaining messages
        if batch_data:
            await self._commit_batch(batch_data, chat_id)
            recovered += len(batch_data)

        if failed_messages:
            logger.warning(f"    → {failed_messages} message(s) in this gap could not be processed")

        return recovered

    async def _fill_gaps(self, chat_id: int | None = None) -> dict:
        """
        Detect and fill gaps in message ID sequences.

        Scans chats for missing message ID ranges and fetches them from Telegram.

        Args:
            chat_id: If provided, scan only this chat. Otherwise scan all chats.

        Returns:
            Summary dict with gap-fill statistics.
        """
        threshold = self.config.gap_threshold
        summary = {
            "chats_scanned": 0,
            "chats_with_gaps": 0,
            "chats_with_leading_holes": 0,
            "total_gaps": 0,
            "total_recovered": 0,
            "errors": 0,
            "details": [],
        }

        if chat_id is not None:
            chat_ids = [chat_id]
        else:
            # Only scan chats that current config would back up (respects
            # CHAT_IDS whitelist, CHAT_TYPES, and all exclude lists).
            # Classification must mirror backup_all's live-entity one, and the
            # chats table stores bot DMs as type "private" — bot-ness lives in
            # the users table — so reading chats.type alone made is_bot
            # unreachable: CHAT_TYPES=bots never gap-filled a single bot
            # conversation, and configs without bots kept gap-filling
            # previously archived bot chats.
            with_messages = set(await self.db.get_chats_with_messages(account_id=self.account_id))
            chat_ids = []
            for chat_info in await self.db.get_chats_for_folder_resolution(account_id=self.account_id):
                cid = chat_info["id"]
                if cid not in with_messages:
                    continue
                ctype = chat_info.get("type", "")
                is_bot = ctype == "private" and bool(chat_info.get("is_bot"))
                is_user = ctype == "private" and not is_bot
                is_group = ctype in ("group", "supergroup")
                is_channel = ctype == "channel"
                if self.config.should_backup_chat(cid, is_user, is_group, is_channel, is_bot):
                    chat_ids.append(cid)

        logger.info(f"Gap-fill: scanning {len(chat_ids)} chat(s) with threshold={threshold}")

        for cid in chat_ids:
            summary["chats_scanned"] += 1

            try:
                entity = await call_with_flood_retry(self.client.get_entity, cid)
            except (ChannelPrivateError, ChatForbiddenError, UserBannedInChannelError) as e:
                logger.warning(f"Gap-fill: skipping chat (no access): {e.__class__.__name__}")
                continue
            except Exception as e:
                logger.error(f"Gap-fill: failed to get entity for chat: {e.__class__.__name__}")
                summary["errors"] += 1
                continue

            chat_name = self._get_chat_name(entity)

            try:
                gaps = await self.db.detect_message_gaps(cid, threshold, account_id=self.account_id)
            except Exception as e:
                logger.error(f"Gap-fill: failed to detect gaps for chat: {e}")
                summary["errors"] += 1
                continue

            # A hole BEFORE the earliest archived id is structurally invisible
            # to detect_message_gaps: LAG() has no predecessor row for the
            # first id, so the leading range never appears. Report it — never
            # auto-fetch it: hidden-history groups make the range unfetchable
            # (auto-fill would hammer it every run), and a partial import can
            # make it enormous. The summary carries the numbers; the operator
            # decides what a missing head is worth.
            leading_missing = 0
            earliest = 0
            try:
                earliest = await self.db.get_earliest_message_id(cid, account_id=self.account_id)
                if isinstance(earliest, int) and earliest > 1 and (earliest - 1) > threshold:
                    leading_missing = earliest - 1
                    summary["chats_with_leading_holes"] += 1
            except Exception as e:
                # A failed probe means leading-hole reporting was SKIPPED for a
                # scanned chat — that is an error the summary must carry, or the
                # final log claims completeness it does not have.
                summary["errors"] += 1
                logger.warning(f"Gap-fill: could not probe the leading range: {type(e).__name__}")

            if not gaps and not leading_missing:
                continue

            chat_recovered = 0
            if gaps:
                summary["chats_with_gaps"] += 1

                logger.info(f"Gap-fill: chat has {len(gaps)} gap(s)")

                for gap_start, gap_end, gap_size in gaps:
                    logger.info(f"  → Filling gap (size {gap_size})")
                    try:
                        recovered = await self._fill_gap_range(entity, cid, gap_start, gap_end)
                        chat_recovered += recovered
                        logger.info(f"    Recovered {recovered} messages")
                    except Exception as e:
                        logger.error(f"    Error filling gap (size {gap_size}): {type(e).__name__}")
                        summary["errors"] += 1

            summary["total_gaps"] += len(gaps)
            summary["total_recovered"] += chat_recovered
            detail = {
                "chat_id": cid,
                "chat_name": chat_name,
                "gaps": len(gaps),
                "recovered": chat_recovered,
            }
            if leading_missing:
                detail["leading_hole_before_id"] = earliest
                detail["leading_missing"] = leading_missing
            summary["details"].append(detail)

        status = "complete" if summary["errors"] == 0 else "complete with errors"
        logger.info(
            f"Gap-fill {status}: {summary['chats_scanned']} chats scanned, "
            f"{summary['total_gaps']} gaps found, {summary['total_recovered']} messages recovered"
            + (f", {summary['errors']} error(s)" if summary["errors"] else "")
            + (
                f"; {summary['chats_with_leading_holes']} chat(s) have history missing before "
                "their earliest archived message (reported only, never auto-fetched)"
                if summary["chats_with_leading_holes"]
                else ""
            )
        )

        return summary

    async def _sync_deletions_and_edits(self, chat_id: int, entity):
        """
        Sync deletions and edits for existing messages in the database.

        Args:
            chat_id: Chat ID to sync
            entity: Telegram entity
        """
        # SYNC_DELETIONS_EDITS_DAYS (#608): 0 reads every stored message; N>0 only
        # the messages posted in the last N days, newest first.
        days = sync_deletions_edits_window(self.config)
        if days > 0:
            since = utcnow_naive() - timedelta(days=days)
            local_messages = await self.db.get_messages_sync_data(chat_id, account_id=self.account_id, since=since)
            window = f"posted in the last {days:g} days"
        else:
            local_messages = await self.db.get_messages_sync_data(chat_id, account_id=self.account_id)
            window = "(all)"
        logger.info(f"  → Syncing deletions and edits for {len(local_messages)} messages {window}")
        if not local_messages:
            return

        local_ids = list(local_messages.keys())
        # Edited rows archived before the edit_hide flag was kept: the flag is
        # filled below from the message fetched anyway, when the date matches.
        unflagged_ids = await self.db.get_unflagged_edit_ids(chat_id, account_id=self.account_id)
        total_checked = 0
        total_deleted = 0
        total_updated = 0

        # Process in batches
        batch_size = 100
        for i in range(0, len(local_ids), batch_size):
            batch_ids = local_ids[i : i + batch_size]

            try:
                deleted, updated = await self._sync_message_batch(
                    chat_id, entity, batch_ids, local_messages, unflagged_ids
                )
                total_deleted += deleted
                total_updated += updated
            except Exception as e:
                logger.error(f"Error syncing batch for chat: {describe_exception(e)}")

            total_checked += len(batch_ids)
            if total_checked % 1000 == 0:
                logger.info(f"  → Checked {total_checked}/{len(local_ids)} messages for sync...")

        if total_deleted > 0 or total_updated > 0:
            logger.info(f"  → Sync result: {total_deleted} deleted, {total_updated} updated")

    async def _rotate_full_sync(self, entities: dict[int, object]) -> None:
        """Re-check a budgeted slice of OLDER messages, rotating over chats (#641).

        With SYNC_DELETIONS_EDITS_DAYS above 0 the per-chat pass reads only the
        window; older messages were re-checked only by a run with DAYS=0, which
        on a large archive takes many hours. SYNC_DELETIONS_EDITS_OLDER_PER_RUN
        spreads that full pass over runs: each run re-checks up to that many
        messages posted before the window, shared across chats.

        ``entities`` maps the chats this run backed up to their entity, so a chat
        outside CHAT_IDS, excluded, skipped or forbidden is never touched. The
        chats go in order of their last completed pass, never-completed first.
        A chat resumes below its saved cursor, which moves after every batch, so
        a crash or FloodWait loses one batch at most. A chat whose slice reaches
        its oldest message records the completion and starts over at the top
        next time. Each chat is visited once per run, so a budget larger than
        the older messages of every chat gives each a full pass every run.
        """
        budget = sync_deletions_edits_older_budget(self.config)
        if budget <= 0 or not entities:
            return
        # Taken after the per-chat window passes, so this bound is a little
        # later than theirs: messages on the boundary are checked twice rather
        # than not at all.
        before = utcnow_naive() - timedelta(days=sync_deletions_edits_window(self.config))
        state = await self.db.get_full_sync_rotation(account_id=self.account_id)

        def rotation_order(chat_id: int) -> tuple:
            # Never-completed chats first; within each group a chat in the middle
            # of a pass goes before one that has not started, so a chat added to
            # the selection cannot push a half-checked chat back.
            cursor, completed_at = state.get(chat_id, (None, None))
            return (completed_at is not None, cursor is None, completed_at or datetime.min, chat_id)

        remaining = budget
        checked = deleted = updated = chats_visited = failed = 0
        completed_now: set[int] = set()
        flood_stopped = False
        for chat_id in sorted(entities, key=rotation_order):
            if remaining <= 0:
                break
            entity = entities[chat_id]
            cursor = state.get(chat_id, (None, None))[0]
            limit = remaining
            chats_visited += 1
            try:
                local_messages = await self.db.get_messages_sync_data(
                    chat_id, account_id=self.account_id, before=before, below_id=cursor, limit=limit
                )
                if local_messages:
                    logger.info(
                        f"  → Older-message rotation: checking {len(local_messages)} older messages"
                        f"{chat_title_for_log(entity, self.config)}"
                    )
                    local_ids = list(local_messages)
                    unflagged_ids = await self.db.get_unflagged_edit_ids(
                        chat_id, account_id=self.account_id, id_range=(min(local_ids), max(local_ids))
                    )
                    for i in range(0, len(local_ids), 100):
                        batch_ids = local_ids[i : i + 100]
                        # Telegram limits requests, not ids: a short batch costs a
                        # full one, so many small chats cannot stretch a run past
                        # budget / 100 requests.
                        remaining -= max(len(batch_ids), 100)
                        try:
                            batch_deleted, batch_updated = await self._sync_message_batch(
                                chat_id, entity, batch_ids, local_messages, unflagged_ids
                            )
                        except (FloodWaitError, FloodPremiumWaitError) as e:
                            # Telegram wants a longer pause than the retry absorbs: the
                            # cursor stays above this batch and the rest waits a run.
                            logger.warning(
                                f"  → Older-message rotation stopped for this run: {describe_exception(e)}; "
                                "it resumes at the same message next run"
                            )
                            flood_stopped = True
                            break
                        except Exception as e:
                            # Transient errors were already retried, so this one is
                            # likely to repeat. Like the window pass, skip the batch:
                            # the cursor moves past it and the next pass tries it
                            # again, so one bad batch cannot stall the chat.
                            logger.error(
                                f"  → Older-message rotation: skipped a batch after an error: {describe_exception(e)}"
                            )
                            failed += len(batch_ids)
                        else:
                            checked += len(batch_ids)
                            deleted += batch_deleted
                            updated += batch_updated
                        await self.db.save_full_sync_progress(chat_id, account_id=self.account_id, cursor=batch_ids[-1])
                if flood_stopped:
                    break
                if len(local_messages) < limit:
                    # Fewer than asked for: the slice reached the chat's oldest message.
                    await self.db.save_full_sync_progress(
                        chat_id, account_id=self.account_id, cursor=None, completed_at=utcnow_naive()
                    )
                    completed_now.add(chat_id)
            except Exception as e:
                # A database error for one chat keeps its saved progress; the
                # other chats still get the rest of the budget.
                logger.error(
                    f"  → Older-message rotation: error in a chat, its progress is kept: {describe_exception(e)}"
                )

        never_completed = sum(
            1 for chat_id in entities if state.get(chat_id, (None, None))[1] is None and chat_id not in completed_now
        )
        logger.info(
            f"Older-message rotation: re-checked {checked} older messages in {chats_visited} chat(s), "
            f"{deleted} deleted, {updated} updated; {len(completed_now)} chat(s) finished a pass, "
            f"{never_completed} of {len(entities)} have not finished one yet"
            + (f"; {failed} skipped after errors, re-checked next pass" if failed else "")
            + ("; stopped early after a FloodWait" if flood_stopped else "")
        )

    async def _sync_message_batch(
        self,
        chat_id: int,
        entity,
        batch_ids: list[int],
        local_messages: dict,
        unflagged_ids: set[int],
    ) -> tuple[int, int]:
        """Check one batch of up to 100 stored ids against Telegram: ``(deleted, updated)``.

        The body of the deletion and edit sync, shared by the per-chat pass and
        the rotating full pass (#641). Raises when the fetch fails; the caller
        decides whether to skip the batch or stop.
        """
        deleted = 0
        updated = 0
        # Fetch current state from Telegram
        remote_messages = await call_with_flood_retry(self.client.get_messages, entity, ids=batch_ids)
        # Edits and media below can take a while: reactions keep this time.
        received_at = utcnow_naive()

        # Telethon buffers one entry per RETURNED message, and its own
        # comment warns Telegram "may decide to not send" invalid ids at
        # all on the non-channel path — one omission shifts every later
        # position, and a positional zip would overwrite message A's
        # text with message B's or hard-delete a live message. Trust
        # positions only when the response provably lines up; otherwise
        # key by id and treat unmatched ids as unknown — a destructive
        # write never rides an ambiguous signal.
        aligned = len(remote_messages) == len(batch_ids) and all(
            remote_msg is None or remote_msg.id == msg_id for msg_id, remote_msg in zip(batch_ids, remote_messages)
        )
        if aligned:
            pairs = list(zip(batch_ids, remote_messages))
        else:
            remote_by_id = {m.id: m for m in remote_messages if m is not None}
            pairs = [(msg_id, remote_by_id.get(msg_id)) for msg_id in batch_ids]
            unmatched = len(batch_ids) - sum(1 for _, m in pairs if m is not None)
            logger.warning(
                f"  → Sync response misaligned for a batch ({unmatched} of {len(batch_ids)} ids "
                "unmatched) — treating the unmatched ids as unknown this run, no deletions for them"
            )

        for msg_id, remote_msg in pairs:
            # Check for deletion
            if remote_msg is None:
                if not aligned:
                    # Ambiguous: the id was omitted from a misaligned
                    # response, not confirmed deleted. Retry next run.
                    continue
                if getattr(self.config, "deletion_mode", "soft") == "soft":
                    # mark_message_deleted defaults deleted_at to now(UTC); this path
                    # doesn't broadcast, so no need to pass an explicit timestamp.
                    await self.db.mark_message_deleted(chat_id, msg_id, account_id=self.account_id)
                else:
                    await self.db.delete_message(chat_id, msg_id, account_id=self.account_id)
                deleted += 1
                continue

            # Check for edits. Telethon delivers tz-aware UTC datetimes
            # while the archive stores naive UTC — normalize before
            # comparing, otherwise every previously-edited message looks
            # changed on every sync pass and pays a pointless locked
            # update round-trip.
            remote_edit_date = remote_msg.edit_date
            if remote_edit_date is not None and remote_edit_date.tzinfo is not None:
                remote_edit_date = remote_edit_date.replace(tzinfo=None)
            local_edit_date = local_messages[msg_id]

            if remote_edit_date and remote_edit_date == local_edit_date and msg_id in unflagged_ids:
                # Same edit, archived before the flag was kept: fill the
                # flag only. Text, edit_date and versions stay as they are.
                await self.db.fill_edit_hide(
                    chat_id,
                    msg_id,
                    remote_edit_date,
                    message_edit_hide(remote_msg),
                    account_id=self.account_id,
                )
            elif remote_edit_date and remote_edit_date != local_edit_date:
                # An edit may have replaced the photo or file: the old
                # media is kept as a version before the text moves, so
                # both carry the date the old state began.
                media_replaced = await self._keep_replaced_media(remote_msg, chat_id, "sync")
                # Update text and edit_date; count only edits the archive
                # actually accepted (the adapter re-checks under lock).
                outcome = await self._apply_edit(remote_msg, chat_id, "sync", media_changed=media_replaced)
                if outcome == "applied":
                    updated += 1
                if media_replaced:
                    await self._download_replaced_media(remote_msg, chat_id)

            # A poll's votes or closing, or a changed link preview, moves no
            # edit_date: the message is in hand, so its state is compared
            # with the newest kept on every pass.
            await self._keep_snapshots(remote_msg, chat_id, "sync")

            # Piggyback reaction reconcile (#221): the full message is already
            # in hand, so harvest its reactions at zero extra API cost. Skip
            # None (extraction failure) and min payloads (partial; may omit the
            # account's own reaction → false tombstone). PII: aggregate only.
            reactions_obj = getattr(remote_msg, "reactions", None)
            if not getattr(reactions_obj, "min", False):
                observed = extract_reactions(reactions_obj)
                if observed is not None:
                    await self.db.reconcile_reactions(
                        msg_id,
                        chat_id,
                        observed,
                        mark_removed=True,
                        account_id=self.account_id,
                        source="backup",
                        observed_at=received_at,
                    )

        return deleted, updated

    def _ensure_resweep_state(self) -> None:
        """Lazy-init the per-run re-sweep pacing/deferral state (#224).

        ``backup_all`` resets this at the start of every run; the lazy init keeps
        direct ``_backup_dialog`` callers (and tests built via ``__new__``) safe.
        """
        if not hasattr(self, "_resweep_flood_until"):
            self._resweep_flood_until: float | None = None
            self._resweep_flood_count = 0
            self._resweep_hard_deferred = False
            self._resweep_deferred_any = False
            self._resweep_last_request_ts: float | None = None
            self._resweep_dialogs_deferred = 0
            self._resweep_cycle_done: set[int] = set()
            self._resweep_partial: dict[int, int] = {}

    async def _resweep_pace(self) -> None:
        """Global inter-request spacing for the re-sweep, spanning chats (#224).

        getMessagesReactions has a burst-rate flood limit accumulated per
        account+method (not per chat), so the spacing must survive chat
        boundaries: one timestamp on the instance, checked before EVERY re-sweep
        API request (raw or fallback).
        """
        delay = self.config.reaction_resweep_batch_delay_seconds
        if delay > 0 and self._resweep_last_request_ts is not None:
            elapsed = time.monotonic() - self._resweep_last_request_ts
            if elapsed < delay:
                await asyncio.sleep(delay - elapsed)
        self._resweep_last_request_ts = time.monotonic()

    def _register_resweep_flood(self, seconds: int, chat_id: int, covered: int, source: str) -> None:
        """Record a re-sweep FloodWait: pause, then resume within the run (#224).

        Nothing sleeps and nothing retries. The re-sweep goes quiet until the
        server-requested window (plus ``RESWEEP_FLOOD_RESUME_MARGIN_SECONDS``)
        has elapsed and then resumes with later chats in the same run — chats
        reached while still cooling down skip to the next-run cursor, and the
        flooded chat parks its mid-chat progress there too. Deferring entire
        runs on the first flood over-corrected on small-bucket accounts (a
        ~1-minute window turned into hours of cycle latency). After
        ``RESWEEP_MAX_FLOODS_PER_RUN`` floods in one run the remainder defers
        outright: repeated floods signal a degraded bucket that should be left
        alone until the next scheduled run.
        """
        self._resweep_flood_count += 1
        self._resweep_dialogs_deferred += 1
        self._resweep_deferred_any = True
        self._resweep_partial[chat_id] = covered
        wait_s = max(0, seconds or 0)
        if self._resweep_flood_count >= RESWEEP_MAX_FLOODS_PER_RUN:
            self._resweep_hard_deferred = True
            self._resweep_flood_until = None
            logger.warning(
                "Reaction resweep hit a %s FloodWait (%ss) — flood #%d this run; "
                "deferring the rest of this run's resweep",
                source,
                wait_s,
                self._resweep_flood_count,
            )
            return
        self._resweep_flood_until = time.monotonic() + wait_s + RESWEEP_FLOOD_RESUME_MARGIN_SECONDS
        logger.warning(
            "Reaction resweep hit a %s FloodWait (%ss); pausing, will resume once it expires "
            "(within this run if it ends sooner)",
            source,
            wait_s,
        )

    async def _load_resweep_cycle(self) -> None:
        """Load the re-sweep cycle cursor for this run (#224).

        When a run defers its re-sweep after a FloodWait, the completed chats —
        and the mid-chat progress of the chat that flooded — are persisted so the
        NEXT run resumes where this one stopped instead of re-sweeping the same
        recency-sorted head forever (which would permanently starve the tail, and
        a chat larger than the flood bucket would never finish at all).

        The cursor is discarded when its window setting no longer matches or when
        it is older than 48h (e.g. the feature was disabled and re-enabled weeks
        later): a stale "done" set would silently skip chats for a whole cycle.
        """
        self._resweep_flood_until = None
        self._resweep_flood_count = 0
        self._resweep_hard_deferred = False
        self._resweep_deferred_any = False
        self._resweep_last_request_ts = None
        self._resweep_dialogs_deferred = 0
        self._resweep_cycle_done = set()
        self._resweep_partial = {}
        if self.config.reaction_resweep_days <= 0:
            return
        try:
            raw = await self.db.get_metadata(account_metadata_key("reaction_resweep_cycle_done", self.account_id))
            if not raw:
                return
            state = json.loads(raw)
            if not isinstance(state, dict):
                return  # legacy/unknown shape: start a fresh cycle
            if state.get("days") != self.config.reaction_resweep_days:
                return  # window changed: the old cycle's coverage is meaningless
            saved_at = datetime.fromisoformat(state.get("saved_at", ""))
            if utcnow_naive() - saved_at > timedelta(hours=48):
                return  # stale (e.g. disabled-then-re-enabled): start fresh
            self._resweep_cycle_done = {int(c) for c in state.get("done", [])}
            self._resweep_partial = {int(c): int(n) for c, n in (state.get("partial") or {}).items()}
        except Exception as e:
            logger.warning("Could not load reaction resweep cycle state: %s", type(e).__name__)
            self._resweep_cycle_done = set()
            self._resweep_partial = {}

    async def _finalize_resweep_cycle(self) -> None:
        """Persist or complete the re-sweep cycle after the dialog loops (#224).

        Called directly after the dialog iteration (not at the very end of
        ``backup_all``) so a later failure in topics/folders/statistics cannot
        drop a deferral or a completed cycle on the floor.
        """
        if self.config.reaction_resweep_days <= 0:
            return
        self._ensure_resweep_state()
        try:
            if self._resweep_deferred_any:
                state = {
                    "saved_at": utcnow_naive().isoformat(),
                    "days": self.config.reaction_resweep_days,
                    "done": sorted(self._resweep_cycle_done),
                    "partial": {str(c): n for c, n in self._resweep_partial.items()},
                }
                await self.db.set_metadata(
                    account_metadata_key("reaction_resweep_cycle_done", self.account_id), json.dumps(state)
                )
                logger.warning(
                    "Reaction resweep deferred %d dialogs to the next run after FloodWaits; "
                    "%d dialogs are done this cycle",
                    self._resweep_dialogs_deferred,
                    len(self._resweep_cycle_done),
                )
            else:
                # Clean run: the cycle is complete, next run starts fresh.
                await self.db.set_metadata(account_metadata_key("reaction_resweep_cycle_done", self.account_id), "{}")
        except Exception as e:
            logger.warning("Could not persist reaction resweep cycle state: %s", type(e).__name__)

    async def _resweep_reactions(self, entity, chat_id: int) -> None:
        """Re-check reactions on recent messages to recover self-reactions (#221).

        Telegram does not reliably push ``UpdateMessageReactions`` for reactions the
        archive account makes from ANOTHER device, and the scheduled sweep only
        revisits messages inside its incremental window — so self-reactions on older
        messages are otherwise missed. This opt-in pass (``REACTION_RESWEEP_DAYS`` > 0)
        re-reads the last N days of messages for this chat and reconciles their current
        aggregate, capped at ``REACTION_RESWEEP_MAX_PER_CHAT`` (default 500).

        Pacing (#224): getMessagesReactions has a burst-rate flood limit accumulated
        ACROSS chats (bucket size varies wildly by account), so requests are spaced
        globally by ``REACTION_RESWEEP_BATCH_DELAY_SECONDS``. On a FloodWait the
        re-sweep pauses — nothing sleeps, nothing retries, no fallback onto a
        second rate bucket — and resumes within the same run once the
        server-requested window has elapsed; it defers the remainder to the next
        scheduled run only when the window outlives the run or after
        ``RESWEEP_MAX_FLOODS_PER_RUN`` floods. A chat-keyed cycle cursor persists
        which chats completed (plus mid-chat progress), so deferred chats are
        picked up next run instead of being starved by the recency sort order.
        PII: aggregate counts only, never ids/emoji.
        """
        from telethon.tl.functions.messages import GetMessagesReactionsRequest
        from telethon.tl.types import UpdateMessageReactions

        self._ensure_resweep_state()
        if chat_id in self._resweep_cycle_done:
            return  # covered earlier this cycle (checked first: done ≠ deferred)
        if self._resweep_hard_deferred:
            self._resweep_dialogs_deferred += 1
            self._resweep_deferred_any = True
            return
        if self._resweep_flood_until is not None:
            if time.monotonic() < self._resweep_flood_until:
                # Cooling down after a FloodWait: this chat's re-sweep skips to
                # the next-run cursor; the rest of the backup is unaffected.
                self._resweep_dialogs_deferred += 1
                self._resweep_deferred_any = True
                return
            # The server-requested window has fully elapsed: resume within this
            # run (#224 follow-up — deferring whole runs over-corrected on
            # small-bucket accounts, costing more coverage than the floods did).
            self._resweep_flood_until = None
            logger.info("Reaction resweep cooldown elapsed; resuming within this run")

        cutoff = utcnow_naive() - timedelta(days=self.config.reaction_resweep_days)
        ids = await self.db.get_message_ids_since(
            chat_id, cutoff, self.config.reaction_resweep_max_per_chat, account_id=self.account_id
        )
        # Resume mid-chat after an earlier deferred run: the first ``skip_n``
        # (newest) ids were already covered this cycle. The window shifts between
        # runs so the offset is approximate — reconcile is idempotent, so a few
        # re-covered or missed ids are harmless; what matters is guaranteed
        # forward progress on chats larger than the flood bucket, which would
        # otherwise flood at the same chunk every run and never finish.
        skip_n = self._resweep_partial.get(chat_id, 0)
        if skip_n:
            ids = ids[skip_n:]
        if not ids:
            if skip_n:
                self._resweep_partial.pop(chat_id, None)
                self._resweep_cycle_done.add(chat_id)
            return

        checked = 0
        reconciled = 0
        batch_size = 100
        for i in range(0, len(ids), batch_size):
            chunk = ids[i : i + batch_size]
            checked += len(chunk)

            # PRIMARY: one raw request returns just the reaction aggregates for the
            # requested ids. Updates inside an RPC result are tagged _self_outgoing by
            # Telethon and never reach the listener's dispatch loop, so parsing the
            # result directly cannot double-process with the live handler. ``updates``
            # stays None only if the request itself failed (→ fallback below).
            #
            # No retry wrapper here: a FloodWait on this bucket means the whole
            # account+method budget is exhausted, so retrying (or falling back to
            # get_messages, a DIFFERENT bucket under the same pressure pattern)
            # compounds the penalty — pause and resume within the run once the
            # server-requested window elapses instead (#224).
            updates = None
            await self._resweep_pace()
            try:
                result = await self.client(GetMessagesReactionsRequest(peer=entity, id=chunk))
                received_at = utcnow_naive()
                updates = getattr(result, "updates", []) or []
            except (FloodWaitError, FloodPremiumWaitError) as e:
                self._register_resweep_flood(e.seconds, chat_id, skip_n + i, "getMessagesReactions")
                return
            except Exception as e:
                # Raw request unsupported for this peer, or ids rejected (e.g. deleted
                # on Telegram → MSG_ID_INVALID). Fall back to a full-message fetch.
                logger.debug("Reaction resweep raw request failed, falling back: %s", type(e).__name__)

            if updates is not None:
                for u in updates:
                    # Only ids ECHOED BACK are reconciled; ids absent from the response
                    # are left untouched (absence never means "reacted to zero").
                    if not isinstance(u, UpdateMessageReactions):
                        continue
                    reactions_obj = getattr(u, "reactions", None)
                    if getattr(reactions_obj, "min", False):
                        continue
                    observed = extract_reactions(reactions_obj)
                    if observed is None:
                        continue
                    if (
                        await self.db.reconcile_reactions(
                            u.msg_id,
                            chat_id,
                            observed,
                            mark_removed=True,
                            account_id=self.account_id,
                            source="backup",
                            observed_at=received_at,
                        )
                        == "reconciled"
                    ):
                        reconciled += 1
                continue

            # FALLBACK: full-message fetch, only for genuine non-flood raw errors
            # (unsupported peer, rejected ids). get_messages returns None placeholders
            # for missing ids (skip); a returned message with reactions=None is a
            # definitive empty snapshot (extract_reactions(None) == []) → reconcile to
            # zero. It draws on its own rate bucket, so it is paced identically and,
            # exactly like the raw path, a FloodWait pauses the re-sweep — no
            # sleeping into the live flood window, no retry. Other errors skip the
            # chunk (the next cycle retries it).
            await self._resweep_pace()
            try:
                msgs = await self.client.get_messages(entity, ids=chunk)
                received_at = utcnow_naive()
            except (FloodWaitError, FloodPremiumWaitError) as e:
                self._register_resweep_flood(e.seconds, chat_id, skip_n + i, "get_messages")
                return
            except Exception as e:
                logger.debug("Reaction resweep fallback fetch failed: %s", type(e).__name__)
                continue
            for msg in msgs or []:
                if msg is None:
                    continue
                reactions_obj = getattr(msg, "reactions", None)
                if getattr(reactions_obj, "min", False):
                    continue
                observed = extract_reactions(reactions_obj)
                if observed is None:
                    continue
                if (
                    await self.db.reconcile_reactions(
                        msg.id,
                        chat_id,
                        observed,
                        mark_removed=True,
                        account_id=self.account_id,
                        source="backup",
                        observed_at=received_at,
                    )
                    == "reconciled"
                ):
                    reconciled += 1

        # Every chunk completed: mark this chat covered for the current cycle so a
        # later deferred run resumes with the chats that were skipped, not this one.
        self._resweep_partial.pop(chat_id, None)
        self._resweep_cycle_done.add(chat_id)
        logger.info("  → Reaction resweep: checked %d ids, reconciled %d", checked, reconciled)

    async def _sync_pinned_messages(self, chat_id: int, entity) -> None:
        """
        Sync pinned messages for a chat.

        Fetches all currently pinned messages from Telegram using the
        InputMessagesFilterPinned filter and updates the is_pinned field
        in the database.

        This ensures pinned status is always up-to-date after each backup,
        catching both newly pinned and unpinned messages.

        Args:
            chat_id: Chat ID (marked format)
            entity: Telegram entity
        """
        try:
            from telethon.tl.types import InputMessagesFilterPinned

            # Fetch all pinned messages from Telegram (up to 100)
            pinned_messages = await call_with_flood_retry(
                self.client.get_messages, entity, filter=InputMessagesFilterPinned(), limit=100
            )

            if pinned_messages:
                pinned_ids = [msg.id for msg in pinned_messages]
                await self.db.sync_pinned_messages(chat_id, pinned_ids, account_id=self.account_id)
                logger.debug(f"  → Synced {len(pinned_ids)} pinned messages")
            else:
                # No pinned messages - clear any existing
                await self.db.sync_pinned_messages(chat_id, [], account_id=self.account_id)

        except Exception as e:
            # Don't fail the backup if pinned sync fails
            logger.debug(f"  → Could not sync pinned messages: {e}")

    _FORWARD_NAME_CACHE_LIMIT = 10_000

    @staticmethod
    def _person_name(first_name: object, last_name: object, username: object = None) -> str | None:
        """``first last``, else the username, else None."""
        full = " ".join(part.strip() for part in (first_name, last_name) if isinstance(part, str) and part.strip())
        return full or (username.strip() if isinstance(username, str) else "") or None

    def _session_person_name(self, user_id: int, *, with_username: bool) -> str | None:
        """The name this account's Telethon session file keeps for a user, or None. Never a request."""
        try:
            row = self.client.session._execute("select name, username from entities where id = ?", user_id)
        except Exception:
            return None
        if not isinstance(row, tuple):
            return None
        return self._person_name(row[0], None, row[1] if with_username else None)

    def _carried_person_name(self, user_id: int, carried: object, *, with_username: bool) -> str | None:
        """The name of the user Telegram sent along with a message, when it is ``user_id``."""
        if not isinstance(carried, User) or carried.id != user_id:
            return None
        return self._person_name(carried.first_name, carried.last_name, carried.username if with_username else None)

    async def _own_person_name(self, user_id: int, *, with_username: bool) -> str | None:
        """What this account stored for a user: its private chat with them, then its session. Never a request."""
        try:
            row = await self.db.get_chat_by_id(user_id, account_id=self.account_id)
        except Exception:
            row = None
        if row:
            username = row.get("username") if with_username else None
            if name := self._person_name(row.get("first_name"), row.get("last_name"), username):
                return name
        return self._session_person_name(user_id, with_username=with_username)

    async def _resolve_forward_source_name(self, peer, carried: object = None) -> str | None:
        """Resolve a forward source's display name: run cache, local DB, then API.

        A person's name in an archive with several accounts is the one this
        account knows: the user sent with the message (``carried``), then
        ``_own_person_name``. The ``users`` row, which every account writes, then only
        says whether a request would have been made for the person before.

        The sweep path deliberately avoids per-message entity resolution — one
        API request per message is the dominant flood risk on forward-heavy
        channels, and Telethon's get_entity has NO full-entity memory cache,
        so 10,000 forwards used to cost 10,000 requests per run, again on
        every later run. Each distinct source now costs at most one lookup per
        run; negative results are cached too, so one unresolvable source costs
        one request, not one per message.
        """
        try:
            marked_id = get_peer_id(peer)
        except TypeError:
            return None
        cache = getattr(self, "_forward_name_cache", None)
        if cache is None:
            cache = self._forward_name_cache = {}
        if own_names := marked_id > 0 and not await archive_has_one_account(self.db):
            # A miss is cached too, but a later message can still carry the name.
            if name := self._carried_person_name(marked_id, carried, with_username=True):
                self._cache_forward_name(cache, marked_id, name)
                return name
        if marked_id in cache:
            return cache[marked_id]

        name: str | None = None
        if own_names:
            name = await self._own_person_name(marked_id, with_username=True)
            if name or await self._person_is_stored(marked_id, with_username=True):
                self._cache_forward_name(cache, marked_id, name)
                return name
        try:
            if own_names:
                pass
            elif marked_id > 0:
                row = await self.db.get_user_by_id(marked_id)
                if row:
                    name = (
                        f"{row.get('first_name') or ''} {row.get('last_name') or ''}".strip()
                        or (row.get("username") or "").strip()
                        or None
                    )
            else:
                row = await self.db.get_chat_by_id(marked_id, account_id=self.account_id)
                if row:
                    name = (row.get("title") or "").strip() or None
        except Exception:
            name = None

        if name is None:
            try:
                fwd_entity = await call_with_flood_retry(self.client.get_entity, peer)
                if hasattr(fwd_entity, "title"):
                    name = (fwd_entity.title or "").strip() or None
                elif hasattr(fwd_entity, "first_name"):
                    value = fwd_entity.first_name or ""
                    if fwd_entity.last_name:
                        value += " " + fwd_entity.last_name
                    name = value.strip() or None
            except Exception:
                # Can't resolve - will fall back to ID in viewer
                name = None

        self._cache_forward_name(cache, marked_id, name)
        return name

    def _cache_forward_name(self, cache: dict[int, str | None], marked_id: int, name: str | None) -> None:
        if len(cache) >= self._FORWARD_NAME_CACHE_LIMIT and marked_id not in cache:
            # FIFO eviction at the cap (dicts preserve insertion order): a run
            # with >10k distinct forward sources keeps best-effort caching
            # instead of silently reverting to a per-message get_entity
            # pattern — the FloodWait risk this cache exists to prevent.
            cache.pop(next(iter(cache)))
        cache[marked_id] = name

    def _extract_forward_from_id(self, message: Message) -> int | None:
        """
        Extract forward sender ID safely handling different Peer types.

        Args:
            message: Message object

        Returns:
            ID of the forward sender or None
        """
        if not message.fwd_from or not message.fwd_from.from_id:
            return None

        peer = message.fwd_from.from_id

        # Store the MARKED id (user_id, -chat_id, -100<channel_id>) — the
        # convention every other persisted id in this project follows and the
        # id the user can actually look up. Returning the raw channel/chat id
        # dropped it into the user-id numeric space, indistinguishable from a
        # user forward and matching nothing the user knows.
        try:
            return get_peer_id(peer)
        except TypeError:
            return None

    async def _person_is_stored(self, user_id: int, *, with_username: bool) -> bool:
        """Whether the ``users`` row names the user, so that no request was ever made for them."""
        try:
            row = await self.db.get_user_by_id(user_id)
        except Exception:
            return False
        username = row.get("username") if row and with_username else None
        return bool(row and self._person_name(row.get("first_name"), row.get("last_name"), username))

    async def _resolve_display_name(self, user_id: int, carried: object = None) -> str | None:
        """Display name for a user id: local users table first, then the API.

        In an archive with several accounts, what this account knows the user as
        takes the place of the table (``carried``, then ``_own_person_name``).

        Used to name the AFFECTED user in add/kick service texts (#222 review).
        Returns None when the user is unknown everywhere; the caller then renders
        "Someone ..." rather than attributing the action to the wrong person.
        """
        if not await archive_has_one_account(self.db):
            name = self._carried_person_name(user_id, carried, with_username=False)
            name = name or await self._own_person_name(user_id, with_username=False)
            if name or await self._person_is_stored(user_id, with_username=False):
                return name
            row = None
        else:
            try:
                row = await self.db.get_user_by_id(user_id)
            except Exception:
                row = None
        if row:
            name = (row.get("first_name") or "").strip()
            if row.get("last_name"):
                name = f"{name} {row['last_name']}".strip()
            if name:
                return name
        try:
            entity = await call_with_flood_retry(self.client.get_entity, user_id)
        except Exception:
            return None
        name = getattr(entity, "first_name", "") or getattr(entity, "title", "")
        if name and getattr(entity, "last_name", None):
            name += f" {entity.last_name}"
        return name or None

    async def _process_message(self, message: Message, chat_id: int) -> dict:
        """
        Process and save a single message.

        Args:
            message: Message object from Telegram
            chat_id: Chat identifier
        """
        # Standalone callers have no history page. History and gap filling
        # replace this fallback with the receipt of the entire page.
        received_at = utcnow_naive()
        whole = await complete_rich_message(self.client, message)

        # Scheduled sweeps snapshot only sender entities already attached by
        # Telethon; resolving a missing sender here would add one API request per
        # message and create avoidable flood risk on large histories.
        sender = message.sender

        # Save sender information if available
        if sender:
            await self._save_sender(sender)

        # An anonymous group admin posts as the group, so the group is the sender (#862).
        sender_id, sender_name = archived_sender(message, chat_id, sender)

        # Extract message data
        # v6.0.0: media_type, media_id, media_path removed - media stored in separate table
        # v6.2.0: reply_to_top_id added for forum topic threading
        reply_to_top_id = extract_topic_id(message)

        message_data = {
            "id": message.id,
            "chat_id": chat_id,
            "sender_id": sender_id,
            "sender_name": sender_name,
            "date": message.date,
            "text": message_plain_text(message),
            "reply_to_msg_id": message.reply_to_msg_id,
            "reply_to_top_id": reply_to_top_id,
            "reply_to_text": None,
            "forward_from_id": self._extract_forward_from_id(message),
            "edit_date": message.edit_date,
            "edit_hide": message_edit_hide(message),
            "raw_data": {},
            "is_outgoing": 1 if message.out else 0,
            "is_pinned": 1 if getattr(message, "pinned", False) else 0,
            # A read from Telegram: when the listener stored a newer edit while
            # this batch was pending, the upsert keeps this text as a version.
            "keeps_older_text": True,
            # The path named on any version this read writes.
            "version_source": "backup",
            # A tree still cut short: an archived text that starts with this one stays.
            "text_may_be_truncated": not whole,
        }

        # Capture-time web preview (mf7): Telegram resolved it when the
        # message was archived, so the card survives the link dying later.
        webpage_preview = extract_webpage_preview(message.media)
        if webpage_preview is not None:
            message_data["raw_data"]["webpage"] = webpage_preview

        # Metadata-only media (location, contact, poll, venue, live location,
        # dice, invoice, story, giveaways, game, unsupported): the payload the
        # viewer draws, under raw_data[kind]. There is no file behind any of them.
        media_payload = extract_media_payload(message.media, seen_at=message_seen_at(message))
        if media_payload is not None:
            payload_kind, payload = media_payload
            message_data["raw_data"][payload_kind] = payload

        # Preserve service-action metadata (e.g. forum topic creations and
        # renames) so historical backfills carry the same raw_data *shape* AND
        # *vocabulary* as the live listener: since the #222 fix both derive
        # action_type from the MessageAction class name via service_action_type
        # (chat_edit_title, chat_joined_by_link, ...). Without this, service
        # events are stored without their payload and are irrecoverable once
        # archived.
        action = getattr(message, "action", None)
        if action is not None:
            message_data["raw_data"]["service_type"] = "service"
            message_data["raw_data"]["action_type"] = service_action_type(action)
            action_title = getattr(action, "title", None)
            if action_title is not None:
                message_data["raw_data"]["new_title"] = _text_with_entities_to_string(action_title)

            # Group ↔ supergroup migration pointers (#228). MessageActionChatMigrateTo
            # carries only ``.channel_id`` (no ``.title``), so the new supergroup id
            # would otherwise be silently dropped; persist it in marked form so a
            # later sweep can reconcile scope even if the migration happened while
            # the archiver was offline. The reverse marker records the old group id.
            if isinstance(action, MessageActionChatMigrateTo):
                message_data["raw_data"]["migrate_to_id"] = get_peer_id(PeerChannel(action.channel_id))
            elif isinstance(action, MessageActionChannelMigrateFrom):
                message_data["raw_data"]["migrate_from_id"] = get_peer_id(PeerChat(action.chat_id))

            # Service messages carry no user-authored text, so synthesize the same
            # human-readable line the live listener stores. Only fill an empty text
            # (a service message with real text is left untouched).
            #
            # The sentence SUBJECT is the affected user for add/kick actions — the
            # person added or removed (mirroring the listener, which resolves
            # event.user_id) — never the admin who performed it. For every other
            # action the sender IS the subject. When the affected user cannot be
            # resolved the text falls back to "Someone ...", never to the wrong name.
            if not message.text:
                action_cls = type(action).__name__
                subject_id = None
                joined_self = False
                if action_cls == "MessageActionChatAddUser":
                    added_users = list(getattr(action, "users", None) or [])
                    joined_self = added_users == [message.sender_id]
                    if added_users and not joined_self:
                        subject_id = added_users[0]
                elif action_cls == "MessageActionChatDeleteUser":
                    affected_id = getattr(action, "user_id", None)
                    if affected_id is not None and affected_id != message.sender_id:
                        subject_id = affected_id

                if subject_id is not None:
                    # Telegram's own user objects, in the order of the action's users.
                    carried = (getattr(message, "action_entities", None) or [None])[0]
                    actor_name = await self._resolve_display_name(subject_id, carried)
                else:
                    actor_name = None
                    if sender is not None:
                        actor_name = getattr(sender, "first_name", "") or getattr(sender, "title", "")
                        if actor_name and getattr(sender, "last_name", None):
                            actor_name += f" {sender.last_name}"
                affected_left = getattr(action, "user_id", None) == message.sender_id
                message_data["text"] = (
                    service_message_text(
                        action,
                        actor_name=actor_name,
                        affected_left=affected_left,
                        affected_joined_self=joined_self,
                    )
                    or ""
                )

        # Capture grouped_id for album detection (multiple photos/videos sent together)
        if message.grouped_id:
            message_data["raw_data"]["grouped_id"] = str(message.grouped_id)

        # Capture forwarded message info (name of original sender)
        if message.fwd_from:
            fwd = message.fwd_from
            # fwd_from.from_name is set when forwarding from hidden users or deleted accounts
            if fwd.from_name:
                message_data["raw_data"]["forward_from_name"] = fwd.from_name
            elif fwd.from_id:
                carried = getattr(getattr(message, "forward", None), "sender", None)
                forward_name = await self._resolve_forward_source_name(fwd.from_id, carried)
                if not forward_name and not await archive_has_one_account(self.db):
                    # A later read that finds no name keeps the one this row stores.
                    forward_name = await self.db.get_forward_from_name(chat_id, message.id, account_id=self.account_id)
                if forward_name:
                    message_data["raw_data"]["forward_from_name"] = forward_name
            # Origin pointer (channel_post / saved_from): what makes the
            # forward header tappable in official apps. Metadata only, no API
            # cost; the viewer links it when the origin chat is archived.
            forward_origin = extract_forward_origin(message)
            if forward_origin:
                message_data["raw_data"]["forward_origin"] = forward_origin

        # Formatting entities (bold/italic/code/spoiler/blockquote/...): the
        # raw text above is what their UTF-16 offsets index into. Without them
        # spoilers arrive pre-revealed and code blocks flatten to body text.
        # An empty list says "no formatting", so a later edit that only adds
        # some is an edit; an absent key (a row from before 9.0) is unknown.
        message_data["raw_data"]["entities"] = message_entities(message) or []

        # Rich Text Editor messages (#470): text and entities above are rendered
        # from the block tree; keep the tree itself so nothing is discarded.
        rich_payload = message_rich_payload(message)
        if rich_payload is not None:
            message_data["raw_data"]["rich_message"] = rich_payload

        # Capture channel post author (signature) if available
        if hasattr(message, "post_author") and message.post_author:
            message_data["raw_data"]["post_author"] = message.post_author

        # Quote-reply excerpt. MessageReplyHeader has NO ``message`` attribute
        # (the old hasattr guard could never fire, so reply_to_text was always
        # None from the sweep): its text field is ``quote_text``, set exactly
        # when the sender quoted part of the target. That excerpt is what the
        # official clients render and it cannot be reconstructed at read time
        # — the viewer's backfill can only fetch the target's FULL text.
        if message.reply_to_msg_id and message.reply_to:
            quote_text = getattr(message.reply_to, "quote_text", None)
            if quote_text:
                # Truncate to first 100 chars like Telegram's own preview
                message_data["reply_to_text"] = quote_text[:100]

        # Handle media
        if message.media:
            # A poll's payload is in raw_data above and it has no media row:
            # there is nothing to download.
            is_poll = media_payload is not None and media_payload[0] == "poll"
            if not is_poll and self.config.should_download_media_for_chat(chat_id):
                # v6.0.0: Download media and store data for later insertion
                # (media is inserted AFTER message to satisfy FK constraint)
                media_result = await self._process_media(message, chat_id)
                if media_result:
                    message_data["_media_data"] = media_result
                    if media_result.get("replaced") is True:
                        # This read's edit replaced the media: the upsert takes
                        # its edit_date even when the caption stayed the same.
                        message_data["media_replaced"] = True

        # Extract reactions (per-emoji aggregate snapshot). Reconciled after the
        # message is inserted; see DatabaseAdapter.reconcile_reactions (#219).
        # A min payload is partial (it may leave out this account's own
        # reaction), so it is flagged: _commit_batch stores it only for a
        # message with no reaction rows yet, where it cannot tombstone anything.
        reactions_obj = getattr(message, "reactions", None)
        message_data["reactions"] = extract_reactions(reactions_obj)
        message_data["_reactions_min"] = bool(getattr(reactions_obj, "min", False))
        message_data["_reactions_observed_at"] = received_at

        # Return message data for batch processing
        return message_data

    async def _ensure_profile_photo(self, entity, marked_id: int = None) -> None:
        """
        Download the current profile photo for users and chats.

        Downloads the profile photo on every backup run to ensure avatars
        stay up-to-date. Files are named `<chat_id>_<photo_id>.jpg` so the
        viewer can pick the freshest version.

        Args:
            entity: Telegram entity (User, Chat, Channel)
            marked_id: The marked chat ID (negative for groups/channels) for consistent file naming
        """
        file_id = marked_id if marked_id is not None else self._get_marked_id(entity)
        avatar_path, _legacy_path = get_avatar_paths(self.config.media_path, entity, file_id)

        # Nothing to download (no avatar set)
        if avatar_path is None:
            logger.debug("No avatar available")
            return

        try:
            # Avoid redundant downloads when we already have the current photo.
            # lexists treats an existing symlink (even one pointing into an
            # archive store like git-annex whose target may be unreachable
            # from this process) as "we have it". Without this guard, a
            # broken-but-intentional symlink at avatar_path made
            # download_profile_photo follow the symlink into a missing
            # parent directory and surface as ENOENT (issue #143).
            if os.path.lexists(avatar_path):
                # Symlink-or-file already in place: skip unless it is a
                # zero-byte regular file from a prior interrupted download.
                if os.path.islink(avatar_path) or os.path.getsize(avatar_path) > 0:
                    return

            result = await self.client.download_profile_photo(
                entity,
                file=avatar_path,
                download_big=False,  # Small size is usually sufficient
            )
            if result:
                logger.info("📷 Avatar downloaded")
        except Exception as e:
            logger.warning(f"Failed to download avatar: {describe_exception(e)}")

    async def _paths_still_named(self, entries: list[tuple[str, str | None]]) -> set[str]:
        """The resolved paths among ``entries`` that a media row of any account still names.

        ``entries`` pairs a resolved path with the value as stored. A row may
        store the same file absolutely or relative to the media root, so every
        form is asked for. On a database error every path counts as named: a
        file is never removed on doubt.
        """
        if not entries:
            return set()
        root = os.path.abspath(self.config.media_path)
        forms: dict[str, str] = {}
        for resolved, stored in entries:
            forms[resolved] = resolved
            if stored:
                forms[stored] = resolved
            relative = os.path.relpath(resolved, root)
            if not relative.startswith(".."):
                forms[relative.replace(os.sep, "/")] = resolved
        try:
            named = await self.db.referenced_file_paths(list(forms))
        except Exception as e:
            logger.warning(f"Could not check which media files are still in use: {describe_exception(e)}")
            return {resolved for resolved, _ in entries}
        return {forms[value] for value in named if value in forms}

    def _chat_folder_links_to(self, blob_path: str, file_name: str) -> bool:
        """Whether any chat folder holds a link named ``file_name`` that leads to ``blob_path``.

        One ``lstat`` per chat folder, never a walk of the folders. A link that
        is not described by any row still keeps its blob.
        """
        media_root = self.config.media_path
        blob_real = os.path.realpath(blob_path)
        try:
            folders = [e.path for e in os.scandir(media_root) if e.is_dir(follow_symlinks=False)]
        except OSError:
            return True  # cannot tell: keep the blob
        for folder in folders:
            if os.path.basename(folder) == "_shared":
                continue
            entry = os.path.join(folder, file_name)
            if os.path.islink(entry) and os.path.realpath(entry) == blob_real:
                return True
        return False

    async def _cleanup_youtube_videos(self) -> None:
        """Remove YouTube link-preview videos a previous run downloaded (#440).

        Runs once per backup, and only when DOWNLOAD_YOUTUBE_VIDEOS is off AND
        YOUTUBE_VIDEOS_DELETE_EXISTING is on. Both are required on purpose: the
        download flag defaults to off, so deleting on that alone would erase
        already-archived video the first time any existing deployment upgraded.

        Only document-backed preview rows are touched. The card's thumbnail
        (tens of KB, and the picture the viewer renders) is a photo-backed row
        and is left alone, as is the message, its text and its raw_data.webpage.

        Deleting the chat-folder entry is NOT enough to reclaim the bytes: with
        DEDUPLICATE_MEDIA on that entry is a symlink and the file lives in
        ``_shared/``, referenced by every chat that saw the same link. So the
        blob is removed too, but only once the last media row referencing its
        content hash is gone — counted across ALL accounts, because the shared
        path carries no account.
        """
        if self.config.download_youtube_videos or not self.config.youtube_videos_delete_existing:
            return

        try:
            records = await self.db.get_webpage_preview_documents(account_id=self.account_id)
        except Exception as e:
            logger.error(f"Could not scan for YouTube link-preview videos: {describe_exception(e)}")
            return

        targets = [record for record in records if is_youtube_url(record.get("url"))]
        if not targets:
            return

        deleted_files = 0
        deleted_symlinks = 0
        freed_bytes = 0
        # file_name -> content_hash of every blob these rows name. Only a row
        # with both is a candidate, as it always was.
        candidate_blobs: dict[str, str] = {}
        entries: list[tuple[str, str]] = []
        seen_paths: set[str] = set()

        for record in targets:
            content_hash = record.get("content_hash")
            file_name = record.get("file_name")
            if content_hash and file_name:
                candidate_blobs.setdefault(file_name, content_hash)
            file_path = resolve_stored_media_path(record.get("file_path"), self.config.media_path)
            # Several rows can name one entry (the same video posted twice).
            if file_path and os.path.lexists(file_path) and file_path not in seen_paths:
                seen_paths.add(file_path)
                entries.append((file_path, record.get("file_path")))

        # Rows first, files second. A file is removed only when no row of any
        # account names it once these rows are gone; if the rows cannot be
        # deleted nothing is removed, and the next run tries again.
        try:
            deleted_records = await self.db.delete_media_records(
                [r["id"] for r in targets], account_id=self.account_id, with_transcripts=True
            )
        except Exception as e:
            logger.error(f"Could not delete YouTube link-preview media rows: {describe_exception(e)}")
            return

        kept = 0
        still_named = await self._paths_still_named(entries)
        for file_path, _stored in entries:
            if file_path in still_named:
                kept += 1
                continue
            try:
                if os.path.islink(file_path):
                    os.unlink(file_path)
                    deleted_symlinks += 1
                else:
                    freed_bytes += os.path.getsize(file_path)
                    os.remove(file_path)
                    deleted_files += 1
            except Exception as e:
                # Type only: an OSError message carries the chat-id folder.
                logger.warning(f"Failed to delete a YouTube preview video: {type(e).__name__}")

        # A blob goes only when nothing refers to it any more: no row of any
        # account by name or by content hash, and no chat-folder link.
        deleted_blobs = 0
        if candidate_blobs:
            shared_dir = os.path.join(self.config.media_path, "_shared")
            try:
                still_referenced = await self.db.count_shared_blob_references(list(candidate_blobs.items()))
            except Exception as e:
                logger.warning(f"Skipping shared-store cleanup: {describe_exception(e)}")
                still_referenced = dict.fromkeys(candidate_blobs, 1)  # assume referenced; never delete on doubt
            for file_name, content_hash in candidate_blobs.items():
                if still_referenced.get(file_name):
                    kept += 1
                    continue
                blob_path = resolve_shared_file_path(shared_dir, file_name, content_hash)
                if not blob_path or os.path.islink(blob_path) or not os.path.isfile(blob_path):
                    continue
                if self._chat_folder_links_to(blob_path, file_name):
                    kept += 1
                    continue
                try:
                    blob_size = os.path.getsize(blob_path)
                    os.remove(blob_path)
                    freed_bytes += blob_size
                    deleted_blobs += 1
                except Exception as e:
                    logger.warning(f"Failed to delete a shared YouTube preview video: {type(e).__name__}")
        if kept:
            logger.info(f"Kept {kept} YouTube preview file(s) another row or link still uses")

        if deleted_records or deleted_files or deleted_symlinks or deleted_blobs:
            logger.info(
                f"YouTube link-preview videos removed: {deleted_records} record(s), "
                f"{deleted_files + deleted_blobs} file(s), {deleted_symlinks} symlink(s), "
                f"{freed_bytes / (1024 * 1024):.1f} MB freed"
            )

    async def _cleanup_existing_media(self, chat_id: int) -> None:
        """
        Delete existing media files and database records for a chat.
        Runs only when the operator sets SKIP_MEDIA_DELETE_EXISTING=true for a
        chat in SKIP_MEDIA_CHAT_IDS; the default keeps what was archived.

        On a deduplicated archive the chat folder holds symlinks into
        _shared/. Those links are removed; the shared file behind them stays
        on disk, and nothing in this codebase reclaims it, so the freed figure
        counts real files only and says so (#444).

        Args:
            chat_id: Chat identifier
        """
        try:
            media_records = await self.db.get_media_for_chat(chat_id, account_id=self.account_id)
            if not media_records:
                logger.debug("No existing media found for chat")
                return

            deleted_files = 0
            deleted_symlinks = 0
            deleted_records = 0
            freed_bytes = 0

            entries: list[tuple[str, str | None]] = []
            seen_paths: set[str] = set()
            for record in media_records:
                # Imported rows never resolved here either, so the file survived
                # while delete_media_for_chat below still dropped its row —
                # orphaning bytes nothing in this codebase ever reclaims (#310).
                file_path = resolve_stored_media_path(record.get("file_path"), self.config.media_path)
                # Several rows can name one entry (the same sticker sent twice).
                if file_path and os.path.exists(file_path) and file_path not in seen_paths:
                    seen_paths.add(file_path)
                    entries.append((file_path, record.get("file_path")))

            # Rows first, files second: an entry another account's copy of
            # the chat still names stays (every account's copy shares the
            # chat folder), and a failed delete removes nothing.
            deleted_records = await self.db.delete_media_for_chat(chat_id, account_id=self.account_id)
            still_named = await self._paths_still_named(entries)

            for file_path, _stored in entries:
                if file_path in still_named:
                    continue
                try:
                    if os.path.islink(file_path):
                        os.unlink(file_path)
                        deleted_symlinks += 1
                    else:
                        freed_bytes += os.path.getsize(file_path)
                        os.remove(file_path)
                        deleted_files += 1
                except Exception as e:
                    # Type only: the path in an OSError message carries the
                    # chat-id folder.
                    logger.warning(f"Failed to delete media file: {type(e).__name__}")

            # Clean up empty chat media directory
            chat_media_dir = os.path.join(self.config.media_path, str(chat_id))
            if os.path.isdir(chat_media_dir):
                try:
                    remaining = os.listdir(chat_media_dir)
                    if not remaining:
                        os.rmdir(chat_media_dir)
                        logger.debug("Removed empty media directory for chat")
                except Exception as e:
                    logger.debug(f"Could not remove media directory for chat: {describe_exception(e)}")

            if deleted_files > 0 or deleted_symlinks > 0 or deleted_records > 0:
                freed_mb = freed_bytes / (1024 * 1024)
                parts = []
                if deleted_files > 0:
                    parts.append(f"{deleted_files} files ({freed_mb:.1f} MB freed)")
                if deleted_symlinks > 0:
                    parts.append(f"{deleted_symlinks} symlinks removed (their shared files stay in _shared/)")
                parts.append(f"{deleted_records} DB records deleted")
                logger.info(f"Cleaned up existing media for chat: {', '.join(parts)}")

        except Exception as e:
            logger.error(f"Error cleaning up existing media for chat: {describe_exception(e)}")

    async def _refresh_message_for_media(self, chat_id: int, message: Message) -> Message | None:
        """Best-effort re-fetch so Telegram issues an updated media reference/location.

        Bounded by ``MEDIA_REFRESH_TIMEOUT_SECONDS`` so it can never hang, and
        swallows transient errors (returning ``None``) so a failed refresh never
        blows up the surrounding retry loop. Handles a deleted/unavailable
        message (``[]`` or ``[None]``) by returning ``None``.
        """

        async def _get_messages_once():
            # Time only the single Telegram call, so call_with_flood_retry still
            # owns (and is never cancelled mid-) any FloodWait sleep.
            return await asyncio.wait_for(
                self.client.get_messages(chat_id, ids=[message.id]),
                timeout=MEDIA_REFRESH_TIMEOUT_SECONDS,
            )

        try:
            fresh_messages = await call_with_flood_retry(
                _get_messages_once,
                non_retryable=lambda exc: isinstance(exc, TimeoutError),
                # A local closure has no owner to infer the client from, and this
                # runs on the media path that reported #265 — pass it explicitly
                # or the refresh retries against a disconnected client.
                client=self.client,
            )
        except (TimeoutError, RPCError, ConnectionError, OSError) as e:
            logger.debug("Could not refresh media reference (%s)", type(e).__name__)
            return None
        if fresh_messages and fresh_messages[0]:
            return fresh_messages[0]
        return None

    async def _fetch_media_bytes_bounded(self, message: Message, tmp_path: str, file_size: int, timeout_val):
        """``_fetch_media_bytes`` bounded by a per-operation timeout.

        Timing only the single download operation (rather than the whole
        ``call_with_flood_retry`` wrapper) ensures a Telegram FloodWait sleep is
        never cancelled by the download timeout. A timed-out operation raises
        ``TimeoutError``, which ``_is_non_retryable_media_op`` lets propagate to
        the outer retry loop.

        Caveat since #232: floods absorbed inside Telethon by
        ``absorb_media_floods`` (up to MEDIA_FLOOD_SLEEP_THRESHOLD seconds each)
        sleep INSIDE this timeout and count toward it; only above-threshold
        floods still raise before the timeout can cancel them. When raising
        MEDIA_FLOOD_SLEEP_THRESHOLD on flood-heavy accounts, raise
        DOWNLOAD_TIMEOUT_SECONDS along with it.
        """
        coro = self._fetch_media_bytes(message, tmp_path, file_size)
        if timeout_val is None:
            return await coro
        return await asyncio.wait_for(coro, timeout=timeout_val)

    async def _download_media_to_path(self, message: Message, tmp_path: str, file_size: int, chat_id: int):
        """Download a message's media to ``tmp_path`` with bounded refresh + retry.

        Transient Telegram errors that a fresh message can fix — an expired file
        reference, or an unavailable/invalid media *location* — trigger a
        re-fetch of the message (for a new reference/location). A location error
        is a transient server-side condition, so we also pause with exponential
        backoff before retrying; an expired reference is fixed by the refresh
        itself and is retried immediately. After ``MEDIA_REFRESH_MAX_ATTEMPTS``
        the last real error is raised so the caller records the item as
        not-downloaded; the next scheduled backup run re-attempts it.

        A download shorter than the size Telegram declares for a document is
        not a finished file (``ShortDownloadError``): it is tried again, and
        after the last attempt the error is raised like any other, so the row
        is recorded not downloaded and the pending drain retries it.

        Returns the downloaded path on success.
        """
        timeout = getattr(self.config, "download_timeout_seconds", 3600)
        timeout_val = timeout if isinstance(timeout, int) and timeout > 0 else None
        last = MEDIA_REFRESH_MAX_ATTEMPTS - 1
        try:
            for attempt in range(MEDIA_REFRESH_MAX_ATTEMPTS):
                # Start each attempt clean so a prior partial never corrupts it.
                if os.path.exists(tmp_path):
                    os.remove(tmp_path)
                try:
                    landed = await call_with_flood_retry(
                        self._fetch_media_bytes_bounded,
                        message,
                        tmp_path,
                        file_size,
                        timeout_val,
                        non_retryable=_is_non_retryable_media_op,
                    )
                    check_complete_download(
                        landed if isinstance(landed, str) else tmp_path, declared_document_size(message)
                    )
                    return landed
                except ShortDownloadError:
                    if attempt >= last:
                        logger.warning(
                            "Media download stopped early on all %d attempt(s); leaving it for a future backup run",
                            attempt + 1,
                        )
                        raise
                    logger.warning(
                        "Media download stopped early (attempt %d/%d); retrying",
                        attempt + 1,
                        MEDIA_REFRESH_MAX_ATTEMPTS,
                    )
                except (FileReferenceExpiredError, RPCError) as e:
                    is_expired_ref = isinstance(e, FileReferenceExpiredError)
                    if not is_expired_ref and not is_media_location_error(e):
                        raise  # not refreshable — let the outer handler record it
                    if attempt >= last:
                        logger.warning(
                            "Media still unavailable after %d attempt(s) (%s); leaving it for a future backup run",
                            attempt + 1,
                            type(e).__name__,
                        )
                        raise
                    refreshed = await self._refresh_message_for_media(chat_id, message)
                    if refreshed is not None:
                        message = refreshed
                        logger.info(
                            "Refreshed media reference after a transient error (attempt %d/%d); retrying",
                            attempt + 1,
                            MEDIA_REFRESH_MAX_ATTEMPTS,
                        )
                    else:
                        logger.info(
                            "Could not refresh media reference (attempt %d/%d); retrying anyway",
                            attempt + 1,
                            MEDIA_REFRESH_MAX_ATTEMPTS,
                        )
                    if not is_expired_ref:
                        await asyncio.sleep(_media_retry_backoff_seconds(attempt))
                except TimeoutError:
                    if attempt >= last:
                        logger.error(
                            "Media download timed out after %ss on attempt %d/%d; giving up for this run "
                            "(absorbed FloodWait sleeps count toward DOWNLOAD_TIMEOUT_SECONDS — "
                            "consider raising it on flood-heavy accounts)",
                            timeout,
                            attempt + 1,
                            MEDIA_REFRESH_MAX_ATTEMPTS,
                        )
                        raise
                    logger.warning(
                        "Media download timed out after %ss (attempt %d/%d); retrying",
                        timeout,
                        attempt + 1,
                        MEDIA_REFRESH_MAX_ATTEMPTS,
                    )
                except ValueError as e:
                    # Telethon raises a bare ValueError ("Request was unsuccessful
                    # N time(s)") when one request exhausts its internal retry
                    # budget — e.g. >= request_retries FloodWaits absorbed inside
                    # a single chunk call, a failure mode that exists once
                    # absorb_media_floods is active (#232). Match its message so
                    # unrelated ValueErrors are not mislabeled as flood exhaustion.
                    if str(e).startswith("Request was unsuccessful"):
                        logger.warning(
                            "Media download gave up after repeated in-request retries "
                            "(likely sustained FloodWaits within one request); "
                            "leaving it for a future backup run"
                        )
                    raise
            # Defensive: the loop returns on success or raises on the final attempt.
            raise FileReferenceExpiredError(request=None)
        except BaseException:
            # Never leave a partial .part behind on failure or cancellation.
            if os.path.exists(tmp_path):
                try:
                    os.remove(tmp_path)
                except OSError:
                    pass
            raise

    async def _keep_replaced_media(self, message: Message, chat_id: int, source: str) -> bool:
        """True when an edit replaced this message's photo or file since it was archived.

        Asks ``reconcile_media_row`` with the file id the message carries now.
        When the archived row holds another file, the row is kept as a media
        version and comes back empty under a new id. This only records the
        replacement; ``_download_replaced_media`` fetches the new file.
        """
        media = getattr(message, "media", None)
        if not media:
            return False
        media_type = self._get_media_type(media)
        telegram_file_id = media_file_id(media)
        if not media_type or telegram_file_id is None:
            return False
        row = await self.db.reconcile_media_row(
            chat_id,
            message.id,
            media_type,
            account_id=self.account_id,
            telegram_file_id=telegram_file_id,
            source=source,
            edit_date=getattr(message, "edit_date", None),
            edit_hide=message_edit_hide(message),
        )
        return isinstance(row, dict) and row.get("replaced") is True

    async def _keep_snapshots(self, message: Message, chat_id: int, source: str) -> None:
        """Keep the poll or link-preview state a read shows when it differs from the newest kept.

        ``raw_data`` keeps the first capture; ``record_message_snapshots``
        adds a ``message_snapshots`` row for a later state and nothing when it
        matches. Live locations are not followed.
        """
        media = getattr(message, "media", None)
        observed = {}
        poll = extract_media_poll(media)
        if poll is not None:
            observed["poll"] = poll
        preview = extract_webpage_preview(media)
        if preview is not None:
            observed["preview"] = preview
        if observed:
            await self.db.record_message_snapshots(
                chat_id, message.id, observed, account_id=self.account_id, source=source
            )

    async def _apply_edit(self, message: Message, chat_id: int, source: str, *, media_changed: bool) -> str:
        """Apply a read's text, formatting and edit date to the archived message; the outcome.

        ``media_changed`` says this read's edit replaced the photo or file
        (``_keep_replaced_media``): it moves ``edit_date`` even when the
        caption stayed the same, as the listener does.
        """
        whole = await complete_rich_message(self.client, message)
        outcome, _ = await self.db.update_message_text(
            chat_id,
            message.id,
            message_plain_text(message),
            message.edit_date,
            account_id=self.account_id,
            edit_hide=message_edit_hide(message),
            entities=message_entities(message),
            update_entities=True,
            rich_message=message_rich_payload(message),
            source=source,
            media_changed=media_changed,
            text_may_be_truncated=not whole,
        )
        return outcome

    async def _download_replaced_media(self, message: Message, chat_id: int) -> None:
        """Fetch the media an edit put in place of the kept one.

        The same rules as any download: nothing for a chat in SKIP_MEDIA_CHAT_IDS
        (the row keeps the new file's identity and no file), and _process_media
        applies MAX_MEDIA_SIZE_MB, DOWNLOAD_MEDIA_TYPES and the YouTube rule.
        """
        if not self.config.should_download_media_for_chat(chat_id):
            return
        result = await self._process_media(message, chat_id)
        if result:
            await self.db.insert_media(result, account_id=self.account_id)

    async def _process_media(self, message: Message, chat_id: int) -> dict | None:
        """
        Process and download media from a message.

        Args:
            message: Message object with media
            chat_id: Chat identifier

        Returns:
            Dictionary with media information, or None if skipped
        """
        media = message.media
        media_type = self._get_media_type(media)

        if not media_type:
            return None

        # Telegram's id of the photo or document: the file's identity, and the
        # uniqueness prefix of its file name.
        telegram_file_id = media_file_id(media)

        # The id belongs to the ROW, not to this classification. Reuse whatever
        # the message's existing media row is filed under and correct only its
        # type; mint a fresh id only when the message has no row yet. Minting
        # from the type on every call is what made a reclassified round video
        # (video -> video_note) a second row, leaving the first pending forever.
        # With the file id, a row that holds another file (an edit replaced the
        # media) is kept as a media version first and comes back empty under a
        # new id, so the new file is downloaded beside the old one and never
        # into its row.
        existing = await self.db.reconcile_media_row(
            chat_id,
            message.id,
            media_type,
            account_id=self.account_id,
            telegram_file_id=telegram_file_id,
            source="backup",
            edit_date=getattr(message, "edit_date", None),
            edit_hide=message_edit_hide(message),
        )
        if isinstance(existing, dict) and existing.get("superseded") is True:
            # The archive holds other media for this message than this read
            # shows (a newer edit, or a replacement that could not be kept):
            # nothing is downloaded into that row.
            logger.debug("Media not processed: the archive holds newer media for this message")
            return None
        result = await self._media_row_for(message, chat_id, media, media_type, telegram_file_id, existing)
        result = self._fill_broken_row_path(existing, result)
        if isinstance(existing, dict) and existing.get("replaced") is True:
            # Tells the message upsert that this read's edit replaced the media.
            # With no row to write (a YouTube preview video declined), the
            # replaced row as it stands carries that, and writing it changes
            # nothing.
            if result is None:
                result = existing
            result["replaced"] = True
        return result

    async def _map_preview_row(
        self, message: Message, chat_id: int, media, media_type: str, media_id: str, existing: dict | None
    ) -> dict:
        """The media row of a location, a venue or a live location, with its map picture.

        The picture is fetched when the row has none yet
        (``fetch_map_preview``), and kept on the row as its file. Every other
        read writes the row with no ``downloaded`` key and no file size, so
        insert_media keeps a picture any writer stored: a read used to send
        ``downloaded`` False and size 0, which reset both on a row holding a
        file. A live location this read shows at another point than its
        picture gets the picture of the new point, as the Telegram apps draw
        the latest position; the earlier picture stays on disk (pictures are
        named by their point and never removed). Only this read refreshes it,
        not the listener, which sees every update of the position. A row
        Telegram serves no picture for is marked ``MAP_NOT_SERVED_REASON``.
        """
        row = {"id": media_id, "type": media_type, "message_id": message.id, "chat_id": chat_id, "file_size": None}
        has_picture = isinstance(existing, dict) and is_map_preview_name(existing.get("file_name"))
        if has_picture and not self._live_point_moved(media, media_type, existing):
            return row
        result = await self._map_preview(media, chat_id)
        if not has_picture and result.get("status") in ("not_served", "no_point"):
            row["skip_reason"] = MAP_NOT_SERVED_REASON
        if result.get("status") == "saved":
            row.update(
                {
                    "file_name": result["file_name"],
                    "file_path": result["file_path"],
                    "file_size": result["file_size"],
                    "mime_type": result["mime_type"],
                    "width": result["width"],
                    "height": result["height"],
                    "downloaded": True,
                    "download_date": utcnow_naive(),
                }
            )
        return row

    @staticmethod
    def _live_point_moved(media, media_type: str, existing: dict) -> bool:
        """True when a live location now shows another point than its stored picture."""
        if media_type != "geo_live":
            return False
        point = map_point(media)
        if point is None:
            return False
        stem, _extension = os.path.splitext(existing.get("file_name") or "")
        return map_preview_stem(point[0], point[1]) != stem

    async def _map_preview(self, media, chat_id: int) -> dict:
        """``fetch_map_preview`` for one location, until a FloodWait pauses map pictures for this run.

        A FloodWait longer than MEDIA_FLOOD_SLEEP_THRESHOLD stops the pictures
        for the rest of the run, so the backup never stalls on maps; the rows
        get their picture from a later read or from ``backfill-details``.
        """
        if getattr(self, "_map_previews_paused", False):
            return {"status": "paused"}
        threshold = getattr(self.config, "media_flood_sleep_threshold", 60)
        if not isinstance(threshold, int) or isinstance(threshold, bool):
            threshold = 60
        result = await fetch_map_preview(
            self.client,
            media,
            os.path.join(self.config.media_path, str(chat_id)),
            flood_sleep_threshold=threshold,
        )
        if result.get("status") == "flood":
            self._map_previews_paused = True
            logger.warning(
                f"Map pictures paused for this run after a FloodWait of {result.get('seconds', 0)}s; "
                "a later run or backfill-details fetches the rest"
            )
        return result

    async def _media_row_for(
        self,
        message: Message,
        chat_id: int,
        media,
        media_type: str,
        telegram_file_id: str | None,
        existing: dict | None,
    ) -> dict | None:
        """The media row for a message, downloading its file when that is allowed.

        ``existing`` is the message's media row from ``reconcile_media_row``,
        or None when it has none yet.
        """
        payload = downloadable_media_payload(media)
        media_id = existing["id"] if existing else f"{chat_id}_{message.id}_{media_type}"

        # Metadata-only kinds (contacts, locations, polls, and the nine
        # extended kinds) are Telegram message payloads rather than
        # downloadable files. Store them as metadata-only records when the
        # caller asks for media processing.
        if media_type in METADATA_ONLY_MEDIA_TYPES:
            if media_type in MAP_PREVIEW_TYPES:
                return await self._map_preview_row(message, chat_id, media, media_type, media_id, existing)
            return {
                "id": media_id,
                "type": media_type,
                "message_id": message.id,
                "chat_id": chat_id,
                "file_size": 0,
                "downloaded": False,
            }

        # Reuse the bytes already on disk instead of fetching them again. This
        # subsumes the old import-adoption path: a Telegram Desktop export
        # writes the file and the row, and the sweep meeting that message later
        # should not re-download it. The FILE decides, not the row's flag --
        # adoption used to answer "downloaded: True" without ever looking at the
        # disk, so a verify pass counted a corrupted import as re-downloaded and
        # deleted the sidestepped original, destroying the only copy.
        # A link whose _shared entry is gone holds no bytes, so it is not reused:
        # the download below fills that entry under the name the link holds.
        # A row that says downloaded and whose file is not provably gone keeps
        # that flag when a download fails: a share that dropped makes every
        # file read as missing, and that is no evidence the file is gone.
        keeps_flag = False
        if existing is not None and existing["downloaded"]:
            on_disk = resolve_stored_media_path(existing.get("file_path"), self.config.media_path)
            if on_disk and os.path.lexists(on_disk):
                if not self._broken_shared_link(on_disk):
                    return existing
                if not hasattr(self, "_broken_links_met"):
                    self._broken_links_met = set()
                self._broken_links_met.add(existing["id"])
            media_root = self._visible_media_root()
            if media_root is None:
                # The media folder is not visibly there: a download would land
                # beside the volume, not on it. The row stays as it is.
                return existing
            keeps_flag = not self._missing_under_root(on_disk, media_root)

        # The video Telegram attaches to a YouTube link preview, when the archive
        # was not asked for it (#440). Declined AFTER the reuse branch above, so a
        # copy already on disk keeps its row until YOUTUBE_VIDEOS_DELETE_EXISTING
        # removes it; nothing here ever deletes. No row is written either: the
        # message keeps its text and its raw_data.webpage card, and a row with
        # downloaded=0 would be re-attempted by the pending drain every run.
        if not self.config.download_youtube_videos and is_youtube_preview_video(media):
            logger.debug("Skipping YouTube link-preview video (DOWNLOAD_YOUTUBE_VIDEOS=false)")
            return None

        # DOWNLOAD_MEDIA_TYPES / DOWNLOAD_DOCUMENT_MIME_TYPES: media the
        # operator did not ask for is recorded with its metadata (name, MIME,
        # dimensions, size) while the bytes stay on Telegram. Modeled on the
        # oversize skip below: no ``downloaded`` key on purpose — insert_media
        # COALESCEs the stored flag, so tightening the filter never
        # un-downloads an already-stored file, and callers that test the
        # outcome use ``.get("downloaded")``, so an absent key still reads as
        # "not downloaded". The pending drain re-runs the same predicate
        # (_retry_pending_media_downloads), so the row is never re-fetched
        # and never charges a download attempt.
        if not media_download_allowed(self.config, media, media_type):
            logger.debug(f"Skipping filtered media (type: {media_type})")
            return {
                "id": media_id,
                "type": media_type,
                "message_id": message.id,
                "chat_id": chat_id,
                "file_name": self._get_media_filename(message, media_type, telegram_file_id),
                "skip_reason": "filtered",  # #465: the viewer says why, not "pending"
                "telegram_file_id": telegram_file_id,
                **extract_media_attributes(payload),
            }

        # Check file size (estimated)
        file_size = self._get_media_size(payload)
        max_size = self.config.get_max_media_size_bytes()

        if file_size > max_size:
            logger.debug(f"Skipping large media file: {file_size / 1024 / 1024:.2f} MB")
            # No ``downloaded`` key on purpose: nothing was attempted, so this row
            # knows nothing about what is on disk. Per insert_media's contract an
            # omitted key means "keep the stored flag" (0 on a fresh insert), which
            # stops a lowered MAX_MEDIA_SIZE from marking an already-downloaded file
            # as missing — it would vanish from the gallery and never be retried,
            # since the over-limit file_size below excludes it from
            # get_pending_media_downloads. Callers that test the outcome use
            # ``.get("downloaded")``, so an absent key still reads as "not downloaded".
            return {
                "id": media_id,
                "type": media_type,
                "message_id": message.id,
                "chat_id": chat_id,
                "file_size": file_size,
                "skip_reason": "oversize",  # #465: the viewer says why, not "pending"
                "telegram_file_id": telegram_file_id,
            }

        # Download media (with optional global deduplication)
        try:
            # Create chat-specific media directory
            chat_media_dir = os.path.join(self.config.media_path, str(chat_id))
            os.makedirs(chat_media_dir, exist_ok=True)

            # Generate filename using file_id for automatic deduplication
            file_name = self._get_media_filename(message, media_type, telegram_file_id)
            file_path = os.path.join(chat_media_dir, file_name)

            # Check if deduplication is enabled
            content_hash = None
            if getattr(self.config, "deduplicate_media", True):
                # Global deduplication: use _shared directory for actual files
                shared_dir = os.path.join(self.config.media_path, "_shared")
                os.makedirs(shared_dir, exist_ok=True)

                async def _download_fn(tmp_path):
                    return await self._download_media_to_path(message, tmp_path, file_size, chat_id)

                shared_file_path, content_hash, kept_entry = await download_and_shard_media(
                    db=self.db,
                    download_coro=_download_fn,
                    shared_dir=shared_dir,
                    chat_media_dir=chat_media_dir,
                    file_name=file_name,
                    file_path=file_path,
                    logger=logger,
                    account_id=self.account_id,
                    declared_size=declared_document_size(message),
                )
                if kept_entry:
                    # The complete download, kept beside a short file it does
                    # not extend: the row names it.
                    file_path = kept_entry
                    file_name = os.path.basename(kept_entry)
                if not shared_file_path and not os.path.lexists(file_path):
                    # A download that yields no file must still leave a row:
                    # the retry drain only sees downloaded=0 rows, so returning
                    # None here made this failure shape permanently silent
                    # while the sibling exception path was retried every cycle.
                    logger.warning("Media download did not produce a file; recorded for retry")
                    return _failed_media_row(
                        media_id, media_type, message.id, chat_id, telegram_file_id, keeps_flag=keeps_flag
                    )

                # Backup-specific post-processing: update file_size from disk
                if not shared_file_path:
                    shared_file_path = resolve_shared_file_path(shared_dir, file_name, content_hash)
                actual_path = shared_file_path if shared_file_path and os.path.exists(shared_file_path) else file_path
                if os.path.exists(actual_path):
                    file_size = os.path.getsize(actual_path)
                    if not content_hash:
                        content_hash = await compute_file_hash_async(actual_path)
            else:
                # No deduplication - download directly to chat directory.
                # lexists short-circuits the download when a symlink is
                # already recorded, even if its target is unreachable. A link
                # left from a deduplicated period whose _shared entry is gone
                # is the exception: the download lands under the name the link
                # holds, and the link stays as it is.
                # A file shorter than Telegram declares (a download from a
                # late-2025 release that stopped early) is downloaded again and
                # replaced once its bytes prove to be the start of the new ones.
                missing_target = self._broken_shared_link(file_path)
                short_target = None
                if not missing_target:
                    short_target = short_file_behind(
                        file_path, os.path.join(self.config.media_path, "_shared"), declared_document_size(message)
                    )
                if not os.path.lexists(file_path) or missing_target or short_target:
                    task_id = id(asyncio.current_task()) if asyncio.current_task() else 0
                    tmp_file_path = f"{file_path}.{os.getpid()}.{task_id}.part"
                    actual_path = await self._download_media_to_path(message, tmp_file_path, file_size, chat_id)
                    landed = finalize_atomic_download(
                        actual_path if isinstance(actual_path, str) else None,
                        tmp_file_path,
                        tmp_file_path if short_target else (missing_target or file_path),
                    )
                    if short_target and landed:
                        try:
                            kept = await asyncio.to_thread(
                                replace_short_file_or_keep_beside, short_target, landed, file_path
                            )
                        finally:
                            if os.path.exists(landed):
                                os.remove(landed)  # the private .part copy
                        if kept:
                            # The short file's bytes are not the start of the
                            # new ones: it stays, and the row names the
                            # complete download kept beside it.
                            logger.warning(
                                "Kept a new download beside a cut-short media file whose bytes differ from it"
                            )
                            file_path = kept
                            file_name = os.path.basename(kept)
                            landed = kept
                        else:
                            logger.info("Replaced a media file whose earlier download had stopped early")
                            landed = short_target
                    if landed is None:
                        file_path = None
                    if not file_path or not os.path.exists(file_path):
                        # Same retryable row as the dedup branch above.
                        logger.warning("Media download did not produce a file; recorded for retry")
                        return _failed_media_row(
                            media_id, media_type, message.id, chat_id, telegram_file_id, keeps_flag=keeps_flag
                        )
                    logger.debug(f"Downloaded media: {file_name}")

                # Update file_size and compute hash from disk
                if os.path.exists(file_path):
                    file_size = os.path.getsize(file_path)
                    content_hash = await compute_file_hash_async(file_path)

            # Extract media metadata via the SHARED extractor (#263). The listener
            # writes the same columns from the same helper, so this sweep's upsert
            # re-writes identical values instead of nulling what live capture stored.
            # ``file_size`` is overridden afterwards because only the sweep knows the
            # real on-disk size (the helper reports Telegram's declared size).
            media_data = {
                "id": media_id,
                "type": media_type,
                "message_id": message.id,
                "chat_id": chat_id,
                "file_name": file_name,
                "file_path": file_path,
                "content_hash": content_hash,
                "downloaded": True,
                "download_date": utcnow_naive(),
                "telegram_file_id": telegram_file_id,
                # Date and path for the file when another writer stored other
                # media first: it is kept as an earlier media (insert_media).
                "version_date": media_read_date(message),
                "version_source": "backup",
                **extract_media_attributes(payload),
                "file_size": file_size,
            }

            # Thumbnail order: Telegram's own frame, then a local 320px still,
            # then the viewer's request-time generation. A false from either
            # cache step is not fatal; the next one still runs.
            try:
                await _cache_telegram_video_thumb(self.client, message, file_path, self.config.media_path, media_type)
            except Exception:
                pass
            try:
                # PIL decode+resize is CPU work; inline it stalls the shared loop
                # (same invariant as the hashing above).
                await asyncio.to_thread(_pre_generate_thumbnail, file_path, self.config.media_path)
            except Exception:
                pass  # Non-critical, viewer generates on-demand as fallback

            # Return media data - caller is responsible for inserting to database
            # (to ensure message exists before media FK constraint)
            return media_data

        except Exception as e:
            logger.error(f"Error downloading media: {describe_exception(e)}")
            return _failed_media_row(media_id, media_type, message.id, chat_id, telegram_file_id, keeps_flag=keeps_flag)

    def _should_parallelize(self, message, file_size: int) -> bool:
        """Decide whether this file should use the parallel chunked path.

        Gated by config (default OFF), a size threshold, and a one-time client
        capability probe. Returns False for anything that should stay on the
        proven single-stream ``download_media`` path.
        """
        # Strict ``is True`` (not truthiness): a real Config sets a bool, while a
        # MagicMock config returns a truthy mock — this keeps the feature off in
        # tests/callers that never opted in, and off by default in production.
        if getattr(self.config, "parallel_download_enabled", False) is not True:
            return False
        if getattr(self, "_parallel_download_disabled", False):
            return False
        if file_size < self.config.get_parallel_download_min_size_bytes():
            return False
        if not supports_parallel_download(self.client):
            # Probe once; if the installed Telethon lacks the internals we need,
            # stop trying for the whole run instead of re-probing every file.
            logger.warning("Parallel download unavailable (Telethon internals missing); using single-stream")
            self._parallel_download_disabled = True
            return False
        return True

    async def _fetch_media_bytes(self, message, tmp_path, file_size: int):
        """Fetch a message's media to ``tmp_path`` (the bytes-fetch primitive).

        Swaps only the transport: callers keep ``call_with_flood_retry``, the
        timeout, the ``FileReferenceExpired`` refresh loop, and dedup/sharding.
        Uses the parallel transferrer for large files when enabled, otherwise
        the single-stream ``client.download_media``. A parallel attempt that
        reports itself unavailable transparently falls back to single-stream for
        that file; FloodWait and other real errors propagate unchanged so the
        caller's single retry budget governs them. Runs under
        ``absorb_media_floods`` (#232): floods up to MEDIA_FLOOD_SLEEP_THRESHOLD
        seconds are absorbed in place by Telethon so the transfer resumes at the
        current offset; larger floods still propagate.
        """
        async with absorb_media_floods(self.client, getattr(self.config, "media_flood_sleep_threshold", 0)):
            if self._should_parallelize(message, file_size):
                if self._parallel_downloader is None:
                    self._parallel_downloader = ParallelDownloader(
                        self.client,
                        connections=self.config.parallel_download_connections,
                        part_size=self.config.get_parallel_download_part_size_bytes(),
                        max_file_size=self.config.get_max_media_size_bytes(),
                    )
                try:
                    return await self._parallel_downloader.download_media(message, tmp_path)
                except ParallelDownloadUnavailable as exc:
                    logger.info(
                        "Parallel download not applicable (%s); falling back to single-stream", describe_exception(exc)
                    )
            return await self.client.download_media(message, tmp_path)

    def _get_media_size(self, media) -> int:
        """Get estimated size of media object in bytes."""
        # Document (Video, Audio, File)
        if hasattr(media, "document") and media.document:
            return getattr(media.document, "size", 0)

        # Photo (find largest size)
        if hasattr(media, "photo") and media.photo:
            sizes = getattr(media.photo, "sizes", [])
            if sizes:
                # The full-resolution rendition is PhotoSizeProgressive, which
                # carries NO scalar .size — only a list of progressive byte
                # offsets. Reading .size off it scored the largest rendition
                # as 0, so the MAX_MEDIA_SIZE_MB gate failed open for exactly
                # the photos it exists to block. _photo_size_bytes reads both
                # shapes; take the max across renditions.
                return max(_photo_size_bytes(s) for s in sizes)

        # Fallback to direct attribute
        return getattr(media, "size", 0)

    def _get_media_type(self, media) -> str | None:
        """Get media type as string.

        Delegates to the shared classifier: this used to be a byte-identical
        copy in each capture lane, which is how ``video_note`` ended up
        unimplemented in both at once.
        """
        return classify_media_type(media)

    def _get_media_filename(self, message: Message, media_type: str, telegram_file_id: str = None) -> str:
        """
        Generate a unique filename using Telegram's file_id.
        Properly handles files sent "as documents" by checking mime_type and original filename.
        """
        # First, try to get original filename from document attributes
        original_name = None
        mime_type = None

        media_payload = downloadable_media_payload(message.media)
        if hasattr(media_payload, "document") and media_payload.document:
            doc = media_payload.document
            mime_type = getattr(doc, "mime_type", None)

            for attr in getattr(doc, "attributes", None) or ():
                if hasattr(attr, "file_name") and attr.file_name:
                    original_name = attr.file_name
                    break

        # If we have original filename, use it (with file_id prefix for uniqueness).
        # Length-budget the decorative name so it stays writable on constrained
        # filesystems (Synology/eCryptfs ~143 bytes); the file_id prefix + extension
        # are always preserved. (#212)
        if original_name and telegram_file_id:
            return build_media_filename(telegram_file_id, original_name, self.config.max_filename_bytes)

        # No usable original name — shared fallback (message_utils) keeps this
        # identical to the listener's ingest path for the same inputs.
        return fallback_media_filename(telegram_file_id, media_type, mime_type, message.id)

    def _get_media_extension(self, media_type: str) -> str:
        """Get file extension for media type (fallback only)."""
        extensions = {
            "photo": "jpg",
            "video": "mp4",
            "audio": "mp3",
            "voice": "ogg",
            "document": "bin",  # Only used if mime_type detection fails
        }
        return extensions.get(media_type, "bin")

    async def _fetch_archived_membership(self, entities) -> set[int] | None:
        """Which of these peers live in Telegram's archived folder (folder 1).

        Whitelist mode never lists dialogs — the full fetch can hang on large
        accounts (#95) — so archived status comes from batched GetPeerDialogs
        requests covering exactly the given peers: bounded by the whitelist
        size, not the account's dialog count. Returns None when any batch
        fails; the caller must then write no is_archived at all rather than
        claim 0.
        """
        from telethon.tl.functions.messages import GetPeerDialogsRequest
        from telethon.tl.types import InputDialogPeer

        archived: set[int] = set()
        for start in range(0, len(entities), 100):
            batch = entities[start : start + 100]
            try:
                peers = [InputDialogPeer(await self.client.get_input_entity(e)) for e in batch]
                result = await call_with_flood_retry(self.client, GetPeerDialogsRequest(peers=peers))
                for dlg in getattr(result, "dialogs", []):
                    if getattr(dlg, "folder_id", None) == 1:
                        archived.add(get_peer_id(dlg.peer))
            except Exception as e:
                # Type only — never peer ids (PII rule).
                logger.warning(f"Could not determine archived status for whitelisted chats: {e.__class__.__name__}")
                return None
        return archived

    async def _fetch_chat_description(self, entity) -> dict:
        """The current "about" text of a chat, from Telegram's full-info request.

        The dialog entity never carries it (``about`` lives only in the *Full
        objects), so this is one extra request per chat per run and runs only
        when DOWNLOAD_CHAT_DESCRIPTION is on. For channels and supergroups the
        same answer carries the member count the dialog entity also lacks. On
        any failure the chat keeps whatever the row already holds: the returned
        dict is merged into chat_data, and upsert_chat updates only the keys
        that are present.
        """
        if getattr(self, "_description_fetch_paused", False):
            return {}
        if isinstance(entity, Channel):
            from telethon.tl.functions.channels import GetFullChannelRequest

            request = GetFullChannelRequest(channel=entity)
        elif isinstance(entity, Chat):
            from telethon.tl.functions.messages import GetFullChatRequest

            request = GetFullChatRequest(chat_id=entity.id)
        elif isinstance(entity, User):
            from telethon.tl.functions.users import GetFullUserRequest

            request = GetFullUserRequest(id=entity)
        else:
            return {}
        # Called directly, not through call_with_flood_retry: that helper sleeps out
        # a FloodWait (up to an hour) before the chat's messages get their turn, and
        # a description is not worth stalling the archive for. One FloodWait pauses
        # the fetch for the rest of the run; the next run tries again.
        try:
            full = await self.client(request)
        except (FloodWaitError, FloodPremiumWaitError) as e:
            self._description_fetch_paused = True
            logger.warning(f"Chat descriptions are skipped for the rest of this run after a FloodWait of {e.seconds}s")
            return {}
        except Exception as e:
            logger.warning(f"Could not fetch a chat description: {e.__class__.__name__}")
            return {}
        info = getattr(full, "full_chat", None) or getattr(full, "full_user", None)
        about = getattr(info, "about", None)
        fields: dict = {"description": about if isinstance(about, str) and about else None}
        count = getattr(info, "participants_count", None)
        if isinstance(count, int):
            fields["participants_count"] = count
        return fields

    def _extract_chat_data(self, entity, is_archived: bool | None = False) -> dict:
        """Extract chat data from entity.

        Args:
            entity: Telegram entity (User, Chat, Channel)
            is_archived: Whether this chat is from the archived folder;
                None means unknown and omits the key entirely
        """
        # Use marked ID (with -100 prefix for channels/supergroups) for consistency
        chat_data = {"id": self._get_marked_id(entity)}

        if isinstance(entity, User):
            chat_data["type"] = "private"
            chat_data["first_name"] = entity.first_name
            chat_data["last_name"] = entity.last_name
            chat_data["username"] = entity.username
            chat_data["phone"] = entity.phone
            # A deleted account comes back with no names; the flag records the
            # deletion and keeps the names the archive already has.
            chat_data["account_deleted"] = account_deleted(entity)
        elif isinstance(entity, Chat):
            chat_data["type"] = "group"
            chat_data["title"] = entity.title
            chat_data["participants_count"] = entity.participants_count
        elif isinstance(entity, Channel):
            chat_data["type"] = "channel" if not entity.megagroup else "group"
            chat_data["title"] = entity.title
            chat_data["username"] = entity.username
            # v6.2.0: Detect forum-enabled chats
            if getattr(entity, "forum", False):
                chat_data["is_forum"] = 1

        # v6.2.0: Track archived status. Set explicitly when known; on None
        # (unknown) the key is omitted so the adapter's presence guard keeps
        # whatever an earlier run recorded instead of overwriting it with 0.
        if is_archived is not None:
            chat_data["is_archived"] = 1 if is_archived else 0

        # The photo THIS account sees: avatar files are shared across accounts,
        # but a photo set for a contact is visible to its own account only.
        chat_data["avatar_photo_id"] = avatar_photo_id(entity)

        return chat_data

    async def _save_sender(self, sender) -> None:
        """Upsert the sender row unless an identical one was already written.

        Senders repeat heavily within a chat, so an instance-lifetime
        fingerprint memo skips the re-upsert once a byte-identical row is
        stored; any profile change writes again. The fingerprint is recorded
        only after a successful upsert so a failed write retries on the next
        sighting.
        """
        sender_data = self._extract_user_data(sender)
        if not sender_data:
            return
        fingerprint = (
            sender_data["username"],
            sender_data["first_name"],
            sender_data["last_name"],
            sender_data["phone"],
            sender_data["is_bot"],
            sender_data["account_deleted"],
        )
        cache = getattr(self, "_sender_cache", None)
        if cache is None:
            cache = self._sender_cache = {}
        if cache.get(sender_data["id"]) == fingerprint:
            return
        await self.db.upsert_user(sender_data)
        if len(cache) >= SENDER_CACHE_MAX_ENTRIES:
            cache.clear()
        cache[sender_data["id"]] = fingerprint

    def _extract_user_data(self, user) -> dict | None:
        """Extract user data from user entity."""
        if not isinstance(user, User):
            return None

        return {
            "id": user.id,
            "username": user.username,
            "first_name": user.first_name,
            "last_name": user.last_name,
            "phone": user.phone,
            "is_bot": user.bot,
            "account_deleted": account_deleted(user),
        }

    def _get_chat_name(self, entity) -> str:
        """Get a readable name for a chat."""
        if isinstance(entity, User):
            name = entity.first_name or ""
            if entity.last_name:
                name += f" {entity.last_name}"
            if entity.username:
                name += f" (@{entity.username})"
            return name or f"User {entity.id}"
        elif isinstance(entity, (Chat, Channel)):
            return entity.title or f"Chat {entity.id}"
        return f"Unknown {entity.id}"

    async def _backup_forum_topics(self, chat_id: int, entity) -> int:
        """
        Fetch and store forum topics for a forum-enabled chat.

        Uses message metadata to infer topics when GetForumTopicsRequest
        is not available in the current Telethon version.

        Args:
            chat_id: Chat ID (marked format)
            entity: Telegram entity

        Returns:
            Number of topics found
        """
        try:
            # Try using GetForumTopicsRequest via raw API
            # Note: In Telethon 1.42+, this is in messages, not channels
            from telethon.tl.functions.messages import GetForumTopicsRequest

            # Defined before the try so a partial result survives a mid-pagination failure.
            topics_count = 0

            try:
                input_channel = await self.client.get_input_entity(entity)
                # offset_date must be a proper date object, not int 0
                from datetime import datetime as dt

                # Paginate through all topics. Each page is wrapped in
                # call_with_flood_retry so a FloodWait on a large forum doesn't
                # abort the fetch (issue #200). Telethon invokes a request via
                # ``self.client(request)``, so pass self.client as the func and
                # the request object as its sole positional argument.
                seen_count = 0  # every topic the server returned (pre-skip), for pagination
                offset_date = dt(1970, 1, 1)
                offset_id = 0
                offset_topic = 0
                total_count = None
                max_pages = 50  # defensive cap to avoid an unbounded loop
                for _ in range(max_pages):
                    result = await call_with_flood_retry(
                        self.client,
                        GetForumTopicsRequest(
                            peer=input_channel,
                            offset_date=offset_date,
                            offset_id=offset_id,
                            offset_topic=offset_topic,
                            limit=100,
                        ),
                    )

                    if total_count is None:
                        raw_count = getattr(result, "count", 0)
                        total_count = raw_count if isinstance(raw_count, int) else 0

                    page_topics = result.topics
                    if not page_topics:
                        break
                    seen_count += len(page_topics)

                    # Build a message-id → date map for this page so we can
                    # advance offset_date from the last topic's top message.
                    msg_dates = {m.id: m.date for m in getattr(result, "messages", []) if getattr(m, "date", None)}

                    # Resolve custom emoji IDs to unicode emojis for this page
                    emoji_map = {}
                    emoji_ids = [t.icon_emoji_id for t in page_topics if getattr(t, "icon_emoji_id", None)]
                    if emoji_ids:
                        try:
                            from telethon.tl.functions.messages import GetCustomEmojiDocumentsRequest

                            docs = await call_with_flood_retry(
                                self.client, GetCustomEmojiDocumentsRequest(document_id=emoji_ids)
                            )
                            for doc in docs:
                                for attr in getattr(doc, "attributes", None) or ():
                                    if hasattr(attr, "alt") and attr.alt:
                                        emoji_map[doc.id] = attr.alt
                                        break
                            logger.info(f"  → Resolved {len(emoji_map)} topic emojis")
                        except Exception as e:
                            logger.warning(f"  → Could not resolve topic emojis: {e}")

                    for topic in page_topics:
                        # Deleted topics (forumTopicDeleted) only carry an id, no
                        # title — skip them so we don't store empty placeholders.
                        topic_title = getattr(topic, "title", None)
                        if not topic_title:
                            continue
                        emoji_id = getattr(topic, "icon_emoji_id", None)
                        topic_data = {
                            "id": topic.id,
                            "chat_id": chat_id,
                            "title": topic_title,
                            "icon_color": getattr(topic, "icon_color", None),
                            "icon_emoji_id": emoji_id,
                            "icon_emoji": emoji_map.get(emoji_id) if emoji_id else None,
                            "is_closed": 1 if getattr(topic, "closed", False) else 0,
                            "is_pinned": 1 if getattr(topic, "pinned", False) else 0,
                            "is_hidden": 1 if getattr(topic, "hidden", False) else 0,
                            "date": getattr(topic, "date", None),
                        }
                        if self.config.should_skip_topic(chat_id, topic.id):
                            logger.debug("  → Skipping excluded topic")
                            continue
                        await self.db.upsert_forum_topic(topic_data, account_id=self.account_id)
                        topics_count += 1

                    # Advance offsets from the LAST topic of this page. offset_topic is
                    # the load-bearing cursor (always advances monotonically); anchor the
                    # message-based offsets on the last topic that actually has a
                    # top_message, since a trailing forumTopicDeleted carries only an id.
                    last_topic = page_topics[-1]
                    offset_topic = last_topic.id
                    anchor = next((t for t in reversed(page_topics) if getattr(t, "top_message", 0)), last_topic)
                    offset_id = getattr(anchor, "top_message", 0) or 0
                    offset_date = msg_dates.get(offset_id) or getattr(anchor, "date", None) or offset_date

                    # Stop once we've seen every topic the server reported.
                    # seen_count is pre-skip so it matches result.count even when
                    # some topics are excluded or deleted.
                    if total_count and seen_count >= total_count:
                        break

                if total_count and seen_count < total_count:
                    logger.warning(
                        f"  → Forum topic pagination hit the {max_pages}-page cap; "
                        f"fetched {seen_count} of {total_count} topics"
                    )
                logger.info(f"  → Backed up {topics_count} forum topics via API")
                return topics_count

            except Exception as e:
                # If earlier pages already succeeded, keep them rather than falling
                # through to per-topic message inference (which issues many more API
                # calls — bad right after a FloodWait). The end-of-run backstop / next
                # run continues from here.
                if topics_count > 0:
                    logger.warning(
                        f"GetForumTopicsRequest failed mid-pagination ({e.__class__.__name__}); "
                        f"keeping {topics_count} topics fetched so far"
                    )
                    return topics_count
                logger.warning(
                    f"GetForumTopicsRequest failed ({e.__class__.__name__}), falling back to message inference"
                )
                # Fall through to inference method
        except ImportError:
            logger.warning("GetForumTopicsRequest not available in this Telethon version, using message inference")

        # Fallback: Infer topics from message reply_to_top_id values
        # This finds unique topic IDs and uses the topic's first message as metadata
        try:
            from sqlalchemy import distinct, select

            from .db.models import Message as MessageModel

            async with self.db.db_manager.async_session_factory() as session:
                # Get unique reply_to_top_id values for this chat. Scoped to the
                # account: chat ids repeat across accounts, so without the filter
                # another account's topic ids would seed this account's inference.
                stmt = (
                    select(distinct(MessageModel.reply_to_top_id))
                    .where(MessageModel.account_id == self.account_id)
                    .where(MessageModel.chat_id == chat_id)
                    .where(MessageModel.reply_to_top_id.isnot(None))
                )
                result = await session.execute(stmt)
                topic_ids = [row[0] for row in result]

            topics_count = 0
            for topic_id in topic_ids:
                if self.config.should_skip_topic(chat_id, topic_id):
                    logger.debug("  → Skipping excluded topic")
                    continue
                # Try to get the topic's first message for metadata
                try:
                    msgs = await call_with_flood_retry(self.client.get_messages, entity, ids=[topic_id])
                    if msgs and msgs[0]:
                        msg = msgs[0]
                        topic_data = {
                            "id": topic_id,
                            "chat_id": chat_id,
                            "title": msg.text[:100] if msg.text else f"Topic {topic_id}",
                            "date": msg.date,
                        }
                        await self.db.upsert_forum_topic(topic_data, account_id=self.account_id)
                        topics_count += 1
                except Exception as e:
                    logger.debug(f"Could not fetch topic metadata: {e}")

            if topics_count > 0:
                logger.info(f"  → Inferred {topics_count} forum topics from messages")
            return topics_count

        except Exception as e:
            logger.warning(f"  → Failed to infer forum topics: {e.__class__.__name__}")
            return 0

    def _resolve_peer_ids(self, peers, own_id: int | None = None) -> set[int]:
        """Resolve a DialogFilter peer list (InputPeer objects) to marked chat ids.

        ``own_id`` maps ``InputPeerSelf`` (how a pinned Saved Messages chat is
        stored) to the account's own user id, which get_peer_id cannot resolve.
        """
        ids: set[int] = set()
        for peer in peers or []:
            if own_id is not None and isinstance(peer, InputPeerSelf):
                ids.add(own_id)
                continue
            try:
                ids.add(self._get_marked_id(peer))
            except Exception:
                # Some peers might not be resolvable via get_peer_id; fall back to
                # the raw id fields with the standard marked-id conventions.
                if hasattr(peer, "user_id"):
                    ids.add(peer.user_id)
                elif hasattr(peer, "chat_id"):
                    ids.add(-peer.chat_id)
                elif hasattr(peer, "channel_id"):
                    ids.add(-1000000000000 - peer.channel_id)
        return ids

    def _folder_rules_from_filter(self, f, own_id: int | None = None) -> FolderRules:
        """Build resolver rules from a DialogFilter / DialogFilterChatlist.

        Chatlist (shareable) folders carry no flags or exclude_peers; getattr
        defaults keep them as a pure pinned+include allowlist.
        """
        return FolderRules(
            pinned_ids=frozenset(self._resolve_peer_ids(getattr(f, "pinned_peers", []), own_id)),
            include_ids=frozenset(self._resolve_peer_ids(getattr(f, "include_peers", []), own_id)),
            exclude_ids=frozenset(self._resolve_peer_ids(getattr(f, "exclude_peers", []), own_id)),
            contacts=bool(getattr(f, "contacts", False)),
            non_contacts=bool(getattr(f, "non_contacts", False)),
            groups=bool(getattr(f, "groups", False)),
            broadcasts=bool(getattr(f, "broadcasts", False)),
            bots=bool(getattr(f, "bots", False)),
            exclude_muted=bool(getattr(f, "exclude_muted", False)),
            exclude_read=bool(getattr(f, "exclude_read", False)),
            exclude_archived=bool(getattr(f, "exclude_archived", False)),
        )

    async def _get_contact_ids(self) -> set[int]:
        """Fetch the account's contact user ids (for contacts/non_contacts flags).

        Returns an empty set on failure — folders relying on those flags simply
        fall back to their explicit peers rather than aborting the backup.
        """
        try:
            from telethon.tl.functions.contacts import GetContactsRequest

            result = await call_with_flood_retry(self.client, GetContactsRequest(hash=0))
            return {u.id for u in getattr(result, "users", [])}
        except Exception as e:
            logger.warning(f"Could not fetch contacts for folder resolution: {e}")
            return set()

    async def _get_own_id(self) -> int | None:
        """Return the account's own user id (for resolving self/Saved Messages)."""
        try:
            me = await call_with_flood_retry(self.client.get_me)
            return me.id if me is not None else None
        except Exception as e:
            logger.warning(f"Could not resolve own id for folder resolution: {describe_exception(e)}")
            return None

    async def _sync_folder_include_filters(self, own_id: int | None = None) -> None:
        """Refresh the live folder-membership snapshot behind *_INCLUDE_FOLDER_IDS.

        Runs once near the start of every backup_all() cycle, before the dialog
        filtering pass that decides what gets backed up - so a chat someone
        drops into a configured folder in the Telegram app shows up in the
        archive starting the very next scheduled run, no config edit needed.
        No-ops entirely (skips the API call) in whitelist mode, which ignores folder
        ids, and when no *_INCLUDE_FOLDER_IDS var is set, so accounts not using
        this feature see no extra traffic.

        Deliberately independent of _backup_folders(): that method runs near
        the END of backup_all (after the dialog loop, for display/metadata
        persistence only) and only persists membership for chats already
        archived - too late, and too narrow, to drive this run's own filtering
        decisions. The extra GetDialogFiltersRequest call this duplicates is
        the accepted cost of keeping the two features decoupled.
        """
        if self.config.whitelist_mode or not self.config.has_folder_include_filters:
            return
        try:
            from telethon.tl.functions.messages import GetDialogFiltersRequest
            from telethon.tl.types import DialogFilter, DialogFilterChatlist

            # backup_all passes the id it already resolved, so a pinned Saved
            # Messages entry does not depend on a second get_me succeeding.
            if own_id is None:
                own_id = await self._get_own_id()
            result = await call_with_flood_retry(self.client, GetDialogFiltersRequest())
            raw_filters = result.filters if hasattr(result, "filters") else result

            # _resolve_peer_ids (not a bare get_peer_id loop) so a pinned Saved
            # Messages entry (InputPeerSelf) resolves to own_id instead of
            # raising and dropping the whole folder's ids on the exception
            # path below. DialogFilterChatlist (shared/shareable folders) is
            # accepted alongside DialogFilter for the same reason
            # _folder_rules_from_filter/_backup_folders() do -- it carries the
            # same pinned_peers/include_peers fields, just no flags.
            folders = [
                FolderPeers(
                    folder_id=f.id,
                    peer_ids=frozenset(self._resolve_peer_ids((*f.pinned_peers, *f.include_peers), own_id)),
                )
                for f in raw_filters
                if isinstance(f, (DialogFilter, DialogFilterChatlist))
            ]

            self.config.update_folder_resolved_chat_ids(
                global_ids=resolve_include_folder_chat_ids(folders, self.config.global_include_folder_ids),
                private_ids=resolve_include_folder_chat_ids(folders, self.config.private_include_folder_ids),
                group_ids=resolve_include_folder_chat_ids(folders, self.config.groups_include_folder_ids),
                channel_ids=resolve_include_folder_chat_ids(folders, self.config.channels_include_folder_ids),
            )
            configured = (
                set(self.config.global_include_folder_ids)
                | set(self.config.private_include_folder_ids)
                | set(self.config.groups_include_folder_ids)
                | set(self.config.channels_include_folder_ids)
            )
            missing = configured - {folder.folder_id for folder in folders}
            if missing:
                # Count only. The filters stay allow-lists, so a mistyped or deleted
                # folder admits nothing extra; say so instead of letting a chat
                # type go quiet with no explanation.
                logger.warning(
                    f"{len(missing)} configured include folder id(s) are not among this account's Telegram "
                    "folders; no chats are admitted through them"
                )
            logger.debug(f"Resolved {len(folders)} Telegram folder(s) for *_INCLUDE_FOLDER_IDS filtering")
        except Exception as e:
            # Best-effort: the account's shared membership keeps its last successful
            # refresh (none yet means the folder filters admit nothing extra), and a
            # folder-list hiccup never aborts the run.
            logger.warning(
                "Could not refresh folder-based include filters this cycle, keeping the last resolved "
                f"membership: {describe_exception(e)}"
            )

    async def _backup_folders(self) -> int:
        """
        Fetch and store user's Telegram chat folders (dialog filters).

        Resolves each folder's FULL effective membership against the chats we've
        archived — explicit pinned/include peers minus exclude peers, plus the
        category flags (contacts/non_contacts/groups/broadcasts/bots), not only
        include_peers — so folders defined by pins or flags aren't left empty.

        Returns:
            Number of folders backed up
        """
        try:
            from telethon.tl.functions.messages import GetDialogFiltersRequest

            result = await self.client(GetDialogFiltersRequest())

            # result might be a list directly or have a .filters attribute
            filters = result.filters if hasattr(result, "filters") else result

            # The archived-chat snapshot and contacts are fetched at most once per
            # run, lazily, and reused across folders — an account with only the
            # default "All" filter pays for neither.
            resolution_chats: list[FolderChat] | None = None
            contact_ids: set[int] | None = None
            own_id = await self._get_own_id()

            folder_count = 0
            active_folder_ids = []

            for idx, f in enumerate(filters):
                # Skip the default "All" filter
                if not hasattr(f, "id") or not hasattr(f, "title"):
                    continue

                folder_id = f.id
                # Handle title - might be string or TextWithEntities
                title = f.title
                if hasattr(title, "text"):
                    title = title.text
                title = str(title)

                active_folder_ids.append(folder_id)

                folder_data = {
                    "id": folder_id,
                    "title": title,
                    "emoticon": getattr(f, "emoticon", None),
                    "sort_order": idx,
                }
                await self.db.upsert_chat_folder(folder_data, account_id=self.account_id)

                if resolution_chats is None:
                    resolution_chats = [
                        FolderChat(id=r["id"], type=r["type"], is_bot=r["is_bot"], is_archived=r["is_archived"])
                        for r in await self.db.get_chats_for_folder_resolution(account_id=self.account_id)
                    ]

                rules = self._folder_rules_from_filter(f, own_id)
                if (rules.contacts or rules.non_contacts) and contact_ids is None:
                    contact_ids = await self._get_contact_ids()
                    # Saved Messages (self) counts as a contact, matching Telegram.
                    if own_id is not None:
                        contact_ids.add(own_id)

                member_ids = resolve_folder_member_ids(rules, resolution_chats, contact_ids or set())
                # Always sync (even to an empty set) so a folder that lost all its
                # archived chats is emptied rather than keeping stale members.
                await self.db.sync_folder_members(folder_id, list(member_ids), account_id=self.account_id)

                folder_count += 1
                logger.debug(f"  → Folder: {len(member_ids)} chats")

            # Remove folders that no longer exist
            await self.db.cleanup_stale_folders(active_folder_ids, account_id=self.account_id)

            if folder_count > 0:
                logger.info(f"Backed up {folder_count} chat folders")
            return folder_count

        except Exception as e:
            logger.warning(f"Failed to backup chat folders: {safe_detail(e, e)}")
            return 0


def _account_row_resolver(account: AccountConfig):
    """Deferred accounts-row resolution for one configured account.

    The row an account writes under is keyed on the Telegram user id, which
    only a logged-in client can produce — so resolution has to run after
    connect(), not at construction. TelegramBackup/TelegramListener await this
    right after their client is proven authorized and before any capture write.
    """

    async def resolve(client: TelegramClient, db: DatabaseAdapter) -> int:
        me = await client.get_me()
        return await db.ensure_account(telegram_user_id=me.id, env_index=account.index, label=account.label)

    return resolve


async def _execute_backup(backup: TelegramBackup, config: Config) -> None:
    """connect → repair → backup_all → teardown, for one account's backup."""
    try:
        await backup.connect()
        # One-time repair of media files corrupted by the pre-7.11.3 finalize bug (#175).
        from .repair_media_extensions import repair_media_extensions

        await repair_media_extensions(config.media_path, backup.db)
        await backup.backup_all()
    finally:
        await backup.disconnect()
        await backup.db.close()


async def run_backup(config: Config, client: TelegramClient | None = None, *, account_id: int | None = None):
    """
    Run a single backup operation for every configured account, sequentially.

    Args:
        config: Configuration object
        client: Optional existing TelegramClient to use (for shared connection).
               If provided, the backup sweeps ONLY the account that client is
               logged in as — the scheduler calls this once per account with
               each account's own shared client.
        account_id: That client's resolved accounts.id (scheduler path). When
               omitted with a client, the row is resolved from the client's own
               login on connect.
    """
    if client is not None:
        resolver = _account_row_resolver(config.accounts[0]) if account_id is None else None
        backup = await TelegramBackup.create(config, client=client, account_id=account_id, account_resolver=resolver)
        await _execute_backup(backup, config)
        return

    failed = 0
    for account in config.accounts:
        try:
            # Before any archive database work: a refused account changes nothing.
            hold_session_lock_for(account.session_path)
            backup = await TelegramBackup.create(
                config.for_account(account.index), account=account, account_resolver=_account_row_resolver(account)
            )
            await _execute_backup(backup, config)
        except Exception as e:
            # One broken account must not consume the other accounts' sweeps —
            # but with a single account there is nothing to shield, so keep the
            # pre-8.0 behavior of letting the failure propagate to the caller.
            if len(config.accounts) == 1:
                raise
            # Type name only: Telethon exception text can carry the phone (#272).
            failed += 1
            logger.error(f"account {account.index} failed: {type(e).__name__}")
    if failed and failed == len(config.accounts):
        raise RuntimeError(f"all {failed} configured accounts failed to back up")


async def _execute_fill_gaps(backup: TelegramBackup, config: Config, chat_id: int | None) -> dict:
    """connect → _fill_gaps → stats refresh → teardown, for one account."""
    try:
        await backup.connect()
        summary = await backup._fill_gaps(chat_id=chat_id)

        # Refresh cached stats if messages were recovered so the viewer
        # doesn't show stale totals until the next scheduled recalculation
        if summary["total_recovered"] > 0:
            try:
                await backup.db.calculate_and_store_statistics(storage_path=config.backup_path)
                logger.info("Stats recalculated after gap-fill recovery")
            except Exception as e:
                logger.warning(f"Failed to recalculate stats after gap-fill: {e}")

        return summary
    finally:
        await backup.disconnect()
        await backup.db.close()


async def _execute_reclassify(backup: TelegramBackup, chat_id: int | None, dry_run: bool) -> dict:
    """connect -> reclassify -> teardown, for one account."""
    try:
        await backup.connect()
        return await backup.reclassify_round_videos(chat_id=chat_id, dry_run=dry_run)
    finally:
        await backup.disconnect()
        await backup.db.close()


async def run_reclassify_round_videos(config: Config, chat_id: int | None = None, dry_run: bool = False) -> dict:
    """Re-type archived round videos, for every configured account.

    Same account handling as run_backup/run_fill_gaps: each configured account
    resolves its own accounts row after its client is authorized, and with more
    than one account a single failure counts into ``errors`` instead of taking
    the others down with it.
    """
    summaries: list[dict] = []
    failed = 0
    for account in config.accounts:
        try:
            backup = await TelegramBackup.create(
                config.for_account(account.index), account=account, account_resolver=_account_row_resolver(account)
            )
            summaries.append(await _execute_reclassify(backup, chat_id, dry_run))
        except Exception as e:
            # Same continuation rule as run_backup, same type-name-only logging.
            if len(config.accounts) == 1:
                raise
            failed += 1
            logger.error(f"account {account.index} failed: {type(e).__name__}")
    if failed and failed == len(config.accounts):
        raise RuntimeError(f"all {failed} configured accounts failed to reclassify")
    total = {"chats_scanned": 0, "round_videos_found": 0, "rows_retyped": 0, "errors": failed}
    for summary in summaries:
        for key in ("chats_scanned", "round_videos_found", "rows_retyped", "errors"):
            total[key] += summary.get(key, 0)
    return total


async def _execute_backfill_details(backup: TelegramBackup, chat_id: int | None, apply: bool) -> dict:
    """connect -> backfill_details -> teardown, for one account."""
    try:
        await backup.connect()
        return await backup.backfill_details(chat_id=chat_id, apply=apply)
    finally:
        await backup.disconnect()
        await backup.db.close()


def _empty_backfill_summary() -> dict:
    return {
        "kinds": {kind: {"filled": 0, "already_present": 0, "not_served": 0} for kind in PAYLOAD_BACKFILL_TYPES},
        "edits": {"hidden": 0, "shown": 0, "date_changed": 0, "already_filled": 0, "not_served": 0},
        "maps": {"saved": 0, "not_served": 0, "no_point": 0, "deferred": 0, "errors": 0},
        "emoji": {"collected": 0, "saved": 0, "unavailable": 0, "deferred": 0},
        "chats_scanned": 0,
        "chats_unavailable": 0,
        "paths_cleared": 0,
        "paths_kept": 0,
        "vcards_recovered": 0,
        "errors": 0,
        "flood_wait_seconds": 0,
    }


def _add_backfill_summary(total: dict, summary: dict) -> None:
    for kind, counts in summary.get("kinds", {}).items():
        bucket = total["kinds"].setdefault(kind, {"filled": 0, "already_present": 0, "not_served": 0})
        for key, value in counts.items():
            bucket[key] = bucket.get(key, 0) + value
    for key, value in summary.get("edits", {}).items():
        total["edits"][key] = total["edits"].get(key, 0) + value
    for key, value in summary.get("maps", {}).items():
        total["maps"][key] = total["maps"].get(key, 0) + value
    for key, value in summary.get("emoji", {}).items():
        total["emoji"][key] = total["emoji"].get(key, 0) + value
    for key in ("chats_scanned", "chats_unavailable", "paths_cleared", "paths_kept", "vcards_recovered", "errors"):
        total[key] += summary.get(key, 0)
    total["flood_wait_seconds"] = max(total.get("flood_wait_seconds", 0), summary.get("flood_wait_seconds", 0))


async def run_backfill_details(config: Config, chat_id: int | None = None, apply: bool = False) -> dict:
    """Backfill media payloads and edit flags older releases did not keep, for every configured account.

    Same account handling as run_reclassify_round_videos: each account
    resolves its own accounts row, and with more than one account a single
    failure counts into ``errors`` instead of stopping the others.
    """
    total = _empty_backfill_summary()
    failed = 0
    for account in config.accounts:
        try:
            backup = await TelegramBackup.create(
                config.for_account(account.index), account=account, account_resolver=_account_row_resolver(account)
            )
            _add_backfill_summary(total, await _execute_backfill_details(backup, chat_id, apply))
        except Exception as e:
            if len(config.accounts) == 1:
                raise
            failed += 1
            logger.error(f"account {account.index} failed: {type(e).__name__}")
    if failed and failed == len(config.accounts):
        raise RuntimeError(f"all {failed} configured accounts failed to backfill")
    total["errors"] += failed
    return total


async def run_fill_gaps(
    config: Config,
    client: TelegramClient | None = None,
    chat_id: int | None = None,
    *,
    account_id: int | None = None,
) -> dict:
    """
    Run gap-fill to recover missing messages, for every configured account.

    Args:
        config: Configuration object
        client: Optional existing TelegramClient to use (for shared connection).
               If provided, only that client's account is scanned — the
               scheduler calls this once per account.
        chat_id: If provided, scan only this chat. Otherwise scan all chats.
        account_id: That client's resolved accounts.id (scheduler path). When
               omitted with a client, resolved from the client's login.

    Returns:
        Summary dict with gap-fill statistics (summed across accounts when
        more than one is configured; a failed account counts into ``errors``).
    """
    if client is not None:
        resolver = _account_row_resolver(config.accounts[0]) if account_id is None else None
        backup = await TelegramBackup.create(config, client=client, account_id=account_id, account_resolver=resolver)
        return await _execute_fill_gaps(backup, config, chat_id)

    summaries: list[dict] = []
    failed = 0
    for account in config.accounts:
        try:
            backup = await TelegramBackup.create(
                config.for_account(account.index), account=account, account_resolver=_account_row_resolver(account)
            )
            summaries.append(await _execute_fill_gaps(backup, config, chat_id))
        except Exception as e:
            # Same continuation rule as run_backup, same type-name-only logging.
            if len(config.accounts) == 1:
                raise
            failed += 1
            logger.error(f"account {account.index} failed: {type(e).__name__}")
    if failed and failed == len(config.accounts):
        raise RuntimeError(f"all {failed} configured accounts failed to fill gaps")
    if len(config.accounts) == 1:
        return summaries[0]
    total = {
        "chats_scanned": 0,
        "chats_with_gaps": 0,
        "total_gaps": 0,
        "total_recovered": 0,
        "errors": failed,
        "details": [],
    }
    for summary in summaries:
        for key in ("chats_scanned", "chats_with_gaps", "total_gaps", "total_recovered", "errors"):
            total[key] += summary.get(key, 0)
        total["details"].extend(summary.get("details", []))
    return total


def main():
    """Main entry point for CLI."""
    import asyncio

    from .config import Config, setup_logging
    from .migrate_shared_media import migrate_shared_media
    from .session_lock import hold_session_locks_or_exit

    config = Config()
    setup_logging(config)
    hold_session_locks_or_exit(account.session_path for account in config.accounts)
    config.log_summary()

    migrate_shared_media(config.media_path)

    return asyncio.run(run_backup(config))


if __name__ == "__main__":
    # Test backup
    main()
