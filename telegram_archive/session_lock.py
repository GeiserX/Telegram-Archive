"""One Telegram Archive process at a time on a session directory.

Two processes that write one Telethon session can lose or corrupt the login. A
process that opens the session first takes an exclusive, non-blocking OS lock
on ``<session dir>/.tg-archive.lock`` and keeps it until it exits. The kernel
releases the lock when the process dies, so a stale lock cannot exist. The file
is never a PID or presence file: only the lock on it means something, and the
file itself is left in place.

The lock is the same one Rust's ``std::fs::File::try_lock()`` takes, so other
programs can check it: ``flock(LOCK_EX | LOCK_NB)`` on POSIX, and on Windows
``LockFileEx(LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)`` on bytes 0
to 2**64 - 1. BSD ``flock`` belongs to the open file description, so another
open and close of the file in this process does not drop it, unlike ``lockf``.

A filesystem that cannot lock (some network mounts) gets one warning, and the
process runs without the lock. The lock never stops a start for that reason.
"""

import logging
import os

logger = logging.getLogger(__name__)

LOCK_FILE_NAME = ".tg-archive.lock"

HELD_MESSAGE = (
    "Another Telegram Archive process is using this session directory (SESSION_DIR). "
    "Two processes on one Telegram session can lose the login, so this one stops. "
    "Stop the other process first. With Docker Compose: docker compose stop telegram-backup"
)

# Lock file path -> open descriptor, kept open for the life of the process.
_held: dict[str, int] = {}
# Lock file paths where locking is not possible; warned about once.
_unavailable: set[str] = set()


class SessionLockHeld(RuntimeError):
    """Another process holds the session lock."""


if os.name == "nt":
    import ctypes
    import msvcrt
    from ctypes import wintypes

    _LOCKFILE_FAIL_IMMEDIATELY = 0x00000001
    _LOCKFILE_EXCLUSIVE_LOCK = 0x00000002
    _ERROR_LOCK_VIOLATION = 33

    class _OVERLAPPED(ctypes.Structure):
        _fields_ = [
            ("Internal", ctypes.c_size_t),
            ("InternalHigh", ctypes.c_size_t),
            ("Offset", wintypes.DWORD),
            ("OffsetHigh", wintypes.DWORD),
            ("hEvent", wintypes.HANDLE),
        ]

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _LockFileEx = _kernel32.LockFileEx
    _LockFileEx.restype = wintypes.BOOL
    _LockFileEx.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.POINTER(_OVERLAPPED),
    ]

    def _try_lock(fd: int) -> None:
        handle = msvcrt.get_osfhandle(fd)
        overlapped = _OVERLAPPED()  # zeroed: the range starts at byte 0
        ok = _LockFileEx(
            handle,
            _LOCKFILE_EXCLUSIVE_LOCK | _LOCKFILE_FAIL_IMMEDIATELY,
            0,
            0xFFFFFFFF,
            0xFFFFFFFF,
            ctypes.byref(overlapped),
        )
        if not ok:
            err = ctypes.get_last_error()
            if err == _ERROR_LOCK_VIOLATION:
                raise BlockingIOError(err, "the session lock is held by another process")
            raise ctypes.WinError(err)

else:
    import fcntl

    def _try_lock(fd: int) -> None:
        # BlockingIOError when another open file description holds it.
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)


def hold_session_lock(session_dir: str) -> bool:
    """Take the session lock for the rest of this process's life.

    Returns True when this process holds the lock, and False when the
    filesystem cannot lock (after one warning). Raises ``SessionLockHeld`` when
    another process holds it. A second call in the same process is a no-op.
    """
    path = os.path.join(os.path.abspath(session_dir), LOCK_FILE_NAME)
    if path in _held:
        return True
    if path in _unavailable:
        return False
    try:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
    except OSError as e:
        return _warn_unavailable(path, e)
    try:
        _try_lock(fd)
    except BlockingIOError:
        os.close(fd)
        raise SessionLockHeld(HELD_MESSAGE) from None
    except OSError as e:
        os.close(fd)
        return _warn_unavailable(path, e)
    _held[path] = fd
    return True


def hold_session_lock_or_exit(session_dir: str) -> None:
    """``hold_session_lock`` for an entry point: refuse to start when it is held."""
    try:
        hold_session_lock(session_dir)
    except SessionLockHeld as e:
        logger.error(str(e))
        raise SystemExit(1) from None


def _warn_unavailable(path: str, error: OSError) -> bool:
    _unavailable.add(path)
    logger.warning(
        "Could not lock the session directory (%s: %s). Running without the lock: "
        "make sure no other Telegram Archive process uses this session.",
        type(error).__name__,
        error.strerror or error,
    )
    return False
