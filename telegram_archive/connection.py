"""
Shared Telegram client connection manager.

This module provides one TelegramClient instance per account that is shared
between the backup and listener components, avoiding session file lock
conflicts (v8.0.0: the scheduler owns one TelegramConnection per configured
account; a single-account deployment still has exactly one).

Architecture:
- TelegramConnection owns the single client for its account's session file
- Listener uses it for real-time events
- Backup uses it for fetching message history
- Both work on the same connection without conflicts
"""

import asyncio
import errno
import logging
import os
import random
import shutil
import sqlite3
import tempfile
import time
from urllib.parse import quote

from telethon import TelegramClient
from telethon.errors import FloodPremiumWaitError, FloodWaitError

from . import LOGIN_DOCS_URL
from .config import AccountConfig, Config
from .fs_paths import os_real_path
from .session_lock import hold_session_lock_for
from .update_state import remember_saved_state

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


async def _call_with_flood_retry(coro_fn, *args, **kwargs):
    """Retry a single async call on FloodWaitError with bounded sleep."""
    retries = 0
    while True:
        try:
            return await coro_fn(*args, **kwargs)
        except (FloodWaitError, FloodPremiumWaitError) as e:
            retries += 1
            if retries > MAX_FLOOD_RETRIES:
                logger.error(
                    "FloodWait: exceeded %d retries on %s", MAX_FLOOD_RETRIES, getattr(coro_fn, "__name__", coro_fn)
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
                "FloodWait: sleeping %.2fs (wait=%ss, backoff=%.0fs) before retrying %s (retry=%d/%d)",
                sleep_duration,
                wait_seconds,
                backoff,
                getattr(coro_fn, "__name__", coro_fn),
                retries,
                MAX_FLOOD_RETRIES,
            )
            await asyncio.sleep(sleep_duration)


def _sqlite_rw_uri(path: str, windows: bool = os.name == "nt") -> str:
    """A ``file:`` URI that opens an existing database read-write, never creating it.

    ``path`` must be absolute. The URI has an empty authority, so a Windows UNC
    path ``\\\\server\\share\\x`` becomes ``file:////server/share/x``: SQLite
    refuses a host in the authority unless it is built with
    SQLITE_ALLOW_URI_AUTHORITY, and CPython's Windows build is not.
    """
    if windows:
        if path.startswith("\\\\?\\UNC\\"):
            path = "\\\\" + path[8:]
        elif path.startswith("\\\\?\\"):
            path = path[4:]
        path = path.replace("\\", "/")
        if not path.startswith("/"):
            path = "/" + path  # C:/x -> /C:/x; //server/share/x stays as it is
    return "file://" + quote(path, safe="/:") + "?mode=rw"


# How long a session copy waits for a lock on the live session before it fails.
COPY_LOCK_WAIT_SECONDS = 30.0


def _give_up_after(seconds: float):
    """A backup progress callback that ends a backup stuck on a lock.

    ``Connection.backup()`` retries SQLITE_BUSY and SQLITE_LOCKED with no limit,
    so a lock that never comes free would make the copy wait for ever.
    """
    deadline = time.monotonic() + seconds

    def progress(status: int, remaining: int, total: int) -> None:
        if status not in (sqlite3.SQLITE_OK, sqlite3.SQLITE_DONE) and time.monotonic() > deadline:
            raise sqlite3.OperationalError(f"the session stayed locked for {seconds:g} s, so the copy stopped")

    return progress


