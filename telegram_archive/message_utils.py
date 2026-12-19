"""Shared message processing utilities used by backup and listener modules."""

import asyncio
import base64
import errno
import hashlib
import json
import logging
import mimetypes
import os
import re
import shutil
import stat
import unicodedata
import uuid
from datetime import UTC, datetime
from typing import Any
from urllib.parse import urlsplit

logger = logging.getLogger(__name__)


def utcnow_naive() -> datetime:
    """Return current UTC time without tzinfo, for naive DB datetime columns."""
    return datetime.now(UTC).replace(tzinfo=None)


def parse_utc_timestamp(value: str) -> datetime:
    """Parse an ISO 8601 timestamp to naive UTC, the form the archive stores.

    Takes a ``T`` or a space before the time, ``Z`` or an offset, or neither,
    in which case the time is already UTC. A bare date is its midnight. An
    offset converts the instant to UTC; it is never dropped. Raises
    ValueError for anything else, an instant that falls outside the years
    1 to 9999 once converted to UTC included.
    """
    parsed = datetime.fromisoformat(value.strip())
    if parsed.tzinfo is not None:
        try:
            parsed = parsed.astimezone(UTC).replace(tzinfo=None)
        except OverflowError:
            raise ValueError(f"timestamp out of range: {value!r}") from None
    return parsed


def account_deleted(entity: object | None) -> bool:
    """Whether Telegram reports this entity as a deleted account (``User.deleted``).

    Compared with ``is True`` so only a real Telethon flag counts: a chat or a
    channel has no such attribute, and a test double's auto-attribute is not True.
    """
    return getattr(entity, "deleted", None) is True


def sender_display_name(sender: object | None) -> str | None:
    """Return a trimmed capture-time display name for a Telegram sender."""
    if sender is None:
        return None

    first_name = getattr(sender, "first_name", None)
    last_name = getattr(sender, "last_name", None)
    name_parts = [value.strip() for value in (first_name, last_name) if isinstance(value, str) and value.strip()]
    if name_parts:
        return " ".join(name_parts)

    for attribute in ("title", "username"):
        value = getattr(sender, attribute, None)
        if isinstance(value, str) and value.strip():
            return value.strip()
    return None


def archived_sender(
    message: object, chat_id: int, sender: object | None, chat: object | None = None
) -> tuple[int | None, str | None]:
    """Return the sender id and capture-time sender name to store for a message.

    Telethon derives ``sender_id`` from ``from_id``. Without a ``from_id`` it
    uses the peer only for a channel post or an incoming private message. A
    group message without a ``from_id`` comes from an anonymous admin, who
    posts as the group (#862), so Telethon leaves ``sender_id`` None there.
    Telegram shows the group itself as the sender, and the archive stores it
    the same way: the group's marked id and its title, from ``chat`` when the
    caller already holds the entity, else from the chat Telethon attached. The
    admin's signature stays in ``raw_data.post_author``. This makes no API
    request.

    The peer type is checked by name, as ``classify_media_type`` does, because the
    viewer image imports this module and installs no telethon.
    """
    sender_id = getattr(message, "sender_id", None)
    if sender_id is not None:
        return sender_id, sender_display_name(sender)
    peer_kind = getattr(message, "peer_id", None).__class__.__name__
    if peer_kind not in ("PeerChannel", "PeerChat"):
        return None, sender_display_name(sender)
    if chat is None:
        chat = getattr(message, "chat", None)
    return chat_id, sender_display_name(sender) or sender_display_name(chat)


def resolve_sender_display_name(
    sender_name: str | None,
    first_name: str | None,
    last_name: str | None,
    username: str | None,
) -> str | None:
    """Resolve a stored message row's sender to a display name.

    Single source of truth for "who sent this row" on the read side, so the
    message list, the media gallery, the export stream and the reply-quote block
    can never drift apart. Precedence matches the viewer's getSenderName: the
    capture-time ``messages.sender_name`` snapshot first (it is what was true
    when the message arrived), then the user's current first/last name, then the
    username. Returns ``None`` when nothing is known — each caller picks its own
    placeholder ("Unknown", the numeric id, or nothing at all).
    """
    for value in (sender_name, f"{first_name or ''} {last_name or ''}", username):
        if isinstance(value, str) and value.strip():
            return value.strip()
    return None


def compute_directory_size(path: str) -> int:
    """Return total on-disk size (bytes) of regular files under `path`.

    Walks the tree without following symlinks, summing each regular file's
    lstat size. Symlinks (used by the dedup _shared store) are not followed,
    so shared blobs are counted exactly once. Missing path or per-entry errors
    are ignored (best-effort, never raises)."""
    if not path or not os.path.isdir(path):
        return 0

    total = 0
    for root, _dirs, files in os.walk(path, followlinks=False):
        for name in files:
            full = os.path.join(root, name)
            try:
                st = os.lstat(full)
            except OSError:
                continue
            if stat.S_ISLNK(st.st_mode):
                continue
            total += st.st_size
    return total


# Characters Windows rejects in filenames beyond the path separators handled via
# basename(): the reserved punctuation set. Control chars (0x00-0x1F) are handled
# alongside; both raise OSError [Errno 22] at file creation on Windows (#280).
_WINDOWS_RESERVED_CHARS = frozenset('<>:"|?*')

# Device names Windows refuses to create as files, with or without an extension
# (``CON.pdf`` fails the same way ``CON`` does). Compared case-insensitively
# against the portion before the first dot. Windows treats the ISO 8859-1
# superscript digits as digits in device names, so COM¹/LPT³ are reserved too.
_WINDOWS_RESERVED_NAMES = frozenset(
    {
        "CON",
        "PRN",
        "AUX",
        "NUL",
        *(f"COM{i}" for i in range(1, 10)),
        *(f"COM{s}" for s in "¹²³"),
        *(f"LPT{i}" for i in range(1, 10)),
        *(f"LPT{s}" for s in "¹²³"),
    }
)


def sanitize_media_filename(name: str) -> str:
    """Strip path components and OS-invalid characters from a media filename.

    Telegram document ``file_name`` attributes are remote-controlled and may
    contain ``/``, ``\\``, or ``..`` segments. Left unchecked these survive into
    ``media.file_name`` and later into on-disk ``os.replace`` targets, allowing a
    write outside the media store (#175 repair pass made this reachable). Collapse
    to a bare basename and neutralise residual traversal/separators.

    Windows additionally rejects control characters (``\\n``, ``\\r``, ...) and
    the ``<>:"|?*`` set with ``OSError [Errno 22]`` at ``.part`` creation, and
    silently strips trailing dots/spaces (so the on-disk name would no longer
    match the recorded one). Sanitize those on every platform so the computed
    name stays deterministic and archives stay portable across OSes (#280).
    """
    name = name.replace("\\", "/")
    name = os.path.basename(name)
    name = "".join("_" if ord(ch) < 32 or ch in _WINDOWS_RESERVED_CHARS else ch for ch in name)
    name = name.rstrip(". ")
    if name in ("", ".", ".."):
        return "_"
    if name.split(".", 1)[0].upper() in _WINDOWS_RESERVED_NAMES:
        return f"_{name}"
    return name


# Reserve for the temp-download suffix ".{pid}.{task_id}.part": pid up to 7 digits,
# id(asyncio.current_task()) up to ~20 digits on 64-bit, plus 3 dots + "part". A fixed,
# generous constant keeps the truncated name DETERMINISTIC (independent of live pid/task id).
_MEDIA_PART_SUFFIX_RESERVE = 40

# Above this, an "extension" is almost certainly not one — treat the whole name as stem.
_MEDIA_MAX_EXT_BYTES = 16


def build_media_filename(file_id: str, original_name: str, name_max_bytes: int) -> str:
    """Build a length-safe media filename ``<file_id>_<original stem, truncated>.<ext>``.

    ``name_max_bytes`` is the usable per-component byte budget of the target filesystem
    (e.g. ~143 on Synology eCryptfs, 255 on ext4). The temp-download suffix is reserved
    internally so the ``.part`` file also fits (see ``download_and_shard_media``). The
    ``file_id`` prefix (uniqueness) is always preserved; only the decorative original-name
    stem is shortened. UTF-8 codepoint-safe (never splits a multibyte character) and
    deterministic (a pure function of its inputs, so retries/dedup recompute the same name).
    """
    safe_name = sanitize_media_filename(original_name)
    stem, ext = os.path.splitext(safe_name)
    if len(ext.encode("utf-8")) > _MEDIA_MAX_EXT_BYTES:
        stem, ext = safe_name, ""

    safe_id = str(file_id).replace("/", "_").replace("\\", "_")
    prefix = f"{safe_id}_"

    budget = name_max_bytes - _MEDIA_PART_SUFFIX_RESERVE - len(prefix.encode("utf-8")) - len(ext.encode("utf-8"))
    if budget <= 0:
        # Pathological tiny budget, only reachable via an absurdly small
        # MEDIA_MAX_FILENAME_BYTES (never at the 143/255 defaults, where budget is
        # comfortably positive). Fall back to a short deterministic hash of the
        # original name, keeping uniqueness (via file_id) and the extension. The
        # tiers check against the raw name_max_bytes: at a sub-reserve budget the
        # temp ``.part`` can't be made to fit anyway (a real file_id alone plus the
        # suffix already overflows), so we return the shortest useful name that fits
        # the component limit rather than uselessly dropping the extension.
        digest = hashlib.sha1(safe_name.encode("utf-8")).hexdigest()[:8]
        fallback = f"{safe_id}_{digest}{ext}"
        if len(fallback.encode("utf-8")) <= name_max_bytes:
            return fallback
        with_ext = f"{safe_id}{ext}"
        if len(with_ext.encode("utf-8")) <= name_max_bytes:
            return with_ext
        return safe_id

    # Truncate the stem to the byte budget without splitting a multibyte codepoint.
    safe_stem = stem.encode("utf-8")[:budget].decode("utf-8", errors="ignore")
    if not ext:
        # With no extension the stem ends the filename, and a truncation cut can
        # leave a trailing dot/space there — invalid on Windows (#280).
        safe_stem = safe_stem.rstrip(". ")
    if not safe_stem:
        digest = hashlib.sha1(safe_name.encode("utf-8")).hexdigest()[:8]
        return f"{safe_id}_{digest}{ext}"
    return f"{safe_id}_{safe_stem}{ext}"


# Per-media-type extension used only when mime_type is missing/unrecognized.
_FALLBACK_MEDIA_EXTENSIONS = {
    "photo": "jpg",
    "video": "mp4",
    "video_note": "mp4",
    "animation": "mp4",
    "voice": "ogg",
    "audio": "mp3",
    "sticker": "webp",
    "document": "bin",
    "webpage": "jpg",
}


def fallback_media_filename(
    telegram_file_id: str | None,
    media_type: str,
    mime_type: str | None,
    message_id: int | str | None = None,
) -> str:
    """Build a filename for media with no usable original name.

    Canonical fallback shared by the backup and listener ingest paths so both
    produce IDENTICAL names for the same media (previously they diverged: one
    used mime-type-derived extensions, the other a hardcoded per-type table with
    a different last-resort shape). The extension is derived from ``mime_type``
    via ``mimetypes.guess_extension`` (correcting the common ``jpe`` -> ``jpg``
    quirk), falling back to a per-``media_type`` default when the MIME type is
    missing or unrecognized. With a Telegram file ID, the name is
    ``<file_id>.<ext>``; without one, ``<message_id>_<media_type>.<ext>`` keeps
    retries deterministic.
    """
    extension = None
    if mime_type:
        guessed = mimetypes.guess_extension(mime_type)
        if guessed:
            extension = guessed.lstrip(".")
            if extension == "jpe":
                extension = "jpg"

    if not extension:
        extension = _FALLBACK_MEDIA_EXTENSIONS.get(media_type, "bin")

    if telegram_file_id:
        safe_id = str(telegram_file_id).replace("/", "_").replace("\\", "_")
        return f"{safe_id}.{extension}"

    safe_message_id = message_id if message_id is not None else "unknown"
    return f"{safe_message_id}_{media_type}.{extension}"


def get_shared_file_path(shared_dir: str, file_name: str, content_hash: str | None) -> str:
    """Build the sharded path for a file in the shared store.

    Uses the first 2 hex characters of the content_hash as a subdirectory
    (256 buckets). Falls back to flat layout when no hash is available.
    """
    file_name = os.path.basename(file_name)
    if content_hash and len(content_hash) >= 2:
        bucket = content_hash[:2]
        return os.path.join(shared_dir, bucket, file_name)
    return os.path.join(shared_dir, file_name)


def resolve_shared_file_path(shared_dir: str, file_name: str, content_hash: str | None) -> str | None:
    """Find an existing file in the shared store, checking sharded then flat.

    Returns the path if found (via lexists, so symlinks count), else None.
    """
    file_name = os.path.basename(file_name)
    # Check sharded location first
    if content_hash and len(content_hash) >= 2:
        sharded = os.path.join(shared_dir, content_hash[:2], file_name)
        if os.path.lexists(sharded):
            return sharded
    else:
        # Hash unknown — scan shard buckets for the file
        try:
            for entry in os.scandir(shared_dir):
                if entry.is_dir() and len(entry.name) == 2:
                    candidate = os.path.join(entry.path, file_name)
                    if os.path.lexists(candidate):
                        return candidate
        except OSError:
            pass
    # Fallback: flat layout (pre-sharding installs)
    flat = os.path.join(shared_dir, file_name)
    if os.path.lexists(flat):
        return flat
    return None


