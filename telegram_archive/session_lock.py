"""One Telegram Archive process at a time on a session folder.

Two processes that write one Telethon session can lose or corrupt the login. A
process that opens a session first takes an exclusive, non-blocking OS lock on
``.tg-archive.lock`` in the folder that holds the ``.session`` file, and keeps
it until it exits. That folder is ``SESSION_DIR``, or a subfolder of it when
``SESSION_NAME`` names one, taken as its real path: symlinks are followed before
``..``, as the operating system does when it opens the file (on Windows ``..``
is lexical, and so is the real path). The kernel releases the lock when the
process dies, so a stale lock cannot exist. The file is never a PID or presence
file: only the lock on it means something, and the file itself is left in place.

The lock is the same one Rust's ``std::fs::File::try_lock()`` takes, so other
programs can check it: ``flock(LOCK_EX | LOCK_NB)`` on POSIX, and on Windows
``LockFileEx(LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)`` on bytes 0
to 2**64 - 1. BSD ``flock`` belongs to the open file description, so another
open and close of the file in this process does not drop it, unlike ``lockf``.

A filesystem that cannot lock (some network mounts) gets one warning, and the
process runs without the lock. Each later call tries again, because ``ENOLCK``
can also be a passing shortage of kernel lock records. Any other error, such as
a lock file this user cannot open, stops the start: running beside a holder is
what the lock is for.

Limits:

- A child made with a bare ``fork()`` shares the lock, and keeps it if it
  outlives its parent. Telegram Archive starts its helpers with ``exec``, and
  the lock's descriptor is not inherited across ``exec``.
- Deleting the lock file while a process holds it leaves that lock on a file
  no other process can find. Leave the file in place.
- On Windows a file ID can be missing or unstable (FAT, some network shares).
  Two names for one folder may then not be known as one folder.
- Volume GUID paths and verbatim ``\\\\?\\`` paths are not supported.
"""

import errno
import logging
import os
import threading
from collections.abc import Iterable

from .fs_paths import os_real_path

logger = logging.getLogger(__name__)

LOCK_FILE_NAME = ".tg-archive.lock"

HELD_MESSAGE = (
    "Another Telegram Archive process is using the session folder {folder}. "
    "Two processes on one Telegram session can lose the login, so this one stops. "
    "Stop the other process first. With Docker Compose: docker compose stop telegram-backup"
)

ERROR_MESSAGE = (
    "Could not take the session lock {path} ({error}). This process stops instead of "
    "running without it. Check that this user can read and write the session folder {folder}."
)

# Errors that mean the filesystem cannot lock at all. Only these let a process
# run without the lock.
_UNSUPPORTED_ERRNOS = {
    code for code in (errno.ENOLCK, errno.EOPNOTSUPP, getattr(errno, "ENOTSUP", None), errno.ENOSYS) if code
}
# Windows: ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED.
_UNSUPPORTED_WINERRORS = {1, 50}

# Lock folder identity -> open descriptor, kept open for the life of the process.
# The identity, not the path text: an alias, a symlink or another letter case
# names the same folder, and a second lock on it would refuse this process.
_held: dict[tuple, int] = {}
# Lock folder identities whose filesystem could not lock; warned about once.
# Not a decision: every call tries again (ENOLCK can be a passing shortage).
_warned: set[tuple] = set()
# One thread at a time through the lookup, the attempt and the record, or two
# threads could both miss _held and the second would refuse its own process.
_state_lock = threading.Lock()


class SessionLockError(RuntimeError):
    """The session lock could not be taken, so the session must not be opened."""


class SessionLockHeld(SessionLockError):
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


def session_lock_dir(session_path: str) -> str:
    """The folder that holds ``<session_path>.session``, where its lock lives.

    ``session_path`` is the Telethon session path (``AccountConfig.session_path``).
    The folder is the real one, resolved the way the operating system opens the
    file: symlinks first, then ``..``.
    """
    session_file = session_path if session_path.endswith(".session") else session_path + ".session"
    return os.path.dirname(os_real_path(session_file))


def hold_session_lock(lock_dir: str) -> bool:
    """Take the lock in ``lock_dir`` for the rest of this process's life.

    Returns True when this process holds the lock, and False when the
    filesystem cannot lock (after one warning). Raises ``SessionLockHeld`` when
    another process holds it and ``SessionLockError`` when the lock file cannot
    be used for any other reason. A second call in the same process is a no-op.
    """
    folder = os_real_path(lock_dir)
    path = os.path.join(folder, LOCK_FILE_NAME)
    with _state_lock:
        try:
            os.makedirs(folder, exist_ok=True)
            key = _folder_key(folder)
        except OSError as e:
            raise _lock_error(path, folder, e) from e
        if key in _held:
            return True
        try:
            fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
        except OSError as e:
            raise _lock_error(path, folder, e) from e
        try:
            _try_lock(fd)
        except BlockingIOError:
            os.close(fd)
            raise SessionLockHeld(HELD_MESSAGE.format(folder=folder)) from None
        except OSError as e:
            os.close(fd)
            if _locking_unsupported(e):
                return _warn_unavailable(key, e)
            raise _lock_error(path, folder, e) from e
        _held[key] = fd
        return True


def hold_session_lock_for(session_path: str) -> bool:
    """``hold_session_lock`` for the folder of a Telethon session path."""
    return hold_session_lock(session_lock_dir(session_path))


def hold_session_locks_or_exit(session_paths: Iterable[str]) -> None:
    """Lock every session an entry point will open, or refuse to start."""
    try:
        for session_path in session_paths:
            hold_session_lock_for(session_path)
    except SessionLockError as e:
        logger.error(str(e))
        raise SystemExit(1) from None


def _folder_key(folder: str) -> tuple:
    """The folder's identity: device and inode (the file ID on Windows)."""
    st = os.stat(folder)
    if st.st_ino:
        return ("inode", st.st_dev, st.st_ino)
    return ("path", os.path.normcase(folder))


def _locking_unsupported(error: OSError) -> bool:
    winerror = getattr(error, "winerror", None)
    if winerror is not None:
        return winerror in _UNSUPPORTED_WINERRORS
    return error.errno in _UNSUPPORTED_ERRNOS


def _lock_error(path: str, folder: str, error: OSError) -> SessionLockError:
    reason = f"{type(error).__name__}: {error.strerror or error}"
    return SessionLockError(ERROR_MESSAGE.format(path=path, error=reason, folder=folder))


def _warn_unavailable(key: tuple, error: OSError) -> bool:
    if key in _warned:
        return False
    _warned.add(key)
    logger.warning(
        "Could not lock the session folder (%s: %s). Running without the lock: "
        "make sure no other Telegram Archive process uses this session.",
        type(error).__name__,
        error.strerror or error,
    )
    return False