def copy_live_session(source: str, target: str) -> None:
    """Copy a session database that a running client may hold open.

    A plain file copy is unsafe here. It misses committed pages that are still
    in ``-wal``. Its close also drops every POSIX lock this process holds on the
    file, including the locks of the open Telethon connection. A process that
    then opens and closes the session, with SQLite 3.45 to 3.47 at least, sees
    no other user and removes ``-wal`` and ``-shm``. The next commit of this
    process then goes to a deleted file and is lost when the process is killed.

    SQLite's online backup API reads through SQLite, so it includes the WAL and
    keeps the locks. The copy goes to a temporary file in the target's
    directory, is flushed to disk, and then replaces the target in one step.

    Limits: the copy is one backup step, so it holds a read transaction on the
    source until it ends. In rollback-journal mode a writer waits for it (in WAL
    mode it does not). Windows cannot flush a directory, so there the rename is
    not flushed separately. The source opens by the name the client uses, and
    the target as its real path, so a target that is a symlink gets the copy at
    the file it points to, as ``shutil.copy2`` did.
    """
    # The name the client uses, made absolute but not resolved: SQLite resolves
    # it as the client's SQLite does. On Windows SQLite finds the open WAL index
    # of a database by its name, so another name for the same file (its real
    # path, a mapped drive, a UNC path) does not share the client's.
    if not os.path.isabs(source):
        source = os.path.join(os.getcwd(), source)
    if not os.path.isfile(source):
        raise FileNotFoundError(errno.ENOENT, os.strerror(errno.ENOENT), source)
    target = os_real_path(target)
    # A target that is the source itself (a symlink, a hard link, another name)
    # would be replaced under the open connection. shutil.copy2 refused it too.
    if os.path.exists(target) and os.path.samefile(source, target):
        raise shutil.SameFileError(f"{source!r} and {target!r} are the same file")
    target_dir = os.path.dirname(target)
    # A short fixed prefix: the target name may already be near the name limit.
    fd, tmp = tempfile.mkstemp(prefix=".tg-session-copy-", suffix=".tmp", dir=target_dir)
    os.close(fd)
    try:
        # mode=rw: never create an empty database where the source is missing.
        src = sqlite3.connect(_sqlite_rw_uri(source), uri=True)
        try:
            dst = sqlite3.connect(tmp)
            try:
                src.backup(dst, progress=_give_up_after(COPY_LOCK_WAIT_SECONDS))
            finally:
                dst.close()
        finally:
            src.close()
        # Open before copystat: a read-only source (mode 0400) makes the copy
        # read-only too, and then it could no longer be opened for writing.
        # Windows needs write access to flush a file.
        with open(tmp, "rb+") as f:
            # Same metadata as shutil.copy2 gave the target: mode bits and times.
            shutil.copystat(source, tmp)
            os.fsync(f.fileno())
        os.replace(tmp, target)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    if os.name != "nt":
        dir_fd = os.open(target_dir, os.O_RDONLY)
        try:
            os.fsync(dir_fd)
        finally:
            os.close(dir_fd)


async def _copy_live_session_in_thread(source: str, target: str) -> None:
    """``copy_live_session`` in a worker thread, awaited to its end even if cancelled.

    The copy can wait up to ``COPY_LOCK_WAIT_SECONDS`` for a lock on the
    session. On the event-loop thread that wait would stop every other task of
    the loop: the listeners, the keepalive, the other accounts. A thread cannot
    be stopped, so a cancelled caller still waits for the copy to end before
    the cancellation goes on. The caller holds ``_connect_lock``, and no other
    task may touch the session files while the copy runs.
    """
    worker = asyncio.get_running_loop().run_in_executor(None, copy_live_session, source, target)
    cancelled = None
    while not worker.done():
        try:
            await asyncio.wait([worker])
        except asyncio.CancelledError as e:
            cancelled = e
    if cancelled is not None:
        if not worker.cancelled() and worker.exception() is not None:
            logger.warning(
                "A session copy failed after its caller was cancelled: %s", type(worker.exception()).__name__
            )
        raise cancelled
    worker.result()