def shared_link_target(path: str, shared_dir: str) -> str | None:
    """The ``_shared`` path a chat-folder symlink names, or None.

    None when ``path`` is not a symlink, or when the name it holds lies outside
    ``shared_dir``. Only the link's own text is read: the target does not have
    to exist. A link into some other store (git-annex keeps its objects under
    ``.git/annex``) is not ours, and None keeps every caller away from it.
    """
    try:
        target = os.readlink(path)
    except OSError:
        return None
    if not os.path.isabs(target):
        target = os.path.join(os.path.dirname(path), target)
    target = os.path.normpath(target)
    try:
        parent = os.path.realpath(os.path.dirname(target))
        root = os.path.realpath(shared_dir)
    except OSError:
        return None
    if parent != root and not parent.startswith(root + os.sep):
        return None
    return os.path.join(parent, os.path.basename(target))


def broken_shared_link_target(path: str, shared_dir: str) -> str | None:
    """The missing ``_shared`` entry behind a broken chat-folder link, or None.

    A link is broken in this sense only when the ``_shared`` entry it names is
    gone. An entry that is present but cannot be followed from here (a
    git-annex pointer whose object is not mounted, #143) is not broken: it is
    trusted and left alone, as it always was.
    """
    target = shared_link_target(path, shared_dir)
    if target is None or os.path.lexists(target):
        return None
    return target


def place_copy(source: str, dest: str) -> None:
    """Make ``dest`` hold the bytes of ``source``, never replacing an entry.

    A hardlink when the filesystem allows one: no space is used and both names
    keep the bytes, so neither can lose them while the other exists. Otherwise
    a copy under a private ``.part`` name, renamed into place. Raises
    FileExistsError when ``dest`` already exists, and OSError when neither way
    works.
    """
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    real = os.path.realpath(source)
    try:
        os.link(real, dest)
        return
    except FileExistsError:
        raise
    except OSError:
        pass  # another device, or a filesystem without hardlinks
    tmp = f"{dest}.{uuid.uuid4().hex}.part"
    try:
        shutil.copy2(real, tmp)
        if os.path.lexists(dest):
            raise FileExistsError(errno.EEXIST, "destination exists")
        os.replace(tmp, dest)
    finally:
        if os.path.lexists(tmp):
            os.remove(tmp)


async def deduplicate_shared_file(
    db: object,
    shared_file_path: str,
    shared_dir: str,
    *,
    account_id: int,
) -> tuple[str, str | None, bool]:
    """Check if newly downloaded content already exists in the shared store.

    Computes a SHA-256 hash, queries the DB for a match, and if found,
    removes the duplicate file and returns the path to the existing one.
    Dedup only reuses blobs the same account references — cross-account
    reuse would couple deletion lifecycles between accounts.

    Returns (resolved_path, content_hash, reused_existing). The third
    element is True when the path points to a pre-existing canonical blob
    that must NOT be moved/deleted by the caller.
    """
    content_hash = await compute_file_hash_async(shared_file_path)
    if not content_hash:
        return shared_file_path, content_hash, False

    existing = await db.find_media_by_content_hash(content_hash, account_id=account_id)
    if not existing or not existing.get("file_name"):
        return shared_file_path, content_hash, False

    existing_hash = existing.get("content_hash", "")
    existing_shared = resolve_shared_file_path(shared_dir, existing["file_name"], existing_hash)
    if not existing_shared:
        return shared_file_path, content_hash, False

    # Path traversal guard: resolved path must stay within shared_dir
    real_shared_dir = os.path.realpath(shared_dir)
    real_existing = os.path.realpath(existing_shared)
    if not (real_existing == real_shared_dir or real_existing.startswith(real_shared_dir + os.sep)):
        return shared_file_path, content_hash, False

    if not os.path.exists(existing_shared) or existing_shared == shared_file_path:
        return shared_file_path, content_hash, False

    # TOCTOU-safe removal: another process may have already cleaned up
    try:
        os.remove(shared_file_path)
    except FileNotFoundError:
        pass

    logger.debug("Content-hash dedup: matched existing file")
    return existing_shared, content_hash, True


_HASH_CACHE_MAX_ENTRIES = 4096
# path -> (mtime, size, sha256). The shared store re-hashes the same canonical
# blob for every new duplicate reference; (mtime, size) validation keeps a hit
# exactly as trustworthy as re-reading the file.
_hash_cache: dict[str, tuple[float, int, str]] = {}


def compute_file_hash_cached(filepath: str) -> str | None:
    """compute_file_hash with an (mtime, size)-validated memo (9t6.6.7).

    A changed file misses (stat differs); a failed hash is never stored, so a
    patched-or-flaky read cannot poison the cache. The bound is a simple
    clear-and-refill — refilling is cheap next to the hashing it avoids.
    """
    try:
        st = os.stat(filepath)
    except OSError:
        return None
    hit = _hash_cache.get(filepath)
    if hit is not None and hit[0] == st.st_mtime and hit[1] == st.st_size:
        return hit[2]
    digest = compute_file_hash(filepath)
    if digest:
        if len(_hash_cache) >= _HASH_CACHE_MAX_ENTRIES:
            _hash_cache.clear()
        _hash_cache[filepath] = (st.st_mtime, st.st_size, digest)
    return digest


async def compute_file_hash_async(filepath: str) -> str | None:
    """The awaitable form every async capture path must use (9t6.5.28/9t6.6.6).

    Whole-file SHA-256 of a large video takes seconds; computed inline it
    stalls the event loop the realtime listener and the Telethon transport
    share. One worker-thread hop, memoized via compute_file_hash_cached.
    """
    return await asyncio.to_thread(compute_file_hash_cached, filepath)


def compute_file_hash(filepath: str, chunk_size: int = 65536) -> str | None:
    """Compute SHA-256 hex digest of a file, following symlinks."""
    try:
        h = hashlib.sha256()
        with open(filepath, "rb") as f:
            for chunk in iter(lambda: f.read(chunk_size), b""):
                h.update(chunk)
        return h.hexdigest()
    except OSError:
        return None


def finalize_atomic_download(actual_path: str | None, temporary_path: str, fallback_path: str) -> str | None:
    """Move a finished download to its intended filename.

    The temp path carries a unique ``.{pid}.{task}.part`` suffix so concurrent
    downloads never collide. Telethon's ``_get_proper_filename`` treats that
    trailing ``.part`` as the file extension and returns the temp path verbatim,
    so the produced file is always one of ``actual_path`` / ``temporary_path``.
    We rename it to the caller-provided ``fallback_path`` (the intended clean
    name, already carrying the correct extension), instead of deriving a name
    from the temp path — stripping only ``.part`` left names like
    ``video.mp4.7.140234567890`` on disk. See issue #175.
    """
    source = actual_path if (actual_path and os.path.exists(actual_path)) else None
    if source is None and os.path.exists(temporary_path):
        source = temporary_path
    if source is None:
        return None

    if source != fallback_path:
        os.replace(source, fallback_path)

    # Clean up a stale temp artifact if Telethon wrote the real file elsewhere.
    if temporary_path not in (fallback_path, source) and os.path.exists(temporary_path):
        try:
            os.remove(temporary_path)
        except OSError:
            pass

    return fallback_path if os.path.exists(fallback_path) else None


class ShortDownloadError(Exception):
    """A download wrote fewer bytes than the size Telegram declared for the file.

    Telethon ends a download at the first answer shorter than its request,
    an empty one included, and never compares the total with the size it was
    given. Telegram Desktop, TDLib and the Android app call such a download
    unfinished, not done. The message carries sizes only, never a path.
    """


class ShortFileMismatchError(Exception):
    """The bytes of a file cut short are not the start of its complete download.

    A cut-short file is replaced only when every byte it holds is also the
    first bytes of the new download, so the replacement loses nothing. When
    they differ the old file stays exactly as it is.
    """


def declared_document_size(message: object) -> int | None:
    """The exact byte count Telegram declares for a message's file, or None.

    ``document.size`` is a document's size, so a download that ends below it
    stopped early. A photo declares a size per rendition, and Telethon
    downloads the largest one (``_get_thumb`` over ``photo.sizes``) with that
    rendition's size, ``max(sizes)`` for a progressive one: the number
    ``_photo_size_bytes`` reads. A photo with ``video_sizes`` is left out,
    since Telethon may fetch the animated version instead. Only a real int
    counts, which keeps test doubles inert.
    """
    payload = downloadable_media_payload(getattr(message, "media", None))
    document = getattr(payload, "document", None)
    size = getattr(document, "size", None)
    if isinstance(size, int) and not isinstance(size, bool) and size > 0:
        return size
    photo = getattr(payload, "photo", None)
    sizes = getattr(photo, "sizes", None)
    if not document and isinstance(sizes, (list, tuple)) and sizes:
        video_sizes = getattr(photo, "video_sizes", None)
        if video_sizes is None or (isinstance(video_sizes, (list, tuple)) and not video_sizes):
            largest = max(_photo_size_bytes(s) for s in sizes)
            if largest > 0:
                return largest
    return None


def check_complete_download(path: str | None, declared: int | None) -> None:
    """Raise ``ShortDownloadError`` when the file at ``path`` is shorter than ``declared``.

    Nothing to check without a declared size or without a file: a download
    that produced no file is handled where its path is collected.
    """
    if not declared or not path:
        return
    try:
        size = os.path.getsize(path)
    except OSError:
        return
    if size < declared:
        raise ShortDownloadError(f"download stopped at {size} of {declared} bytes")


def short_file_behind(path: str, shared_dir: str, declared: int | None) -> str | None:
    """The real file behind ``path`` when it is shorter than ``declared``, else None.

    ``path`` is a chat-folder entry or a ``_shared`` entry. A link counts only
    when it names an entry inside ``_shared`` (``shared_link_target``), and
    that entry must be a plain file: a link out of the archive or a git-annex
    pointer (#143) is not ours and is never judged. A missing file is not
    short; a broken link has its own repair.
    """
    if not declared:
        return None
    real = path
    if os.path.islink(real):
        real = shared_link_target(real, shared_dir)
        if real is None:
            return None
    try:
        if os.path.islink(real) or not os.path.isfile(real):
            return None
        size = os.path.getsize(real)
    except OSError:
        return None
    return real if size < declared else None


def ensure_prefix_of(old_path: str, new_path: str, chunk_size: int = 1024 * 1024) -> None:
    """Raise ``ShortFileMismatchError`` unless ``old_path`` holds the first bytes of ``new_path``.

    The new file must be longer, and every byte of the old one must equal the
    byte at the same offset in the new one. Reads the old file once, in
    chunks; never the rest of the new one.
    """
    old_size = os.path.getsize(old_path)
    if os.path.getsize(new_path) <= old_size:
        raise ShortFileMismatchError("the new download is not longer than the file it replaces")
    with open(old_path, "rb") as old, open(new_path, "rb") as new:
        while True:
            chunk = old.read(chunk_size)
            if not chunk:
                return
            if new.read(len(chunk)) != chunk:
                raise ShortFileMismatchError("the file cut short is not the start of the new download")


def replace_short_file(short_path: str, complete_path: str) -> None:
    """Put the bytes of ``complete_path`` under ``short_path`` in one atomic rename.

    A hardlink when the filesystem allows one, otherwise a copy, made under a
    private ``.part`` name beside ``short_path`` and renamed over it. Every
    link that names ``short_path`` then reads the complete bytes, and no link
    is rewritten. Callers check ``ensure_prefix_of`` first, so no byte the
    archive held is lost.
    """
    tmp = f"{short_path}.{uuid.uuid4().hex}.part"
    try:
        try:
            os.link(os.path.realpath(complete_path), tmp)
        except OSError:
            shutil.copy2(os.path.realpath(complete_path), tmp)
        os.replace(tmp, short_path)
    finally:
        if os.path.lexists(tmp):
            os.remove(tmp)


def kept_beside_name(file_name: str, content_hash: str) -> str:
    """The name a complete download takes beside a cut-short file it does not extend.

    The file name with the first 16 hex digits of the download's hash before
    the extension: never the short file's own name, and the same name for the
    same bytes, so a second download of them finds the first one kept.
    """
    root, ext = os.path.splitext(os.path.basename(file_name))
    return f"{root}.{content_hash[:16]}{ext}"


def keep_beside(complete_path: str, dest: str) -> None:
    """Make ``dest`` hold the bytes of ``complete_path``, keeping an entry already there.

    An entry under that name holds the same bytes (``kept_beside_name``
    carries their hash), so it is kept as it is. The caller removes its own
    ``complete_path``.
    """
    try:
        place_copy(complete_path, dest)
    except FileExistsError:
        pass


def replace_short_file_or_keep_beside(short_path: str, complete_path: str, entry_path: str) -> str | None:
    """Replace a cut-short file with its complete download, or keep the download beside it.

    For a worker thread. When ``short_path`` holds the first bytes of
    ``complete_path`` (``ensure_prefix_of``), it is replaced
    (``replace_short_file``) and the answer is None. When it does not, the
    short file stays exactly as it is and the complete bytes are kept next to
    ``entry_path`` under ``kept_beside_name``; the answer is that path, for
    the row to name. The caller removes its own ``complete_path``.
    """
    try:
        ensure_prefix_of(short_path, complete_path)
    except ShortFileMismatchError:
        digest = compute_file_hash(complete_path)
        if not digest:
            raise
        beside = os.path.join(os.path.dirname(entry_path), kept_beside_name(entry_path, digest))
        keep_beside(complete_path, beside)
        return beside
    replace_short_file(short_path, complete_path)
    return None


async def download_and_shard_media(
    db,
    download_coro,
    shared_dir: str,
    chat_media_dir: str,
    file_name: str,
    file_path: str,
    logger: logging.Logger,
    *,
    account_id: int,
    declared_size: int | None = None,
) -> tuple[str | None, str | None, str | None]:
    """Download media to sharded shared store, create symlink in chat dir.

    Args:
        db: Database adapter (for deduplicate_shared_file)
        download_coro: Async callable that takes a tmp_path and returns actual path
        shared_dir: Path to _shared/ directory
        chat_media_dir: Chat's media directory (for relative symlinks)
        file_name: Media filename
        file_path: Full path where chat-dir symlink should be created
        logger: Logger instance
        account_id: accounts.id whose media rows content-hash dedup may reuse
        declared_size: the byte count Telegram declares for the file
            (``declared_document_size``), or None when it is not known

    Returns:
        (shared_file_path, content_hash, kept_entry), or (None, None, None)
        on failure. ``kept_entry`` is None unless the complete download was
        kept beside a short file it does not extend (below): then it is the
        chat-folder entry that holds it, for the row to name instead of
        ``file_path``.

    With ``declared_size``, an existing entry whose file is shorter is not
    reused: a release from late 2025 stored downloads that stopped early as
    complete. The file is downloaded again, and once the old bytes are proven
    to be the start of the new ones, the short file is replaced in one atomic
    rename, so every link and every row that named it reads the complete
    bytes. A new download shorter than ``declared_size`` raises
    ``ShortDownloadError`` and publishes nothing. When the old bytes are not
    the start of the new ones, the short file and every link to it stay as
    they are, and the complete download is kept under ``kept_beside_name``:
    in ``_shared`` (unless content dedup found it already there) and as a new
    chat-folder entry.
    """
    # Resolve existing file in shared store (sharded or flat fallback)
    shared_file_path = resolve_shared_file_path(shared_dir, file_name, None)

    # A chat link whose _shared entry is gone holds nothing. It is not trusted
    # like a live entry: the bytes are brought back under the name the link
    # already holds, so the link itself is never rewritten.
    missing_target = broken_shared_link_target(file_path, shared_dir)

    # The real file behind an entry that would be reused, when it is shorter
    # than Telegram declares: it is downloaded again and replaced below.
    short_target = None

    if os.path.lexists(file_path) and missing_target is None:
        short_target = short_file_behind(file_path, shared_dir, declared_size)
        if short_target is None:
            # Chat symlink already exists — resolve hash if possible
            content_hash = None
            if shared_file_path and os.path.exists(shared_file_path):
                content_hash = await compute_file_hash_async(shared_file_path)
            return shared_file_path, content_hash, None

    if short_target is None and shared_file_path and (missing_target is None or os.path.isfile(shared_file_path)):
        short_target = short_file_behind(shared_file_path, shared_dir, declared_size)
        if short_target is None:
            # File exists in shared — create symlink. Hash only when target resolves.
            content_hash = await compute_file_hash_async(shared_file_path) if os.path.exists(shared_file_path) else None
            _link_chat_entry(shared_file_path, chat_media_dir, file_path, missing_target, logger)
            return shared_file_path, content_hash, None

    # First time seeing this file — download to a unique .part name and KEEP the
    # blob there until it reaches its final home. It must never be readable under
    # the plain shared name in between: a concurrent ingest of the same document
    # resolves that name, symlinks its chat dir to it, and is left with a
    # permanently dangling link the moment we move the blob into its bucket.
    # ``.part`` is private by construction — resolve_shared_file_path only looks
    # up the plain name and the sharding migration skips ``.part`` entries.
    task_id = id(asyncio.current_task()) if asyncio.current_task() else 0
    tmp_shared_file_path = os.path.join(shared_dir, f"{file_name}.{os.getpid()}.{task_id}.part")
    if os.path.exists(tmp_shared_file_path):
        os.remove(tmp_shared_file_path)

    actual_path = await download_coro(tmp_shared_file_path)
    # Collect whatever Telethon wrote back under the SAME private .part name.
    tmp_shared_file_path = finalize_atomic_download(
        actual_path if isinstance(actual_path, str) else None,
        tmp_shared_file_path,
        tmp_shared_file_path,
    )
    if not tmp_shared_file_path or not os.path.exists(tmp_shared_file_path):
        logger.warning("Media download did not produce a file")
        return None, None, None
    try:
        check_complete_download(tmp_shared_file_path, declared_size)
    except ShortDownloadError:
        os.remove(tmp_shared_file_path)  # a partial download is not archive state
        raise
    logger.debug("Downloaded media to shared")

    # Content-hash dedup: check if identical content already exists
    tmp_shared_file_path, content_hash, reused = await deduplicate_shared_file(
        db, tmp_shared_file_path, shared_dir, account_id=account_id
    )

    if short_target is not None:
        # The old bytes must be the start of the new ones, or nothing is
        # replaced and the old file stays exactly as it is.
        try:
            await asyncio.to_thread(ensure_prefix_of, short_target, tmp_shared_file_path)
        except ShortFileMismatchError:
            if not content_hash:
                if not reused and os.path.exists(tmp_shared_file_path):
                    os.remove(tmp_shared_file_path)
                raise
            # The complete bytes are kept under a name of their own, in
            # _shared and in the chat folder, and the row names them.
            kept_name = kept_beside_name(file_name, content_hash)
            if reused:
                kept_shared = tmp_shared_file_path
            else:
                kept_shared = get_shared_file_path(shared_dir, kept_name, content_hash)
                try:
                    await asyncio.to_thread(keep_beside, tmp_shared_file_path, kept_shared)
                finally:
                    if os.path.exists(tmp_shared_file_path):
                        os.remove(tmp_shared_file_path)  # the private .part name
            kept_entry = os.path.join(chat_media_dir, kept_name)
            _link_chat_entry(kept_shared, chat_media_dir, kept_entry, None, logger)
            logger.warning("Kept a new download beside a cut-short media file whose bytes differ from it")
            return kept_shared, content_hash, kept_entry
        except BaseException:
            if not reused and os.path.exists(tmp_shared_file_path):
                os.remove(tmp_shared_file_path)
            raise

    # Publish the blob if we own it (not reused): ONE rename from the private
    # .part name straight to its final path, under the clean ``file_name``. With
    # no hash there is no bucket, so that final path is the flat one — still
    # final, nothing moves it afterwards.
    if not reused:
        final_shared = get_shared_file_path(shared_dir, file_name, content_hash)
        os.makedirs(os.path.dirname(final_shared), exist_ok=True)
        if tmp_shared_file_path != final_shared:
            os.replace(tmp_shared_file_path, final_shared)
        shared_file_path = final_shared
    else:
        shared_file_path = tmp_shared_file_path

    if short_target is not None and os.path.realpath(short_target) != os.path.realpath(shared_file_path):
        await asyncio.to_thread(replace_short_file, short_target, shared_file_path)
        logger.info("Replaced a media file whose earlier download had stopped early")

    _link_chat_entry(shared_file_path, chat_media_dir, file_path, missing_target, logger)
    return shared_file_path, content_hash, None


def _link_chat_entry(
    shared_file_path: str,
    chat_media_dir: str,
    file_path: str,
    missing_target: str | None,
    logger: logging.Logger,
) -> None:
    """Point the chat-folder entry at a published ``_shared`` blob.

    With ``missing_target`` set, the chat entry is a link whose ``_shared``
    entry is gone: the blob is placed under that name and the link is left as
    it is. Otherwise a relative symlink is created; an entry another task
    created first is kept.

    The blob is never moved out of ``_shared``. It is published under its final
    name before this runs, so another chat may already link to it; moving it
    into this chat's folder when a symlink cannot be made (2026-03 era code did
    exactly that) left every other link to it pointing at nothing. Without
    symlinks the chat folder gets a copy.
    """
    if missing_target is not None:
        if os.path.realpath(missing_target) != os.path.realpath(shared_file_path):
            try:
                place_copy(shared_file_path, missing_target)
            except FileExistsError:
                pass  # another task restored it first
        logger.debug("Restored the shared file behind a broken media link")
        return
    try:
        rel_path = os.path.relpath(shared_file_path, chat_media_dir)
        try:
            os.symlink(rel_path, file_path)
        except FileExistsError:
            # Another concurrent task already created this entry — benign
            pass
        logger.debug("Created symlink for deduplicated media")
    except OSError as e:
        # Type only: OSError embeds the offending path, and media paths
        # carry the chat-id folder.
        logger.warning(f"Symlink not supported, using direct path: {type(e).__name__}")
        shutil.copy2(shared_file_path, file_path)


def _photo_size_bytes(size: object) -> int:
    """Byte count of a Telethon ``PhotoSize`` variant, 0 when it carries none.

    ``PhotoSize`` exposes a scalar ``size``; ``PhotoSizeProgressive`` exposes NO
    ``size`` at all, only ``sizes`` — the list of progressive byte offsets whose
    last/largest entry is the full rendition. Scoring the progressive variant as 0
    made it lose every comparison, so the largest rendition (the one Telegram
    actually delivers for big photos) was never selected and its ``w``/``h`` were
    read off a smaller thumbnail instead.
    """
    value = getattr(size, "size", None)
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    progressive = getattr(size, "sizes", None)
    if isinstance(progressive, (list, tuple)):
        candidates = [v for v in progressive if isinstance(v, int) and not isinstance(v, bool)]
        if candidates:
            return max(candidates)
    return 0


def classify_media_type(media: object) -> str | None:
    """The archive's name for a Telegram media object, or None when there is
    nothing to record.

    THE single classifier, for the same reason ``extract_media_attributes``
    below is the single extractor: the scheduled sweep and the realtime
    listener each carried their own byte-identical copy of this ladder, and a
    copy only one of them updates is how a message ends up classified
    differently depending on which lane captured it. Round videos were exactly
    that -- the Telegram Desktop importer has always written ``video_note`` and
    neither capture lane ever did, because neither ladder looked at
    ``round_message``.

    Dispatch is on the type NAME, not isinstance, which is what lets this live
    in a module the viewer image imports: that image installs no telethon (see
    Dockerfile.viewer and the viewer-runtime group), so a module-level
    ``from telethon.tl.types import ...`` here would break it. The two forms are
    equivalent for these types -- none of them has a subclass, and
    MessageMediaGeoLive is a sibling of MessageMediaGeo rather than a subclass,
    so it still falls through to classify_extended_media as "geo_live".
    """
    # ``__class__``, not ``type()``: that is the attribute isinstance consults, so
    # this keeps the exact semantics of the isinstance ladder it replaces --
    # including for the spec'd mocks the tests classify.
    kind = media.__class__.__name__
    if kind == "MessageMediaPhoto":
        return "photo"
    if kind == "MessageMediaDocument":
        # DocumentEmpty is truthy but carries no .attributes at all. Its reference
        # is unusable, so treat it exactly like a missing document rather than
        # classifying it as a real one and sending it down the download path.
        document = getattr(media, "document", None)
        if not document:
            return None  # document reference unavailable (e.g., forwarded from private channel)
        attributes = getattr(document, "attributes", None)
        if attributes is None:
            return None
        # A sticker is decided by DocumentAttributeSticker wherever it sits, the
        # way every official client decides it. Telegram sends a video sticker as
        # [Video, Filename('sticker.webm'), Sticker], so a first-match ladder
        # filed it as a video. The name is matched exactly: the old substring
        # test also caught DocumentAttributeHasStickers, which marks a video,
        # GIF or picture with stickers drawn on it, not a sticker.
        if any(type(attr).__name__ == "DocumentAttributeSticker" for attr in attributes):
            return "sticker"
        is_animated = False
        for attr in attributes:
            attr_type = type(attr).__name__
            if "Animated" in attr_type:
                is_animated = True
            if "Video" in attr_type:
                # A round message is the circular "video note" every official
                # client renders as a circle. It is a Video attribute like any
                # other, distinguished only by this flag -- the same shape as the
                # voice/audio split one branch below.
                # ``is True``, not truthiness: Telethon's parser sets a real bool
                # (``_round_message = bool(flags & 1)``), while a bare MagicMock
                # answers truthy to every getattr -- so a test fixture that never
                # mentions the flag would silently become a round video. Same
                # reasoning, and the same wording, as the strict check at
                # telegram_backup.py's config gate.
                if getattr(attr, "round_message", False) is True:
                    return "video_note"
                # If animated, it's a GIF
                return "animation" if is_animated else "video"
            elif "Audio" in attr_type:
                # Voice notes have .voice=True on DocumentAttributeAudio
                if getattr(attr, "voice", False):
                    return "voice"
                return "audio"
        # If animated but no video attribute, still an animation
        if is_animated:
            return "animation"
        return "document"
    if kind == "MessageMediaContact":
        return "contact"
    if kind == "MessageMediaGeo":
        return "geo"
    if kind == "MessageMediaPoll":
        return "poll"
    # The nine kinds this ladder used to flatten to None (venue, dice,
    # invoice, story, giveaways, live location, game, unsupported):
    # metadata-only types with a typed viewer chip, never downloaded.
    if kind == "MessageMediaWebPage":
        webpage = getattr(media, "webpage", None)
        if type(webpage).__name__ == "WebPage" and (
            getattr(webpage, "photo", None) is not None or getattr(webpage, "document", None) is not None
        ):
            return "webpage"
        return None  # card-only preview (raw_data.webpage): nothing to download
    return classify_extended_media(media)