class TelegramConnection:
    """
    Manages a single shared Telegram client connection.

    This solves the session lock conflict between listener and backup by
    ensuring only one TelegramClient instance exists and is shared.

    Usage (one connection per configured account):
        connection = TelegramConnection(config, account=config.accounts[0])
        await connection.connect()

        # Pass to backup and listener with that account's resolved row id
        backup = TelegramBackup(config, db, client=connection.client, account_id=row_id)
        listener = TelegramListener(config, db, client=connection.client, account_id=row_id)

        # Both use the same connection
        await backup.backup_all()  # Uses shared client
        await listener.run()       # Uses shared client
    """

    def __init__(self, config: Config, account: AccountConfig | None = None):
        """
        Initialize the connection manager.

        Args:
            config: Configuration object
            account: The account this connection belongs to (session file and
                API credentials). Defaults to ``config.accounts[0]``, which in a
                zero-config deployment is the account synthesized from the
                legacy TELEGRAM_* variables — same values this class read from
                ``config`` directly before v8.0.0.
        """
        self.config = config
        self.account = account if account is not None else config.accounts[0]
        config.validate_credentials()

        self._client: TelegramClient | None = None
        self._connected = False
        self._me = None
        # One healer at a time. The scheduler drives the listener watchdog and
        # the scheduled backup job on the SAME event loop, so either can reach
        # ensure_connected() while the other is suspended at an await. Without
        # this lock two coroutines could run the session-file backup/restore and
        # Telethon's connect() concurrently against a single session database.
        self._connect_lock = asyncio.Lock()

    @property
    def client(self) -> TelegramClient | None:
        """Get the TelegramClient instance."""
        return self._client

    @property
    def is_connected(self) -> bool:
        """Check if connected to Telegram."""
        return self._connected and self._client is not None

    @property
    def me(self):
        """Get the current user info (available after connect)."""
        return self._me

    @staticmethod
    def _session_has_auth(session_file: str) -> bool:
        """Check if a session file contains a non-empty auth_key (i.e. was once authenticated)."""
        try:
            if not os.path.isfile(session_file) or os.path.getsize(session_file) == 0:
                return False
            conn = sqlite3.connect(session_file)
            cur = conn.cursor()
            cur.execute("SELECT auth_key FROM sessions LIMIT 1")
            row = cur.fetchone()
            conn.close()
            return row is not None and row[0] and len(row[0]) > 0
        except Exception:
            return False

    async def connect(self) -> TelegramClient:
        """
        Connect to Telegram and authenticate.

        Session protection: Telethon's .connect() silently replaces the auth_key
        in the session DB via DH key exchange when the existing key is invalid
        server-side. This means a single failed connect permanently destroys the
        old auth_key. During crash-loops this is catastrophic — the authenticated
        session is replaced with a useless one on the first attempt.

        We guard against this with two backup tiers:
        - `.session.authenticated` — golden backup, only written after successful auth
        - `.session.bak` — pre-connect snapshot, written before every connect attempt

        On auth failure we restore from the golden backup first (known-good state),
        falling back to the pre-connect snapshot.

        Serialised by ``_connect_lock`` so two coroutines (a scheduled backup and
        the listener watchdog) can never run this session-file dance at once.

        Returns:
            The connected TelegramClient instance

        Raises:
            RuntimeError: If session is not authorized
        """
        async with self._connect_lock:
            return await self._connect_locked()

    async def _discard_client(self) -> None:
        """Tear the current client down so the next connect builds a fresh one.

        Only for the cases where reviving in place is *wrong*: Telethon reads the
        session's ``auth_key`` once, when the session object is constructed, so a
        client that already exists keeps using the old key no matter what we
        write to the session file. Restoring a backup file therefore only takes
        effect on a freshly constructed client.
        """
        client, self._client = self._client, None
        self._connected = False
        if client is None:
            return
        try:
            await client.disconnect()
        except Exception as e:
            logger.debug(f"Discarding client: {e}")

    async def _connect_locked(self) -> TelegramClient:
        """``connect()`` body. Caller must hold ``_connect_lock``."""
        if self._connected and self._client:
            logger.debug("Already connected to Telegram")
            return self._client

        logger.info("Connecting to Telegram...")
        logger.info(f"Using Telethon session database: {self.account.session_path}.session")

        # Before either backup tier below writes a file: a second process must
        # refuse here, not after it has overwritten the copies.
        hold_session_lock_for(self.account.session_path)

        session_file = self.account.session_path + ".session"
        snapshot_file = self.account.session_path + ".session.bak"
        golden_file = self.account.session_path + ".session.authenticated"

        # Tier 1: if the golden backup exists and the live session lost its auth,
        # restore BEFORE TelegramClient even touches the file.
        if os.path.isfile(golden_file) and not self._session_has_auth(session_file):
            if self._session_has_auth(golden_file):
                logger.warning("Session file has no auth — restoring from authenticated backup")
                # The restored auth_key only reaches Telethon through a NEW
                # session object, and the existing client still holds the file
                # open. Drop it before overwriting the file underneath it.
                await self._discard_client()
                shutil.copy2(golden_file, session_file)

        # Tier 2: snapshot the current state before TelegramClient can modify it.
        if self._session_has_auth(session_file):
            await _copy_live_session_in_thread(session_file, snapshot_file)

        # Revive the SAME client object whenever we still have one. Callers hold
        # `connection.client` across long awaits — a backup keeps the client it
        # was handed for the whole run, and the listener keeps one for the life
        # of its task — so swapping the object out from under them would strand
        # them on a disconnected client while the healthy one lives elsewhere,
        # and would put two TelegramClients on one session file. Telethon allows
        # connect() after disconnect() on the same instance (only log_out()
        # invalidates it), so healing in place is both safe for concurrent
        # holders and sufficient for #265, whose failure is a sender that gave up
        # and that only a fresh connect() call can revive.
        if self._client is None:
            self._client = TelegramClient(
                self.account.session_path,
                self.account.api_id,
                self.account.api_hash,
                **self.config.get_telegram_client_kwargs(),
            )
            # Read the saved update state before connect() overwrites it; only a
            # listener loads it (listener.connect(), after attaching). A revived
            # client keeps its in-memory state, so it is not re-read there.
            await remember_saved_state(self._client)
        else:
            logger.info("Reviving the existing Telegram client in place")

        # Enable WAL mode for session DB to handle concurrent access
        self._enable_wal_mode()

        # Connect to Telegram
        await self._client.connect()

        # Check authorization
        if not await self._client.is_user_authorized():
            # Drop the client too: the restore below rewrites the session file,
            # and only a client built afterwards can pick the restored key up.
            await self._discard_client()
            # Restore from the best available backup.
            # Golden backup is preferred (known-good); snapshot is the fallback.
            restored = False
            for backup in (golden_file, snapshot_file):
                if self._session_has_auth(backup):
                    logger.warning(f"Auth failed — restoring session from {os.path.basename(backup)}")
                    shutil.copy2(backup, session_file)
                    restored = True
                    break
            if restored:
                logger.info("Session restored. Will retry on next scheduler cycle.")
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

        self._me = await _call_with_flood_retry(self._client.get_me)
        self._connected = True

        # Auth succeeded — update the golden backup (known-good state).
        # Flush Telethon's WAL to ensure the file is complete before copying.
        try:
            if hasattr(self._client.session, "_conn") and self._client.session._conn:
                self._client.session._conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        except Exception:
            pass
        await _copy_live_session_in_thread(session_file, golden_file)

        # Deliberately anonymous: the account's name and phone are PII and must
        # not reach the logs (the same rule that keeps chat ids and message text
        # out). Which account authenticated is already confirmed at setup time.
        logger.info("Connected")

        return self._client

    def _enable_wal_mode(self) -> None:
        """Enable WAL mode on the SQLite session database for better concurrency."""
        try:
            if hasattr(self._client.session, "_conn"):
                if self._client.session._conn:
                    self._client.session._conn.execute("PRAGMA journal_mode=WAL")
                    self._client.session._conn.execute("PRAGMA busy_timeout=30000")
                    logger.info("Enabled WAL mode for Telethon session database")
        except Exception as e:
            logger.warning(f"Could not enable WAL mode for session DB: {e}")

    async def disconnect(self) -> None:
        """
        Disconnect from Telegram gracefully.

        Note: Telethon has a known issue (LonamiWebs/Telethon#782) where internal
        tasks (_send_loop, _recv_loop) aren't properly cancelled on disconnect,
        causing "Task was destroyed but it is pending" warnings. These are harmless
        and don't affect functionality.

        Takes the connect lock: a scheduled backup job can still be in
        ensure_connected() while the process is tearing down, and tearing the
        client down mid-connect is the interleaving this lock exists to prevent.
        """
        async with self._connect_lock:
            await self._disconnect_locked()

    async def _disconnect_locked(self) -> None:
        """``disconnect()`` body. Caller must hold ``_connect_lock``."""
        if self._client and self._connected:
            try:
                await self._client.disconnect()
                # Small delay to allow internal task cleanup
                await asyncio.sleep(0.5)
            except Exception as e:
                # Log but don't fail - disconnect errors during shutdown are expected
                logger.debug(f"Disconnect cleanup: {e}")
            finally:
                self._connected = False
                logger.info("Disconnected from Telegram")

    async def ensure_connected(self) -> TelegramClient:
        """
        Ensure the client is connected, reconnecting if necessary.

        Concurrency contract (both halves matter — see ``_connect_locked``):

        - Healing happens IN PLACE. The object returned is the one this
          connection already owned, so a backup suspended mid-call keeps a
          reference that heals with it instead of going stale.
        - Healing is SERIALISED by ``_connect_lock``. The listener watchdog and
          a scheduled backup share an event loop; without the lock both could be
          inside connect() at once, on one session database.

        Returns:
            The connected TelegramClient instance
        """
        async with self._connect_lock:
            if not self.is_connected:
                return await self._connect_locked()

            # Check if connection is still alive
            try:
                if not self._client.is_connected():
                    logger.warning("Connection lost, reconnecting...")
                    await self._client.connect()
                    self._me = await _call_with_flood_retry(self._client.get_me)
                    logger.info("Reconnected")
            except Exception as e:
                logger.warning(f"Connection check failed: {e}, reconnecting...")
                self._connected = False
                if self._client:
                    try:
                        await self._client.disconnect()
                    except Exception:
                        pass
                await self._connect_locked()

            return self._client

    async def __aenter__(self) -> TelegramConnection:
        """Async context manager entry."""
        await self.connect()
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        """Async context manager exit."""
        await self.disconnect()