def extract_media_attributes(media: object) -> dict[str, Any]:
    """Extract size/mime/dimension/duration metadata from a Telegram media object.

    THE single extractor for these five columns: both the scheduled sweep
    (``TelegramBackup._process_media``) and the realtime listener call it, so a
    sweep that re-upserts a message the listener already stored writes back the
    SAME values instead of nulling them (#263). Two divergent copies of this logic
    are what produced the bug: live-captured voice notes rendered without their
    duration while the same note captured by the sweep showed it.

    THE RETURNED KEY SET IS A CONTRACT: exactly ``file_size``, ``mime_type``,
    ``width``, ``height``, ``duration`` — every key always present, value ``None``
    when unknown. Both callers spread it into a ``media`` row and then OVERRIDE
    ``file_size`` with the on-disk byte count (the sweep re-assigns it after the
    spread, the listener mutates the dict before spreading); the other four are
    taken as returned. Adding or renaming a key here silently changes what those
    rows write, so ``TestExtractMediaAttributes`` pins the key set — extend both
    callers and that test together. ``file_size`` is Telegram's DECLARED size and
    is the value that survives only when no file was written.

    ``mime_type`` is read off ``media.document`` (the ``MessageMediaDocument``
    wrapper itself has no ``mime_type``; the sweep's old ``getattr(media, ...)``
    read therefore always yielded ``None``). Photo dimensions and ``file_size``
    come from the largest ``PhotoSize`` (the ``Photo`` object itself carries no
    ``w``/``h``), sized via ``_photo_size_bytes`` so progressive renditions count.

    ``duration`` is coerced to ``int``: Telethon reports video durations as a
    float while the ``media.duration`` column is INTEGER. Rounding (not
    truncation) is used because that is what PostgreSQL's implicit float->int
    assignment cast did to the raw floats the sweep has always passed, so newly
    written rows stay consistent with the historical ones.
    """
    attributes: dict[str, Any] = {
        "file_size": None,
        "mime_type": None,
        "width": None,
        "height": None,
        "duration": None,
    }

    document = getattr(media, "document", None)
    photo = getattr(media, "photo", None)

    if document is not None:
        attributes["file_size"] = getattr(document, "size", None)
        attributes["mime_type"] = getattr(document, "mime_type", None)
        for attr in getattr(document, "attributes", None) or ():
            if hasattr(attr, "w") and hasattr(attr, "h"):
                attributes["width"] = attr.w
                attributes["height"] = attr.h
            if hasattr(attr, "duration"):
                attributes["duration"] = attr.duration
    elif photo is not None:
        sizes = getattr(photo, "sizes", None) or ()
        largest = max(sizes, key=_photo_size_bytes, default=None)
        if largest is not None:
            attributes["file_size"] = _photo_size_bytes(largest) or None
            attributes["width"] = getattr(largest, "w", None)
            attributes["height"] = getattr(largest, "h", None)

    duration = attributes["duration"]
    if isinstance(duration, float):
        attributes["duration"] = round(duration)

    return attributes


# Storage-name prefixes added by the ingest paths, stripped back off for display
# and for the download filename. ``<file_id>_`` comes from ``build_media_filename``
# (Telegram download) and ``import_<chat>_<msg>_`` from the Telegram Desktop
# importer's media id. Anchored and applied at most once, so only the FIRST
# component can ever be lost: ``77_2026_report.pdf`` -> ``2026_report.pdf``.
# ``[0-9]`` rather than ``\d``: Python's ``\d`` also matches non-ASCII decimal
# digits, which the viewer's ``/^[0-9]+_/`` does not — and this function exists to
# produce exactly the name the viewer shows.
_MEDIA_STORAGE_PREFIX_RE = re.compile(r"^(?:import_-?[0-9]+_[0-9]+_|[0-9]+_)")


def media_display_filename(stored_name: str) -> str:
    """Turn a stored media basename back into the name the user recognises.

    Media is stored under a uniqueness-prefixed name (``<file_id>_holiday.jpg``),
    which is what ``Media.file_name`` holds too — it is the basename of
    ``Media.file_path``, not the original document name. The viewer already hides
    the prefix (``getMediaDisplayName`` in index.html); this is the server-side
    twin so a forced download saves ``holiday.jpg`` rather than the storage name.

    Takes only the basename, because the only caller (``serve_media``) only has a
    URL path — it never holds ``Media.id``. That is why the pattern carries an
    explicit ``import_<chat>_<msg>_`` alternation: the viewer strips that prefix
    using the media id it already has, and without the alternation an imported
    file would save as ``import_-1001_5_report.pdf`` while the gallery labels it
    ``report.pdf``. Every prefix any ingest path actually writes is covered —
    ``build_media_filename`` emits ``<file_id>_`` and the importer emits
    ``import_<chat>_<msg>_``.

    At most one prefix is removed, so ``77_2026_report.pdf`` keeps the second one
    and yields ``2026_report.pdf``. A name whose ORIGINAL first component is
    digits (``2026_report.pdf``) is indistinguishable from a prefixed one and does
    lose it (-> ``report.pdf``); the viewer's unconditional
    ``name.replace(/^[0-9]+_/, '')`` does the same, and matching the visible label
    is the point of this function. Returns ``stored_name`` unchanged when nothing
    matches or stripping would leave an empty name.
    """
    name = _MEDIA_STORAGE_PREFIX_RE.sub("", stored_name, count=1)
    return name or stored_name


def extract_webpage_preview(media: object) -> dict | None:
    """The capture-time web preview of a message, or None (link previews, mf7).

    Telegram attaches at most one webpage per message (``MessageMediaWebPage``).
    Only a full ``WebPage`` carries preview fields — ``WebPageEmpty`` (no
    preview or dead link), ``WebPagePending`` (still resolving at send time)
    and ``WebPageNotModified`` never do. The fields are whatever Telegram had
    resolved when the message was archived, which is the point: the card keeps
    meaning what it meant then, even after the link dies. Type-name checks
    (not isinstance) follow the attribute-classification precedent in the
    media type detectors and keep the helper trivially testable with stubs.
    """
    if type(media).__name__ != "MessageMediaWebPage":
        return None
    webpage = getattr(media, "webpage", None)
    if webpage is None or type(webpage).__name__ != "WebPage":
        return None
    preview: dict[str, str] = {}
    for field in ("url", "display_url", "site_name", "title", "description"):
        value = getattr(webpage, field, None)
        if isinstance(value, str) and value:
            preview[field] = value
    return preview or None


def extract_poll_results(results: object) -> dict | None:
    """A poll's results as ``raw_data["poll"]["results"]`` holds them, or None.

    ``results`` is the ``PollResults`` Telegram sends beside a poll, and alone
    in an ``UpdateMessagePoll``. Each option's vote count comes with its
    option bytes in base64. Telegram leaves the per-option counts out while
    the account has not voted, and the list is then empty; ``total_voters``
    is None when Telegram did not send it. None on a payload that does not
    parse, so a broken one never stands for "no votes".
    """
    if results is None:
        return None
    try:
        results_list = []
        if results.results:
            for r in results.results:
                results_list.append(
                    {
                        "option": base64.b64encode(r.option).decode("ascii"),
                        "voters": r.voters,
                        "correct": r.correct,
                    }
                )
        return {"total_voters": results.total_voters, "results": results_list}
    except Exception as e:
        logger.warning(f"Error parsing poll results: {type(e).__name__}")
        return None


def extract_poll_state(poll: object, results: object) -> dict:
    """A poll as ``raw_data["poll"]`` holds it: the question, answers, flags and results.

    The backup and the listener store this shape when they first capture a
    poll (``_poll_payload``, through ``extract_media_payload``), and
    ``message_snapshots`` keeps later states in it. ``poll`` may be
    None (an ``UpdateMessagePoll`` can carry the results alone): only
    ``results`` is filled then.
    """
    results_data = extract_poll_results(results)
    if poll is None:
        return {"results": results_data}
    return {
        "id": getattr(poll, "id", None),
        "question": _text_with_entities_to_string(getattr(poll, "question", "")),
        "answers": [
            {
                "text": _text_with_entities_to_string(getattr(a, "text", "")),
                "option": base64.b64encode(a.option).decode("ascii"),
            }
            for a in poll.answers
        ],
        "closed": poll.closed,
        "public_voters": poll.public_voters,
        "multiple_choice": poll.multiple_choice,
        "quiz": poll.quiz,
        "results": results_data,
    }


def extract_media_poll(media: object) -> dict | None:
    """The poll of a ``MessageMediaPoll`` in ``raw_data["poll"]`` shape, or None for any other media."""
    if media.__class__.__name__ != "MessageMediaPoll":
        return None
    return extract_poll_state(getattr(media, "poll", None), getattr(media, "results", None))


# Every host YouTube serves watch pages from. Matched as whole labels (exact
# host, or a subdomain of one) so ``youtube.com.example.net`` and
# ``notyoutube.com`` are NOT YouTube — a plain substring test would call both.
_YOUTUBE_HOSTS = (
    "youtube.com",
    "youtu.be",
    "youtube-nocookie.com",
    "youtubekids.com",
)


def is_youtube_url(url: object) -> bool:
    """True when ``url`` points at YouTube.

    Telegram resolves ``WebPage.url`` to an absolute URL, but the archive also
    stores the scheme-less ``display_url``, so a value with no scheme is
    re-parsed as a network path rather than silently read as a bare path
    (``urlsplit("youtube.com/watch")`` yields no hostname at all).
    """
    if not isinstance(url, str) or not url:
        return False
    try:
        host = urlsplit(url).hostname
        if host is None:
            host = urlsplit("//" + url).hostname
    except ValueError:
        return False  # malformed IPv6 literal etc.
    if not host:
        return False
    host = host.rstrip(".").lower()
    return any(host == candidate or host.endswith("." + candidate) for candidate in _YOUTUBE_HOSTS)


def is_youtube_preview_video(media: object) -> bool:
    """True when ``media`` is a YouTube link preview carrying a VIDEO FILE.

    Telegram attaches the playable file to its own link preview, so a posted
    YouTube link archives like any other document — tens of megabytes per link,
    duplicating bytes that still live at the URL (#440). There is no downloader
    in this project; declining the attachment is the whole mechanism.

    ``.document`` is the discriminator, and it is exact: a ``WebPage`` carries
    either a ``.photo`` (the card thumbnail, tens of KB) or a ``.document`` (the
    file), never both. Only the document side is gated, so the card keeps its
    picture. Its database twin is ``media.mime_type IS NOT NULL``, which is
    non-NULL exactly for document-backed rows because ``extract_media_attributes``
    reads mime_type off ``.document`` — ``_cleanup_youtube_videos`` selects on
    that, and the two must stay the same predicate.
    """
    if type(media).__name__ != "MessageMediaWebPage":
        return False
    webpage = getattr(media, "webpage", None)
    if type(webpage).__name__ != "WebPage":
        return False
    if not getattr(webpage, "document", None):
        return False
    return is_youtube_url(getattr(webpage, "url", None))


def describe_exception(exc: BaseException) -> str:
    """Exception detail that cannot smuggle a filesystem path into the logs.

    ``OSError`` and its subclasses stringify with the offending filename —
    ``[Errno 66] Directory not empty: '/data/media/-1001234'`` — and a media
    path carries the chat-id folder, so for those only the type is safe. That is
    how a leak survived the #274 sweep: the message had stopped naming the id
    while the exception text still carried it.

    Everything else keeps its message, because that is where the diagnostic
    value lives: a Telethon ``FloodWaitError``'s wait, an RPC error's reason.
    Blanket-stripping every ``{e}`` would buy no privacy and cost real
    debuggability.
    """
    # OSError is the obvious case, but not the only one: subprocess's
    # TimeoutExpired and CalledProcessError expose `cmd`, and their str()
    # includes the full argv — the ffmpeg command with the media path in it.
    # Neither is an OSError, so a type check alone let that through.
    if isinstance(exc, OSError) or any(getattr(exc, attr, None) for attr in ("filename", "filename2", "cmd")):
        return type(exc).__name__
    return f"{type(exc).__name__}: {exc}"


# The only route a chat title takes to a log line (#439), with chat_id_for_log
# below for the id: both behind LOG_CHAT_TITLES, both exempted by name in the PII
# guard, callable from any log line where knowing the chat helps the operator.
# Their NAMES are what make that possible: the guard's matcher pairs a subject
# with a field, so "chat_title_for_log" is itself a violation and the exemption
# for it has to be written down where a reviewer sees it. A blandly named helper
# would need no exemption at all, which is the laundering hole the guard's own
# docstring warns about.
#
# Categories replaced rather than deleted, so tampering reads as tampering:
#   Cc  control characters - the newline that forges a whole second log record
#       under "%(asctime)s - %(name)s - %(levelname)s - %(message)s", the CR that
#       overwrites the rendered prefix, the ESC that starts an ANSI/OSC sequence
#   Cf  format characters - RLO/LRO and the isolates that reverse what is read,
#       zero-width joiners that hide a word break, the BOM
#   Cs  surrogates - a lone one raises UnicodeEncodeError inside the handler and
#       the whole record is dropped, so the title deletes its own evidence
#   Zl/Zp line and paragraph separators - another way to end a line
# Co (private use) and Cn (unassigned) are deliberately kept: neither can end a
# line or drive a terminal, and stripping them would mangle ordinary titles.
_LOG_TITLE_UNSAFE_CATEGORIES = frozenset({"Cc", "Cf", "Cs", "Zl", "Zp"})
_LOG_TITLE_MAX_CHARS = 64


def chat_title_for_log(entity, config) -> str:
    """The chat's title as a log suffix, or "" unless the operator opted in.

    Returns "" — today's exact line — unless ``LOG_CHAT_TITLES`` is literally
    True. A private chat is named by KIND, never by the person: a telethon
    ``User`` has no title, and the only stand-ins (first/last name, username,
    phone) are the very attributes #272 removed from the logs.

    Quoting is the delimiter, so the marker forms are deliberately unquoted:
    ``: private chat`` is a kind, ``: "private chat"`` is a channel that chose
    that title, and the two cannot be confused.
    """
    if getattr(config, "log_chat_titles", False) is not True:
        return ""
    # __class__, not type(): that is the attribute isinstance consults, and it is
    # what a spec'd test double answers for. Same reasoning as service_action_type.
    if entity.__class__.__name__ == "User":
        return ": private chat"
    title = getattr(entity, "title", None)
    if not isinstance(title, str):
        return ": untitled chat"
    cleaned = unicodedata.normalize("NFC", title).replace('"', "'")
    cleaned = "".join(" " if unicodedata.category(c) in _LOG_TITLE_UNSAFE_CATEGORIES else c for c in cleaned)
    cleaned = " ".join(cleaned.split())
    if not cleaned:
        return ": untitled chat"
    if len(cleaned) > _LOG_TITLE_MAX_CHARS:
        cleaned = cleaned[: _LOG_TITLE_MAX_CHARS - 1].rstrip() + "…"
    return f': "{cleaned}"'


def chat_id_for_log(chat_id, config) -> str:
    """The chat's id as a log suffix, `` (id -1001234567890)``, or "" unless the operator opted in.

    The sibling of ``chat_title_for_log``, behind the same ``LOG_CHAT_TITLES``
    gate. Pass the id the way the archive stores it and the viewer shows it
    (``-100…`` for a channel). Anything but a plain int gives "", so a title
    cannot be routed through here.
    """
    if getattr(config, "log_chat_titles", False) is not True:
        return ""
    if not isinstance(chat_id, int) or isinstance(chat_id, bool):
        return ""
    return f" (id {chat_id})"


def extract_topic_id(message: object) -> int | None:
    """Extract forum topic ID from a Telegram message's reply_to metadata.

    Forum messages carry the topic ID in reply_to.reply_to_top_id.
    When that field is absent (e.g. topic-creating service messages),
    reply_to.reply_to_msg_id is used as a fallback.

    Returns None for non-forum messages or messages without reply_to.

    A topic-creation service message carries NO reply_to either, but it is
    not General: in Telegram forums a topic's id IS the id of its creation
    service message, so it identifies itself. Without this, excluding General
    (which is caught via the None bucket) would also drop every topic's
    creation record.
    """
    action = getattr(message, "action", None)
    if action is not None and type(action).__name__ == "MessageActionTopicCreate":
        return message.id
    if not message.reply_to or not getattr(message.reply_to, "forum_topic", False):
        return None
    topic_id = getattr(message.reply_to, "reply_to_top_id", None)
    if topic_id is None:
        topic_id = getattr(message.reply_to, "reply_to_msg_id", None)
    return topic_id


def service_action_type(action: object) -> str:
    """Normalize a Telethon ``MessageAction`` class name to a snake_case tag.

    THE shared ``raw_data.action_type`` vocabulary: since the #222 fix, both the
    backup backfill path AND the live listener's chat-action handler label
    service messages with these tags (the listener's old curated set —
    ``title_changed``, ``user_joined``, ... — was retired and its historical
    rows deleted by migration 019; nothing may ever emit those names again).

    Examples: ``MessageActionTopicCreate`` -> ``"topic_create"``,
    ``MessageActionTopicEdit`` -> ``"topic_edit"``,
    ``MessageActionChatEditTitle`` -> ``"chat_edit_title"``.

    Note: consecutive capitals (acronyms) are split letter-by-letter, e.g.
    ``MessageActionSetMessagesTTL`` -> ``"set_messages_t_t_l"``. None of the
    title-bearing actions we care about are affected; the tag is only a stable,
    deterministic identifier and is not parsed back, so this is cosmetic.
    """
    name = type(action).__name__.removeprefix("MessageAction")
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


def service_message_text(
    action: object,
    *,
    actor_name: str | None = None,
    affected_left: bool = False,
    affected_joined_self: bool = False,
) -> str | None:
    """Build human-readable text for a Telegram service ``MessageAction``.

    Shared by the real-time listener (``on_chat_action``) and the scheduled
    backup sweep (``_process_message``) so both render identical wording for the
    same service event. Keyed purely on the ``MessageAction`` subclass name; the
    ``raw_data.action_type`` tag (``service_action_type``) stays the storage
    identifier while this is the display string the viewer shows.

    Args:
        action: A Telethon ``MessageAction`` instance (``message.action`` or
            ``event.action_message.action``).
        actor_name: Display name of the SUBJECT of the sentence — for
            ``ChatAddUser``/``ChatDeleteUser`` that is the AFFECTED user
            (added/removed), not the admin who performed the action; for every
            other action the actor and subject coincide. Falsy values render as
            "Someone", matching the historical listener wording.
        affected_left: ``MessageActionChatDeleteUser`` only — ``True`` when the
            affected user removed themselves (left), ``False`` when a different
            user removed them.
        affected_joined_self: ``MessageActionChatAddUser`` only — ``True`` when
            the user added themselves (joined via the public username), which
            reads "joined the group" rather than "was added".

    Returns:
        The rendered text, or ``None`` for actions with no curated wording; the
        caller stores ``""`` for those, exactly as the sweep does today.
    """
    name = type(action).__name__
    who = actor_name or "Someone"
    title = getattr(action, "title", None)
    if title is not None and not isinstance(title, str):
        # Defensive: a title may arrive as TextWithEntities rather than a plain
        # str; fall back to its .text so the wording never breaks on drift.
        title = getattr(title, "text", None) or str(title)

    if name == "MessageActionChatJoinedByLink":
        return f"{who} joined the group via invite link"
    if name == "MessageActionChatJoinedByRequest":
        return f"{who} joined the group"
    if name == "MessageActionChatAddUser":
        if affected_joined_self:
            return f"{who} joined the group"
        return f"{who} was added to the group"
    if name == "MessageActionChatDeleteUser":
        if affected_left:
            return f"{who} left the group"
        return f"{who} was removed from the group"
    if name == "MessageActionChatEditTitle":
        return f'{who} changed the group name to "{title}"'
    if name == "MessageActionChatEditPhoto":
        return f"{who} changed the group photo"
    if name == "MessageActionChatDeletePhoto":
        return f"{who} removed the group photo"
    if name == "MessageActionChatCreate":
        return f'{who} created the group "{title}"'
    if name == "MessageActionChannelCreate":
        return f'{who} created the channel "{title}"'
    return None


def normalize_reaction_emoji(reaction: object) -> str | None:
    """Normalize a Telethon ``Reaction`` variant to a stable storage string.

    - ``ReactionEmoji`` -> its ``emoticon`` (e.g. ``"👍"``)
    - ``ReactionCustomEmoji`` -> ``f"custom_{document_id}"`` (the backup fetches
      the emoji's file by that id, ``custom_emoji.fetch_custom_emoji``)
    - ``ReactionPaid`` (Telegram Stars) -> ``"paid"`` sentinel (no per-instance emoji)
    - ``ReactionEmpty`` / unknown -> ``None`` (ignored by the caller)

    Defensive by design: Telethon is archived (Feb 2026), so this tolerates
    attribute/shape drift rather than assuming exact constructors.
    """
    if reaction is None:
        return None
    emoticon = getattr(reaction, "emoticon", None)
    if emoticon:
        return emoticon
    document_id = getattr(reaction, "document_id", None)
    if document_id is not None:
        return f"custom_{document_id}"
    cls = type(reaction).__name__
    if "Paid" in cls:
        return "paid"
    if "Empty" in cls:
        return None
    return None


def extract_reactions(message_reactions: object) -> list[dict[str, object]] | None:
    """Extract the per-emoji aggregate from a Telethon ``MessageReactions``.

    Accepts ``message.reactions`` (scheduled backup) or an
    ``UpdateMessageReactions.reactions`` (live listener) — both are the same
    ``MessageReactions`` object carrying the FULL current snapshot in
    ``results`` (``list[ReactionCount]``).

    Returns:
    - ``[{"emoji", "count"}, ...]`` — the current aggregate (possibly ``[]`` for a
      message with no reactions; callers treat ``[]`` as an authoritative empty
      snapshot and reconcile removals down to zero).
    - ``None`` — extraction FAILED (unexpected shape). Callers MUST skip
      reconciliation on ``None`` rather than treat it as empty, so transient
      Telethon shape drift can never tombstone valid reactions.

    Aggregate-only by design (see ``DatabaseAdapter.reconcile_reactions``):
    ``results`` counts are authoritative; per-user identity from
    ``recent_reactions`` is an unreliable sliding-window preview and is not used.
    Never raises and never logs identifiers/content (PII).
    """
    if message_reactions is None:
        return []
    out: list[dict[str, object]] = []
    try:
        results = getattr(message_reactions, "results", None) or []
        for rc in results:
            emoji = normalize_reaction_emoji(getattr(rc, "reaction", None))
            if not emoji:
                continue
            count = int(getattr(rc, "count", 0) or 0)
            if count <= 0:
                continue
            out.append({"emoji": emoji, "count": count})
    except Exception as e:
        # Telethon is archived (Feb 2026); tolerate shape drift rather than break a
        # whole backup batch — but signal FAILURE (None) so callers skip reconcile
        # instead of tombstoning valid rows. No identifiers/content logged (PII).
        logger.debug("Reaction extraction failed, skipping reconcile: %s", type(e).__name__)
        return None
    return out


def bare_peer_id(chat_id: int) -> int:
    """Return the unmarked positive Telegram peer id for any marked or unmarked id."""
    if chat_id >= 0:
        return chat_id
    neg = -chat_id
    if neg > 1000000000000:
        return neg - 1000000000000
    return neg


def normalize_configured_chat_ids(configured: set[int], existing_ids: set[int]) -> tuple[set[int], int, int]:
    """Auto-correct filter ids whose peer-type prefix disagrees with the archive.

    The viewer's ``_normalize_display_chat_ids`` established the contract for
    this user mistake (e.g. a channel id missing ``-100``, a DM user id
    prefixed with ``-`` or ``-100``, or a basic group missing ``-``): an entry
    present in ``existing_ids`` is kept; an absent entry whose bare peer id
    matches exactly ONE marked form in ``existing_ids`` is rewritten to that
    canonical form; ambiguous collisions and unarchived ids are kept untouched.
    Returns ``(normalized, corrected_count, unresolved_count)``. Callers log
    counts only — never the ids (PII rule).
    """
    normalized: set[int] = set()
    corrected = 0
    unresolved = 0
    for chat_id in configured:
        if chat_id in existing_ids:
            normalized.add(chat_id)
            continue
        bare = bare_peer_id(chat_id)
        if bare > 0:
            matches = [
                cand for cand in (bare, -bare, -1000000000000 - bare) if cand != chat_id and cand in existing_ids
            ]
            if len(matches) == 1:
                corrected += 1
                normalized.add(matches[0])
                continue
        unresolved += 1
        normalized.add(chat_id)
    return normalized, corrected, unresolved


# Media types that are Telegram message payloads rather than downloadable
# files. THE single source for that split: the media pipeline stores them as
# metadata-only rows, the retry drain and the operator-status pending count
# must never treat them as failed downloads.
METADATA_ONLY_MEDIA_TYPES = frozenset(
    {
        "contact",
        "geo",
        "poll",
        "venue",
        "dice",
        "invoice",
        "story",
        "giveaway",
        "giveaway_results",
        "geo_live",
        "game",
        "unsupported",
    }
)

# The nine kinds official apps render as typed placeholders and the archive
# used to flatten to nothing (type=None, no record, no chip). Name-based so a
# bare MagicMock (type name "MagicMock") stays inert, matching the module's
# service_action_type idiom. GeoLive must precede Geo checks at call sites —
# handled here by exact class-name match, which cannot collide.
_EXTENDED_MEDIA_TYPES = {
    "MessageMediaVenue": "venue",
    "MessageMediaDice": "dice",
    "MessageMediaInvoice": "invoice",
    "MessageMediaStory": "story",
    "MessageMediaGiveaway": "giveaway",
    "MessageMediaGiveawayResults": "giveaway_results",
    "MessageMediaGeoLive": "geo_live",
    "MessageMediaGame": "game",
    "MessageMediaUnsupported": "unsupported",
}


def classify_extended_media(media: object) -> str | None:
    """The nine metadata-only kinds _get_media_type's isinstance ladder misses."""
    if media is None:
        return None
    return _EXTENDED_MEDIA_TYPES.get(type(media).__name__)


def extract_extended_media_details(media: object) -> tuple[str, dict] | None:
    """(raw_data key, salient fields) for an extended media kind, else None.

    Both writers store the payload under ``raw_data[key]`` so the viewer can
    render the typed chip official apps show. Field access is defensive
    (getattr chains) — a Telethon layer change degrades a chip to its bare
    label, never fails a capture. Nothing here is logged (PII rule).
    """
    kind = classify_extended_media(media)
    if kind is None:
        return None
    details: dict = {}
    try:
        if kind == "dice":
            details = {"emoticon": getattr(media, "emoticon", None), "value": getattr(media, "value", None)}
        elif kind == "venue":
            geo = getattr(media, "geo", None)
            details = {
                "title": getattr(media, "title", None),
                "address": getattr(media, "address", None),
                "provider": getattr(media, "provider", None),
                "venue_id": getattr(media, "venue_id", None),
                "venue_type": getattr(media, "venue_type", None),
                "lat": getattr(geo, "lat", None),
                "long": getattr(geo, "long", None),
                "accuracy_radius": getattr(geo, "accuracy_radius", None),
            }
        elif kind == "invoice":
            details = {
                "title": getattr(media, "title", None),
                "description": getattr(media, "description", None),
                "currency": getattr(media, "currency", None),
                "total_amount": getattr(media, "total_amount", None),
                "test": bool(getattr(media, "test", False)),
            }
        elif kind == "story":
            peer = getattr(media, "peer", None)
            peer_id = None
            if peer is not None:
                from telethon.utils import get_peer_id

                try:
                    peer_id = get_peer_id(peer)
                except Exception:
                    peer_id = None
            details = {"peer_id": peer_id, "story_id": getattr(media, "id", None)}
        elif kind == "giveaway":
            channels = getattr(media, "channels", None)
            until = getattr(media, "until_date", None)
            details = {
                "quantity": getattr(media, "quantity", None),
                "months": getattr(media, "months", None),
                "until_date": until.isoformat() if hasattr(until, "isoformat") else None,
                "channel_count": len(channels) if isinstance(channels, (list, tuple)) else None,
            }
        elif kind == "giveaway_results":
            details = {
                "winners_count": getattr(media, "winners_count", None),
                "months": getattr(media, "months", None),
            }
        elif kind == "geo_live":
            geo = getattr(media, "geo", None)
            details = {
                "lat": getattr(geo, "lat", None),
                "long": getattr(geo, "long", None),
                "period": getattr(media, "period", None),
                "heading": getattr(media, "heading", None),
                "accuracy_radius": getattr(geo, "accuracy_radius", None),
            }
        elif kind == "game":
            game = getattr(media, "game", None)
            details = {
                "title": getattr(game, "title", None),
                "short_name": getattr(game, "short_name", None),
                "description": getattr(game, "description", None),
            }
        # "unsupported": presence alone is the signal; empty payload.
    except Exception:
        details = {}
    clean = {key: value for key, value in details.items() if isinstance(value, (str, int, float, bool))}
    return kind, clean


# The raw_data keys a media payload is stored under: one per metadata-only
# kind. A message upsert keeps every one of them the archive holds when a later
# read does not carry it (DatabaseAdapter._pending_update_values).
MEDIA_PAYLOAD_KEYS = tuple(sorted(METADATA_ONLY_MEDIA_TYPES))

# The value Telegram sends as a live location's period when the sender shares
# it "until I turn it off".
LIVE_LOCATION_FOREVER = 0x7FFFFFFF


def _text_with_entities_to_string(text_obj) -> str:
    """
    Convert TextWithEntities or string to a plain string.

    Name-based (``__class__``, which a spec'd mock answers too) so this module
    keeps importing without telethon, as the viewer image needs.

    Args:
        text_obj: TextWithEntities object or string

    Returns:
        Plain string representation
    """
    if text_obj is None:
        return ""
    if isinstance(text_obj, str):
        return text_obj
    if text_obj.__class__.__name__ == "TextWithEntities":
        # Extract the text from TextWithEntities
        return text_obj.text if hasattr(text_obj, "text") else str(text_obj)
    # Fallback for any other type
    return str(text_obj)


def _poll_payload(media: object) -> dict:
    """raw_data["poll"] for a MessageMediaPoll: the question, the answers and the tally (``extract_poll_state``)."""
    return extract_poll_state(media.poll, media.results)


def _is_number(value: object) -> bool:
    """A real int or float, never a bool (a JSON true is not a coordinate)."""
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _geo_payload(media: object) -> dict:
    """raw_data["geo"]: {lat, long, accuracy_radius}, each only when Telegram sent it.

    GeoPointEmpty has no coordinates, so a location Telegram no longer
    resolves stores an empty payload and the viewer says "Location unavailable".
    """
    geo = getattr(media, "geo", None)
    lat = getattr(geo, "lat", None)
    long = getattr(geo, "long", None)
    payload: dict = {}
    if _is_number(lat) and _is_number(long):
        payload["lat"] = lat
        payload["long"] = long
        radius = getattr(geo, "accuracy_radius", None)
        if _is_number(radius):
            payload["accuracy_radius"] = radius
    return payload


def _contact_payload(media: object) -> dict:
    """raw_data["contact"]: the shared card as Telegram sent it (empty strings included)."""
    payload: dict = {}
    for key in ("first_name", "last_name", "phone_number", "vcard"):
        value = getattr(media, key, None)
        if isinstance(value, str):
            payload[key] = value
    user_id = getattr(media, "user_id", None)
    if _is_number(user_id):
        payload["user_id"] = user_id
    return payload


# The kinds that carry a map point, and so a map picture
# (docs/design/location-and-contact.md, "Map picture"). The picture is a
# file on the kind's own media row, named by ``map_preview_file_name``.
MAP_PREVIEW_TYPES = ("geo", "venue", "geo_live")

# ``map_<16 hex>.jpg`` or ``.png``. No file name an older release wrote on
# these rows (``<digits>.bin``) can match, so a row holds a picture exactly
# when its name has this shape.
_MAP_PREVIEW_NAME_RE = re.compile(r"^map_[0-9a-f]{16}\.(?:jpg|png)$")


def is_map_preview_name(file_name: object) -> bool:
    """True when ``file_name`` is a map picture's name (``map_<16 hex>.jpg|png``)."""
    return isinstance(file_name, str) and _MAP_PREVIEW_NAME_RE.match(file_name) is not None


# The ``skip_reason`` of a location row Telegram serves no picture for
# (refused the point, no longer serves the message, or sent no point it can
# draw). It takes the row off backfill-details' picture list, so a refusal is
# asked once, not on every run. 14 characters: the column holds 16.
MAP_NOT_SERVED_REASON = "map_not_served"


def payload_has_point(payload: object) -> bool:
    """True when a stored location payload holds two real coordinates."""
    return isinstance(payload, dict) and _is_number(payload.get("lat")) and _is_number(payload.get("long"))


# The kinds backfill-details re-reads, each stored under the raw_data key
# of the same name. Releases up to v7.28.0 also left a file_path on geo,
# contact and poll rows (docs/design/location-and-contact.md).
PAYLOAD_BACKFILL_TYPES = ("contact", "geo", "geo_live", "poll", "venue")

# A vCard Telethon wrote is a few hundred bytes. Anything far larger is not
# one of those files, so it is not read at all.
VCARD_MAX_BYTES = 64 * 1024


def contact_payload_from_vcard(data: bytes) -> dict | None:
    """raw_data["contact"] from a vCard file Telethon wrote, or None when it does not parse.

    Releases up to v7.28.0 asked Telethon to "download" a shared contact,
    and Telethon wrote this file in place of a payload (``_download_contact``):

        BEGIN:VCARD / VERSION:4.0 / N:{first};{last};;; / FN:{first} {last} /
        TEL;TYPE=cell;VALUE=uri:tel:+{phone} / END:VCARD

    Telethon puts the first name first in N, against the vCard standard, and
    it wrote every one of these files, so N is read in Telethon's order. It
    also put a "+" in front of the number Telegram sent; that one "+" comes
    off, so the stored number matches a live capture. The whole text is kept
    under ``vcard``. Nothing here is logged: a name and a phone are message
    content.
    """
    if not isinstance(data, (bytes, bytearray)) or not data or len(data) > VCARD_MAX_BYTES:
        return None
    try:
        text = bytes(data).decode("utf-8")
    except UnicodeDecodeError:
        return None
    # Unfold continuation lines (RFC 6350 3.2) before reading properties.
    lines: list[str] = []
    for line in text.replace("\r\n", "\n").split("\n"):
        if line[:1] in (" ", "\t") and lines:
            lines[-1] += line[1:]
        elif line:
            lines.append(line)
    if not lines or lines[0].strip().upper() != "BEGIN:VCARD":
        return None
    names: list[str] | None = None
    full_name: str | None = None
    phone: str | None = None
    for line in lines:
        prop, sep, value = line.partition(":")
        if not sep:
            continue
        name = prop.split(";", 1)[0].strip().upper()
        if name == "N" and names is None:
            names = value.split(";")
        elif name == "FN" and full_name is None:
            full_name = value.strip()
        elif name == "TEL" and phone is None:
            number = value.strip()
            if number.lower().startswith("tel:"):
                number = number[4:]
            if number.startswith("+"):
                number = number[1:]
            phone = number
    first = names[0].strip() if names else (full_name or "")
    last = names[1].strip() if names and len(names) > 1 else ""
    if not first and not last and not phone:
        return None
    return {"first_name": first, "last_name": last, "phone_number": phone or "", "vcard": text}


_PAYLOAD_BUILDERS = {
    "MessageMediaGeo": ("geo", _geo_payload),
    "MessageMediaContact": ("contact", _contact_payload),
    "MessageMediaPoll": ("poll", _poll_payload),
}


def extract_media_payload(media: object, seen_at: datetime | None = None) -> tuple[str, dict] | None:
    """(raw_data key, payload) for a metadata-only media kind, else None.

    THE builder every writer calls (the sweep's _process_message, the
    listener's on_new_message), so a location, a contact or a poll is kept the
    same way whichever lane saw it. Dispatch is on the class NAME, so a bare
    MagicMock stays inert; every other kind goes to
    extract_extended_media_details. ``seen_at`` is when the read saw the
    message (its edit date, else its send date): a live location keeps it as
    ``at``, the time of the position it shows. Nothing here is logged: a
    location and a phone number are message content.
    """
    if media is None:
        return None
    builder = _PAYLOAD_BUILDERS.get(media.__class__.__name__)
    if builder is None:
        extended = extract_extended_media_details(media)
        if extended is None:
            return None
        kind, details = extended
        if kind == "geo_live" and isinstance(seen_at, datetime):
            if seen_at.tzinfo is not None:
                seen_at = seen_at.astimezone(UTC).replace(tzinfo=None)
            details["at"] = seen_at.isoformat()
        return kind, details
    key, build = builder
    try:
        return key, build(media)
    except Exception as e:
        # A layer change must never fail the capture of the message itself.
        logger.warning(f"Could not read a {key} payload ({type(e).__name__})")
        return None


# The fields of one position a live location showed; the rest of the payload
# (period) belongs to the share, not to a position.
_GEO_LIVE_POSITION_KEYS = ("lat", "long", "heading", "accuracy_radius", "at")


def _geo_live_has_coordinates(payload: dict) -> bool:
    return _is_number(payload.get("lat")) and _is_number(payload.get("long"))


def _geo_live_position(payload: dict) -> dict:
    return {key: payload[key] for key in _GEO_LIVE_POSITION_KEYS if key in payload}


def merge_geo_live(stored: object, incoming: object) -> object:
    """The live location to keep when a read meets the one the archive holds.

    The payload with the newer ``at`` is the top level; the other one's
    position goes into ``earlier`` (oldest first), unless that position is
    already there. An older read never takes the top level, and a read with no
    coordinates (a stopped share can come back as GeoPointEmpty) never
    replaces coordinates: it can only update ``period``. A payload with no
    ``at`` (captured before ``at`` was kept) counts as the oldest. So no
    position the archive saw is lost.
    """
    if not isinstance(stored, dict) or not stored:
        return incoming
    if not isinstance(incoming, dict) or not incoming:
        return stored
    if not _geo_live_has_coordinates(incoming):
        merged = dict(stored)
        if "period" in incoming:
            merged["period"] = incoming["period"]
        return merged
    if not _geo_live_has_coordinates(stored):
        newer, older = incoming, None
    elif str(incoming.get("at") or "") >= str(stored.get("at") or ""):
        newer, older = incoming, stored
    else:
        newer, older = stored, incoming

    merged = {key: value for key, value in newer.items() if key != "earlier"}
    if older is not None and "period" not in merged and "period" in older:
        merged["period"] = older["period"]
    top = _geo_live_position(merged)
    candidates = list(stored.get("earlier") or []) + list(incoming.get("earlier") or [])
    if older is not None:
        candidates.append(_geo_live_position(older))
    earlier: list[dict] = []
    for position in candidates:
        if not isinstance(position, dict) or position == top or position in earlier:
            continue
        earlier.append(position)
    if earlier:
        earlier.sort(key=lambda position: str(position.get("at") or ""))
        merged["earlier"] = earlier
    return merged


def extract_forward_origin(message: object) -> dict | None:
    """The forwarded message's ORIGIN pointer — {chat_id (marked), message_id}.

    Official apps make a forward header tappable because ``fwd_from`` carries
    where the message came from: ``channel_post`` (the origin message id in
    the source channel, paired with ``from_id``) for channel forwards, or
    ``saved_from_peer``/``saved_from_msg_id`` for messages saved from
    elsewhere. The archive kept only the display name, so the provenance
    chain died here. Ids are stored MARKED (the project-wide convention), via
    the same get_peer_id mapping every other persisted id uses.

    Strict isinstance checks keep bare-MagicMock messages inert, and any
    resolution surprise returns None — provenance is best-effort metadata,
    never worth failing a capture.
    """
    from telethon.utils import get_peer_id

    fwd = getattr(message, "fwd_from", None)
    if fwd is None:
        return None
    try:
        channel_post = getattr(fwd, "channel_post", None)
        from_id = getattr(fwd, "from_id", None)
        if isinstance(channel_post, int) and channel_post > 0 and from_id is not None:
            return {"chat_id": get_peer_id(from_id), "message_id": channel_post}
        saved_msg_id = getattr(fwd, "saved_from_msg_id", None)
        saved_peer = getattr(fwd, "saved_from_peer", None)
        if isinstance(saved_msg_id, int) and saved_msg_id > 0 and saved_peer is not None:
            return {"chat_id": get_peer_id(saved_peer), "message_id": saved_msg_id}
    except Exception:
        return None
    return None


def message_plain_text(message: object) -> str:
    """The message's RAW text — what entity offsets index into.

    Telethon's ``.text`` runs the client's default parse mode (markdown) and
    re-inserts ``**``/``__``/backtick markers, silently DROPPING spoilers —
    and entity offsets never align with that serialization. ``.raw_text`` is
    the wire text. isinstance guards keep MagicMock fixtures inert (a mock's
    ``.raw_text`` is not a str, so tests that set ``.text`` keep working).
    """
    raw = ""
    # ``raw_text`` is Telethon's property over the wire ``message`` field;
    # fixtures may set either. ``text`` last: it is the markdown rendering.
    for attribute in ("raw_text", "message", "text"):
        value = getattr(message, attribute, None)
        if isinstance(value, str):
            raw = value
            break
    if raw:
        return raw
    # Rich Text Editor messages (#470) ship an empty wire text; the words are
    # in the block tree. Render it so the row is never silently empty.
    rich = rich_message_of(message)
    return render_rich_message(rich)[0] if rich is not None else ""


def message_edit_hide(message: object) -> int:
    """Telegram's ``edit_hide`` flag as the archive stores it: 1 or 0.

    MTProto sets the flag when a message must be shown as not edited even
    though its ``edit_date`` is set, which is what Telegram does when only the
    reactions changed. The ``is True`` check keeps a MagicMock fixture at 0.
    """
    return 1 if getattr(message, "edit_hide", None) is True else 0


def message_seen_at(message: object) -> datetime | None:
    """When the state a read of ``message`` shows was current: its edit date, else its send date.

    Unlike media_read_date this counts a hidden edit too: Telegram moves a live
    location by hidden edits, and the position the read shows dates from the
    last of them.
    """
    edit_date = getattr(message, "edit_date", None)
    if isinstance(edit_date, datetime):
        return edit_date
    date = getattr(message, "date", None)
    return date if isinstance(date, datetime) else None


def media_read_date(message: object) -> datetime | None:
    """When the media a read of ``message`` shows became current, as far as the read tells.

    Its edit date when Telegram shows the edit, else its send date: the rule
    ``message_versions`` dates a text by.
    """
    edit_date = getattr(message, "edit_date", None)
    if isinstance(edit_date, datetime) and not message_edit_hide(message):
        return edit_date
    date = getattr(message, "date", None)
    return date if isinstance(date, datetime) else None


_ENTITY_CLASS_PREFIX = "MessageEntity"
_ENTITY_SNAKE_RE = re.compile(r"(?<!^)(?=[A-Z])")


# Custom (premium) emoji. A reaction stores one as ``custom_<document_id>`` and
# text keeps it as a ``custom_emoji`` entity with its ``document_id``. The file
# Telegram serves for it is kept once per id, for every chat and account, as
# ``<media>/_emoji/<document_id>.<webp|tgs|webm>`` (telegram_archive/custom_emoji.py).
# Written here because the viewer image imports this module and not the backup's.
CUSTOM_EMOJI_DIR = "_emoji"
CUSTOM_EMOJI_REACTION_RE = re.compile(r"^custom_(\d{1,19})$")
CUSTOM_EMOJI_FILE_RE = re.compile(r"^\d{1,19}\.(webp|tgs|webm)$")
# The three kinds Telegram serves a custom emoji as, the same as stickers.
CUSTOM_EMOJI_EXTENSIONS = {"image/webp": ".webp", "application/x-tgsticker": ".tgs", "video/webm": ".webm"}
_MAX_DOCUMENT_ID = 2**63 - 1


def _document_id(value: object) -> int | None:
    """A positive 64-bit document id, or None."""
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    return value if 0 < value <= _MAX_DOCUMENT_ID else None


def custom_emoji_reaction_id(emoji: object) -> int | None:
    """The document id of a stored ``custom_<id>`` reaction, or None for any other value."""
    match = CUSTOM_EMOJI_REACTION_RE.match(emoji) if isinstance(emoji, str) else None
    return _document_id(int(match[1])) if match else None


def custom_emoji_ids_from_reactions(observed: object) -> set[int]:
    """The custom emoji ids of a reaction snapshot (``[{"emoji", "count"}]``)."""
    ids: set[int] = set()
    for entry in observed if isinstance(observed, (list, tuple)) else ():
        document_id = custom_emoji_reaction_id(entry.get("emoji") if isinstance(entry, dict) else None)
        if document_id is not None:
            ids.add(document_id)
    return ids


def custom_emoji_ids_from_entities(entities: object) -> set[int]:
    """The custom emoji ids of stored entities (``[{"type": "custom_emoji", "document_id"}]``).

    Accepts the list itself or its JSON text, as ``message_versions.entities``
    holds it. Anything unreadable yields nothing.
    """
    if isinstance(entities, str):
        try:
            entities = json.loads(entities)
        except ValueError:
            return set()
    ids: set[int] = set()
    for entity in entities if isinstance(entities, list) else ():
        if isinstance(entity, dict) and entity.get("type") == "custom_emoji":
            document_id = _document_id(entity.get("document_id"))
            if document_id is not None:
                ids.add(document_id)
    return ids


def custom_emoji_file_name(document_id: int, mime_type: object) -> str | None:
    """``<id>.webp|.tgs|.webm`` for a kind the viewer draws, else None."""
    extension = CUSTOM_EMOJI_EXTENSIONS.get(mime_type.lower() if isinstance(mime_type, str) else "")
    return f"{document_id}{extension}" if extension and _document_id(document_id) is not None else None


def serialize_message_entities(entities: object) -> list[dict] | None:
    """JSON-safe ``[{type, offset, length, ...extras}]`` off ``message.entities``.

    Offsets/lengths are Telegram's native UTF-16 code units and are stored
    untouched — JavaScript strings index the same units, so the viewer
    applies them directly. Name-based type mapping (``MessageEntityTextUrl``
    -> ``text_url``) with isinstance guards, so a bare MagicMock serializes
    to nothing. None when no usable entity remains.
    """
    if not isinstance(entities, (list, tuple)) or not entities:
        return None
    serialized: list[dict] = []
    for entity in entities:
        name = type(entity).__name__
        if not name.startswith(_ENTITY_CLASS_PREFIX):
            continue
        offset = getattr(entity, "offset", None)
        length = getattr(entity, "length", None)
        if not isinstance(offset, int) or not isinstance(length, int) or offset < 0 or length <= 0:
            continue
        record: dict = {
            "type": _ENTITY_SNAKE_RE.sub("_", name[len(_ENTITY_CLASS_PREFIX) :]).lower(),
            "offset": offset,
            "length": length,
        }
        url = getattr(entity, "url", None)
        if isinstance(url, str) and url:
            record["url"] = url
        user_id = getattr(entity, "user_id", None)
        if isinstance(user_id, int):
            record["user_id"] = user_id
        language = getattr(entity, "language", None)
        if isinstance(language, str) and language:
            record["language"] = language
        document_id = getattr(entity, "document_id", None)
        if isinstance(document_id, int):
            record["document_id"] = document_id
        collapsed = getattr(entity, "collapsed", None)
        if isinstance(collapsed, bool) and collapsed:
            record["collapsed"] = True
        serialized.append(record)
    return serialized or None


def message_entities(message: object) -> list[dict] | None:
    """Serialized formatting entities for ``message_plain_text(message)``.

    The wire ``message.entities`` when the message carries text of its own;
    otherwise the spans derived from a Rich Text Editor block tree (#470), so
    the archived text and its entities always describe the same string.
    """
    serialized = serialize_message_entities(getattr(message, "entities", None))
    if serialized:
        return serialized
    rich = rich_message_of(message)
    if rich is None:
        return None
    return render_rich_message(rich)[1] or None


# ---------------------------------------------------------------------------
# Rich Text Editor messages (#470)
#
# Telegram's Premium composer sends a message whose wire ``message`` is empty
# and whose content lives in ``message.rich_message`` as Instant View page
# blocks. Flattening that tree into the archive's existing text + entities
# contract means search, export, the realtime feed and the viewer need no new
# path: headings become bold spans, quotes become blockquote spans, code
# becomes pre/code spans. The block tree itself is kept in raw_data so
# nothing is discarded. Everything is name-based so MagicMock fixtures stay
# inert, matching serialize_message_entities.
# ---------------------------------------------------------------------------

_RICH_TEXT_ENTITY_BY_NODE = {
    "TextBold": "bold",
    "TextItalic": "italic",
    "TextUnderline": "underline",
    "TextStrike": "strikethrough",
    "TextFixed": "code",
    "TextSpoiler": "spoiler",
    "TextUrl": "text_url",
    "TextEmail": "email",
    "TextAutoEmail": "email",
    "TextPhone": "phone",
    "TextAutoPhone": "phone",
    "TextAutoUrl": "url",
    "TextMention": "mention",
    "TextMentionName": "mention_name",
    "TextHashtag": "hashtag",
    "TextCashtag": "cashtag",
    "TextBotCommand": "bot_command",
    "TextBankCard": "bank_card",
}
_RICH_HEADING_BLOCKS = frozenset(
    {
        "PageBlockTitle",
        "PageBlockSubtitle",
        "PageBlockHeader",
        "PageBlockSubheader",
        "PageBlockKicker",
        "PageBlockHeading1",
        "PageBlockHeading2",
        "PageBlockHeading3",
        "PageBlockHeading4",
        "PageBlockHeading5",
        "PageBlockHeading6",
    }
)
_RICH_MEDIA_BLOCK_LABELS = {
    "PageBlockPhoto": "photo",
    "PageBlockVideo": "video",
    "PageBlockAudio": "audio",
    "PageBlockCollage": "collage",
    "PageBlockSlideshow": "slideshow",
    "PageBlockMap": "map",
    "PageBlockEmbed": "embed",
    "PageBlockEmbedPost": "post",
}
_RICH_DIVIDER = "———"
_ZERO_WIDTH_SPACE = "​"


def rich_message_of(message: object) -> object | None:
    """``message.rich_message`` when the wire text is empty and it is a real RichMessage, else None.

    A message that carries its own text wins even if a block tree is also
    present: the wire entities index into that text, not into a rendering.
    """
    for attribute in ("raw_text", "message"):
        wire = getattr(message, attribute, None)
        if isinstance(wire, str) and wire:
            return None
    rich = getattr(message, "rich_message", None)
    if type(rich).__name__ != "RichMessage":
        return None
    return rich if isinstance(getattr(rich, "blocks", None), list) else None


def _utf16_units(text: str) -> int:
    return len(text.encode("utf-16-le")) // 2


class _RichMessageRenderer:
    """Flattens a block tree into text plus entity spans in UTF-16 code units."""

    def __init__(self) -> None:
        self.parts: list[str] = []
        self.units = 0  # UTF-16 code units emitted so far: the entity offset space
        self.entities: list[dict] = []

    def emit(self, text: str) -> None:
        if text:
            self.parts.append(text)
            self.units += _utf16_units(text)

    def end_line(self) -> None:
        self.emit("\n")

    def close(self, start: int, entity_type: str, **extras: object) -> None:
        """Record an entity from ``start`` to now, excluding the line breaks this renderer added."""
        end = self.units
        index = len(self.parts)
        while index > 0 and self.parts[index - 1] == "\n" and end > start:
            index -= 1
            end -= 1
        if end > start:
            record: dict = {"type": entity_type, "offset": start, "length": end - start}
            record.update({key: value for key, value in extras.items() if value is not None})
            self.entities.append(record)

    # -- inline text nodes ------------------------------------------------

    def render_text(self, node: object) -> None:
        name = type(node).__name__
        if isinstance(node, str):
            self.emit(node)
        elif name == "TextPlain":
            text = getattr(node, "text", None)
            if isinstance(text, str):
                # The editor pads empty paragraphs with zero-width spaces.
                self.emit(text.replace(_ZERO_WIDTH_SPACE, ""))
        elif name == "TextConcat":
            for child in getattr(node, "texts", None) or []:
                self.render_text(child)
        elif name in ("TextEmpty", "TextImage"):
            return
        elif name == "TextCustomEmoji":
            alt = getattr(node, "alt", None)
            start = self.units
            self.emit(alt if isinstance(alt, str) else "")
            document_id = getattr(node, "document_id", None)
            self.close(start, "custom_emoji", document_id=document_id if isinstance(document_id, int) else None)
        elif name == "TextMath":
            source = getattr(node, "source", None)
            self.emit(source if isinstance(source, str) else "")
        elif name == "TextWithEntities":
            start = self.units
            text = getattr(node, "text", None)
            self.emit(text if isinstance(text, str) else "")
            for entity in serialize_message_entities(getattr(node, "entities", None)) or []:
                entity["offset"] += start
                self.entities.append(entity)
        elif name in _RICH_TEXT_ENTITY_BY_NODE:
            start = self.units
            self.render_text(getattr(node, "text", None))
            url = getattr(node, "url", None)
            user_id = getattr(node, "user_id", None)
            self.close(
                start,
                _RICH_TEXT_ENTITY_BY_NODE[name],
                url=url if isinstance(url, str) and url else None,
                user_id=user_id if isinstance(user_id, int) else None,
            )
        else:
            # TextAnchor, TextMarked, TextSubscript, TextSuperscript, TextDate
            # and anything newer: keep the words, drop the decoration.
            inner = getattr(node, "text", None)
            if inner is not None and not isinstance(inner, (int, float, bool)):
                self.render_text(inner)

    def render_line(self, node: object) -> None:
        """A text node on a line of its own, or nothing when it renders empty."""
        start = self.units
        self.render_text(node)
        if self.units > start:
            self.end_line()

    def render_heading(self, node: object) -> None:
        start = self.units
        self.render_text(node)
        self.close(start, "bold")
        if self.units > start:
            self.end_line()

    # -- blocks -------------------------------------------------------------

    def render_blocks(self, blocks: object) -> None:
        for block in blocks if isinstance(blocks, list) else []:
            self.render_block(block)

    def render_block(self, block: object) -> None:
        name = type(block).__name__
        if name == "PageBlockParagraph":
            self.render_text(getattr(block, "text", None))
            self.end_line()
        elif name in _RICH_HEADING_BLOCKS:
            self.render_heading(getattr(block, "text", None))
        elif name == "PageBlockDivider":
            self.emit(_RICH_DIVIDER)
            self.end_line()
        elif name in ("PageBlockBlockquote", "PageBlockPullquote"):
            start = self.units
            self.render_text(getattr(block, "text", None))
            self.close(start, "blockquote")
            if self.units > start:
                self.end_line()
            self.render_line(getattr(block, "caption", None))
        elif name == "PageBlockBlockquoteBlocks":
            start = self.units
            self.render_blocks(getattr(block, "blocks", None))
            self.close(start, "blockquote")
            self.render_line(getattr(block, "caption", None))
        elif name == "PageBlockList":
            for item in getattr(block, "items", None) or []:
                self.render_list_item(item, "• ")
        elif name == "PageBlockOrderedList":
            first = getattr(block, "start", None)
            for position, item in enumerate(getattr(block, "items", None) or []):
                label = getattr(item, "num", None)
                if not isinstance(label, str) or not label:
                    value = getattr(item, "value", None)
                    if not isinstance(value, int):
                        value = (first if isinstance(first, int) else 1) + position
                    label = str(value)
                self.render_list_item(item, f"{label}. ")
        elif name == "PageBlockPreformatted":
            start = self.units
            self.render_text(getattr(block, "text", None))
            language = getattr(block, "language", None)
            self.close(start, "pre", language=language if isinstance(language, str) and language else None)
            if self.units > start and not self.parts[-1].endswith("\n"):
                self.end_line()
        elif name == "PageBlockTable":
            self.render_heading(getattr(block, "title", None))
            for row in getattr(block, "rows", None) or []:
                self.render_table_row(row)
        elif name == "PageBlockDetails":
            self.render_heading(getattr(block, "title", None))
            self.render_blocks(getattr(block, "blocks", None))
        elif name in _RICH_MEDIA_BLOCK_LABELS:
            # The file itself is not in the message; say what stood here.
            self.emit(f"[{_RICH_MEDIA_BLOCK_LABELS[name]}]")
            self.end_line()
            caption = getattr(block, "caption", None)
            self.render_line(getattr(caption, "text", None))
        elif name == "PageBlockCover":
            self.render_block(getattr(block, "cover", None))
        elif name == "PageBlockAuthorDate":
            self.render_line(getattr(block, "author", None))
        elif name == "PageBlockMath":
            source = getattr(block, "source", None)
            if isinstance(source, str) and source:
                self.emit(source)
                self.end_line()
        elif name == "PageBlockRelatedArticles":
            self.render_line(getattr(block, "title", None))
        else:
            # PageBlockFooter, PageBlockThinking and anything newer with a
            # text: keep the words. Anchors, channels and unsupported blocks
            # have none and render nothing.
            inner = getattr(block, "text", None)
            if inner is not None and not isinstance(inner, (str, int, float, bool)):
                self.render_line(inner)

    def render_list_item(self, item: object, bullet: str) -> None:
        name = type(item).__name__
        checkbox = getattr(item, "checkbox", None)
        if checkbox is True:
            bullet = "☑ " if getattr(item, "checked", None) is True else "☐ "
        self.emit(bullet)
        if name in ("PageListItemBlocks", "PageListOrderedItemBlocks"):
            start = self.units
            self.render_blocks(getattr(item, "blocks", None))
            if self.units == start:
                self.end_line()
        else:
            self.render_text(getattr(item, "text", None))
            self.end_line()

    def render_table_row(self, row: object) -> None:
        cells = getattr(row, "cells", None) or []
        for position, cell in enumerate(cells):
            if position:
                self.emit(" | ")
            start = self.units
            self.render_text(getattr(cell, "text", None))
            if getattr(cell, "header", None) is True:
                self.close(start, "bold")
        self.end_line()

    def result(self) -> tuple[str, list[dict]]:
        text = "".join(self.parts).rstrip("\n")
        limit = _utf16_units(text)
        entities = []
        for entity in self.entities:
            length = min(entity["length"], limit - entity["offset"])
            if length > 0:
                entities.append({**entity, "length": length})
        entities.sort(key=lambda entity: (entity["offset"], -entity["length"]))
        return text, entities


def render_rich_message(rich: object) -> tuple[str, list[dict]]:
    """Flatten a ``RichMessage`` block tree into ``(text, entities)``.

    ``text`` is what the ``messages.text`` column stores and search indexes;
    ``entities`` follow the serialize_message_entities shape (UTF-16 offsets)
    so the viewer renders headings, quotes, lists and code through the path
    it already has for ordinary formatted messages.
    """
    renderer = _RichMessageRenderer()
    renderer.render_blocks(getattr(rich, "blocks", None))
    return renderer.result()


def message_rich_payload(message: object) -> dict | None:
    """``raw_data["rich_message"]`` for a message, or None when it has no block tree to keep."""
    rich = rich_message_of(message)
    return rich_message_payload(rich) if rich is not None else None


def rich_message_payload(rich: object) -> dict:
    """JSON-safe copy of the block tree for ``raw_data["rich_message"]``.

    Blocks only: the ``photos``/``documents`` lists and any ``access_hash``
    are session-bound handles the archive cannot use later. Bytes are
    base64 (photo sizes, file references), datetimes are ISO 8601.
    """
    blocks = [
        _json_safe(block.to_dict())
        for block in getattr(rich, "blocks", None) or []
        if callable(getattr(block, "to_dict", None))
    ]
    payload: dict = {"blocks": blocks}
    if getattr(rich, "rtl", None) is True:
        payload["rtl"] = True
    if getattr(rich, "part", None) is True:
        payload["part"] = True
    return payload


def _json_safe(value: object) -> object:
    if isinstance(value, dict):
        return {key: _json_safe(item) for key, item in value.items() if key != "access_hash"}
    if isinstance(value, (list, tuple)):
        return [_json_safe(item) for item in value]
    if isinstance(value, bytes):
        return base64.b64encode(value).decode("ascii")
    if isinstance(value, datetime):
        return value.isoformat()
    if value is None or isinstance(value, (str, int, float, bool)):
        return value
    return str(value)


def downloadable_media_payload(media: object) -> object:
    """The object whose ``.photo``/``.document`` is the downloadable file.

    ``MessageMediaWebPage`` keeps its preview photo/document on ``.webpage``
    (Telethon's ``download_media`` unwraps the same way) — one unwrap here
    lets every size/id/filename sniffer work unchanged. Everything else
    passes through. Name-based, so mocks stay inert.
    """
    if type(media).__name__ == "MessageMediaWebPage":
        webpage = getattr(media, "webpage", None)
        if type(webpage).__name__ == "WebPage":
            return webpage
    return media


def media_file_id(media: object) -> str | None:
    """Telegram's id of the photo or document behind a message's media, as a string.

    The identity of the file itself: an edit that replaces the media gives the
    message a new photo or document with a new id, while a caption edit keeps
    it. None when the media carries no file (a poll, a location) or the file is
    inaccessible. Truthy guards, not hasattr: a WebPage carries BOTH .photo and
    .document (one None), so hasattr would pick the empty photo branch for a
    document-backed preview and lose the id.
    """
    payload = downloadable_media_payload(media)
    file_id = None
    if getattr(payload, "photo", None):
        file_id = getattr(payload.photo, "id", None)
    elif getattr(payload, "document", None):
        file_id = getattr(payload.document, "id", None)
    if file_id is None:
        return None
    return str(file_id)


# The Telegram file id a stored file name starts with: ``build_media_filename``
# writes ``<file_id>_<name>`` and ``fallback_media_filename`` ``<file_id>.<ext>``.
# Telegram's photo and document ids are random 64-bit numbers, so a real one
# has 15 to 19 digits (a shorter one is about one in 100,000). Older releases
# started names with a message id (``<message_id>_<original>``,
# ``<message_id>_<YYYYmmdd_HHMMSS>.<ext>``), a date
# (``<YYYYmmdd_HHMMSS>_<message_id>.<ext>``) or the sender's own name as it
# was, and the name for media without a file id is ``<message_id>_<type>.<ext>``.
# A sender's name can start with a long number: a millisecond timestamp
# (``1704067200000.jpg``, 13 digits) or a scanner's date and time
# (``20240101123045_scan.pdf``, 14 digits). So only 15 to 20 digits count.
# A name that still matches by chance (a 17-digit timestamp) replaces nothing
# by itself: a replacement also needs an edit Telegram shows
# (``DatabaseAdapter._shows_replacing_edit``).
_STORED_FILE_ID_RE = re.compile(r"^(-?[0-9]{15,20})[._]")


def stored_media_file_id(telegram_file_id: str | None, file_name: str | None) -> str | None:
    """The Telegram file id an archived media row holds, or None when unknown.

    Rows written since migration 036 carry it in ``telegram_file_id``. Older
    rows written by the sweep or the listener carry it as the first part of
    their file name, so it is read from there. Unknown stays unknown: an
    imported row (``import_…``), a row with no file name, and every older name
    shape (see ``_STORED_FILE_ID_RE``).
    """
    if telegram_file_id:
        return str(telegram_file_id)
    if not file_name:
        return None
    match = _STORED_FILE_ID_RE.match(file_name)
    return match.group(1) if match else None


def media_download_allowed(config, media: object, media_type: str | None) -> bool:
    """The DOWNLOAD_MEDIA_TYPES / DOWNLOAD_DOCUMENT_MIME_TYPES predicate.

    Shared by the scheduled sweep (``_process_media``), the realtime listener
    and the pending-media drain so all three lanes decline the same files the
    same way. Config-agnostic on purpose: ``config`` only needs the two
    predicates Config exposes (doubles in tests with mocks).

    Documents get a second, narrower gate: exact MIME match or a filename
    extension derived from the configured MIME types, so a file telethon
    reports as ``application/octet-stream`` but named ``report.pdf`` still
    passes an ``application/pdf`` whitelist.

    Metadata-only kinds are exempt: a poll or a contact has no file behind it,
    so a download whitelist has no opinion on one. ``_process_media`` returns
    them before it ever reaches here, but the listener asks this question of
    every classified type, and answering "no" there dropped the type and with
    it the kind the message was logged under.
    """
    if media_type in METADATA_ONLY_MEDIA_TYPES:
        return True

    if not config.should_download_media_type(media_type):
        return False

    if media_type == "document" and config.download_document_mime_types:
        payload = downloadable_media_payload(media)
        document = getattr(payload, "document", None)
        mime_type = getattr(document, "mime_type", None) if document is not None else None
        file_name = None
        if document is not None:
            for attr in getattr(document, "attributes", None) or ():
                file_name = getattr(attr, "file_name", None)
                if file_name:
                    break
        return config.document_mime_allowed(mime_type, file_name)

    return True
