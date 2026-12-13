"""The session copies (.session.bak, .session.authenticated) of a live session.

The running client keeps its Telethon session open in WAL mode, so a plain file
copy loses data in two ways. These tests cover both, with synthetic data only.
"""

import asyncio
import faulthandler
import os
import shutil
import signal
import sqlite3
import stat
import subprocess
import sys
import textwrap
import threading
import time
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from telegram_archive import connection
from telegram_archive.connection import _sqlite_rw_uri, copy_live_session

FAKE_KEY = b"\x01" * 256

# A Python interpreter whose SQLite library closes the session in a second
# process. The second test needs one whose SQLite removes -wal when it thinks it
# is the last user (seen with 3.45.1, 3.46.1 and 3.47.2). CI sets this to a
# Python linked against such a version; elsewhere the test skips with a reason.
CLOSER_ENV = "TG_ARCHIVE_TEST_CLOSER_PYTHON"

# A copy that waits for ever on a lock must fail the run with every thread's
# stack, not hold the CI job for hours.
HANG_SECONDS = 120


@pytest.fixture(autouse=True)
def _fail_a_hang_fast(request):
    capture = request.config.pluginmanager.getplugin("capturemanager")

    def hung():
        # Out of pytest's capture first, or the stack goes to a file nobody reads.
        if capture is not None:
            capture.suspend_global_capture(in_=True)
        sys.stderr.write(f"\n{request.node.nodeid} ran for {HANG_SECONDS} s. Every thread's stack:\n")
        sys.stderr.flush()
        faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
        sys.stderr.flush()
        if os.name == "nt":
            os.kill(os.getpid(), signal.SIGTERM)  # TerminateProcess: no DLL shutdown
        os._exit(1)

    watchdog = threading.Timer(HANG_SECONDS, hung)
    watchdog.daemon = True
    watchdog.start()
    yield
    watchdog.cancel()


def _make_live_session(path):
    """A session database in WAL mode with one committed row still in -wal."""
    conn = sqlite3.connect(path, isolation_level=None)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA wal_autocheckpoint=0")
    conn.execute("CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, auth_key BLOB)")
    conn.execute("INSERT INTO sessions VALUES (2, ?)", (FAKE_KEY,))
    return conn


def _rows(path):
    conn = sqlite3.connect(path)
    try:
        return conn.execute("SELECT dc_id, auth_key FROM sessions ORDER BY dc_id").fetchall()
    finally:
        conn.close()


def test_copy_includes_a_commit_still_in_wal(tmp_path):
    live = str(tmp_path / "account.session")
    holder = _make_live_session(live)
    try:
        assert os.path.getsize(live + "-wal") > 0, "the commit must still be in -wal for this test"
        target = str(tmp_path / "account.session.bak")

        copy_live_session(live, target)

        assert _rows(target) == [(2, FAKE_KEY)]
        # The live session is still usable by its holder afterwards.
        holder.execute("INSERT INTO sessions VALUES (4, ?)", (FAKE_KEY,))
    finally:
        holder.close()
    assert [r[0] for r in _rows(live)] == [2, 4]


def test_copy_replaces_the_target_and_leaves_no_temporary_file(tmp_path):
    live = str(tmp_path / "account.session")
    holder = _make_live_session(live)
    try:
        os.chmod(live, 0o600)
        target = str(tmp_path / "account.session.authenticated")
        with open(target, "wb") as f:
            f.write(b"an older copy")

        copy_live_session(live, target)

        assert _rows(target) == [(2, FAKE_KEY)]
        if os.name != "nt":
            assert stat.S_IMODE(os.stat(target).st_mode) == 0o600
        assert not [n for n in os.listdir(tmp_path) if n.endswith(".tmp")]
    finally:
        holder.close()


@pytest.mark.skipif(os.name == "nt", reason="Windows limits the whole path, not one name")
def test_a_target_name_near_the_name_limit_works(tmp_path):
    # 245 bytes: valid on a filesystem with a 255-byte name limit, and so is its
    # -wal file, but a temporary name made from it would be too long.
    live = str(tmp_path / ("a" * 223 + ".session"))
    holder = _make_live_session(live)
    try:
        target = live + ".authenticated"
        assert len(os.path.basename(target)) == 245

        copy_live_session(live, target)

        assert _rows(target) == [(2, FAKE_KEY)]
    finally:
        holder.close()


def test_a_missing_source_raises_and_creates_nothing(tmp_path):
    missing = str(tmp_path / "missing.session")
    target = str(tmp_path / "missing.session.bak")

    with pytest.raises(FileNotFoundError):
        copy_live_session(missing, target)

    assert os.listdir(tmp_path) == []


def _link_dir(link, target):
    """A directory symlink; on Windows without the symlink right, a junction."""
    try:
        os.symlink(target, link, target_is_directory=True)
    except OSError:
        if os.name != "nt":
            raise
        import _winapi

        _winapi.CreateJunction(str(target), str(link))


def _session_with_key(path, key):
    conn = sqlite3.connect(path)
    conn.execute("CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, auth_key BLOB)")
    conn.execute("INSERT INTO sessions VALUES (2, ?)", (key,))
    conn.commit()
    conn.close()


def test_a_path_through_a_symlink_and_dotdot_copies_the_file_the_os_opens(tmp_path):
    # Two different sessions. POSIX follows link first, so link/.. is other/;
    # Windows drops ".." first, so there it is tmp_path. Either way the copy
    # must be the database that SQLite (and Telethon) open through that path.
    (tmp_path / "other" / "child").mkdir(parents=True)
    _session_with_key(str(tmp_path / "account.session"), b"\x01" * 16)
    _session_with_key(str(tmp_path / "other" / "account.session"), b"\x02" * 16)
    _link_dir(tmp_path / "link", tmp_path / "other" / "child")
    through_link = os.path.join(str(tmp_path), "link", "..")
    source = os.path.join(through_link, "account.session")
    target = os.path.join(through_link, "account.session.bak")
    truth = _rows(source)
    if os.name != "nt":
        assert truth == _rows(str(tmp_path / "other" / "account.session"))

    copy_live_session(source, target)

    assert _rows(target) == truth
    leftovers = [name for name in os.listdir(tmp_path) + os.listdir(tmp_path / "other") if name.endswith(".tmp")]
    assert leftovers == []


def test_a_session_opened_through_a_linked_folder_is_copied_by_that_name(tmp_path):
    # The client opens the session through a linked folder (a junction on
    # Windows without the symlink right); the copy is given the same name.
    (tmp_path / "real").mkdir()
    _link_dir(tmp_path / "link", tmp_path / "real")
    live = str(tmp_path / "link" / "account.session")
    holder = _make_live_session(live)
    try:
        copy_live_session(live, str(tmp_path / "account.session.bak"))
        assert _rows(str(tmp_path / "account.session.bak")) == [(2, FAKE_KEY)]
        holder.execute("INSERT INTO sessions VALUES (4, ?)", (FAKE_KEY,))
    finally:
        holder.close()
    assert [r[0] for r in _rows(str(tmp_path / "real" / "account.session"))] == [2, 4]


def test_a_session_locked_longer_than_the_wait_fails_instead_of_hanging(tmp_path, monkeypatch):
    # Connection.backup() retries a busy source with no limit. A writer that
    # never lets go (here an exclusive transaction in rollback-journal mode)
    # must end the copy with an error, not hold it for ever.
    monkeypatch.setattr(connection, "COPY_LOCK_WAIT_SECONDS", 1.0)
    live = str(tmp_path / "account.session")
    holder = sqlite3.connect(live, isolation_level=None)
    holder.execute("CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, auth_key BLOB)")
    holder.execute("INSERT INTO sessions VALUES (2, ?)", (FAKE_KEY,))
    holder.execute("BEGIN EXCLUSIVE")
    target = tmp_path / "account.session.bak"
    try:
        with pytest.raises(sqlite3.OperationalError, match="stayed locked"):
            copy_live_session(live, str(target))
    finally:
        holder.execute("ROLLBACK")
        holder.close()
    assert not target.exists()
    assert [name for name in os.listdir(tmp_path) if name.endswith(".tmp")] == []


@pytest.mark.skipif(
    os.name == "nt" or os.geteuid() == 0,
    reason="Windows has no 0400 mode bits, and root opens a read-only file for writing anyway",
)
def test_a_read_only_session_is_still_copied(tmp_path):
    # The running client keeps writing a session whose mode became 0400. The
    # copy gets the same mode, and must still be written and flushed.
    live = str(tmp_path / "account.session")
    holder = _make_live_session(live)
    try:
        os.chmod(live, 0o400)
        target = str(tmp_path / "account.session.bak")

        copy_live_session(live, target)

        assert _rows(target) == [(2, FAKE_KEY)]
        assert stat.S_IMODE(os.stat(target).st_mode) == 0o400
        assert [name for name in os.listdir(tmp_path) if name.endswith(".tmp")] == []
    finally:
        holder.close()


# The lock on the session in the two tests below is let go this long after the
# connect starts. Long enough for a blocked event loop to show, short for CI.
LOCK_HELD_SECONDS = 1.0


def _locked_session_connection(tmp_path, on_release=lambda: None):
    """A TelegramConnection whose session an exclusive writer holds for LOCK_HELD_SECONDS.

    The writer uses rollback-journal mode, where it blocks every reader, so the
    first copy in connect() waits for it. Returns the connection, the timer that
    ends the lock, and an Event that is set when the lock ends. ``on_release``
    runs in the timer thread right after the lock ends.
    """
    live = str(tmp_path / "account.session")
    holder = sqlite3.connect(live, isolation_level=None, check_same_thread=False)
    holder.execute("CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, auth_key BLOB)")
    holder.execute("INSERT INTO sessions VALUES (2, ?)", (FAKE_KEY,))
    holder.execute("BEGIN EXCLUSIVE")
    released = threading.Event()

    def release():
        holder.execute("ROLLBACK")
        holder.close()
        on_release()
        released.set()

    account = MagicMock()
    account.session_path = str(tmp_path / "account")
    config = MagicMock()
    config.get_telegram_client_kwargs.return_value = {}
    conn = connection.TelegramConnection(config, account=account)
    return conn, threading.Timer(LOCK_HELD_SECONDS, release), released


def _authorized_client():
    client = AsyncMock()
    client.is_user_authorized = AsyncMock(return_value=True)
    client.get_me = AsyncMock(return_value=MagicMock())
    client.session = MagicMock()
    client.session._conn = None
    return client


def _connect_patches():
    return (
        patch("telegram_archive.connection.TelegramClient", return_value=_authorized_client()),
        patch("telegram_archive.connection.hold_session_lock_for"),
        # The pre-check reads the session and would itself wait for the lock.
        patch.object(connection.TelegramConnection, "_session_has_auth", return_value=True),
    )


async def test_the_event_loop_keeps_running_while_a_copy_waits_for_a_lock(tmp_path):
    ticks = 0
    ticks_at_release = []
    conn, unlock, released = _locked_session_connection(tmp_path, lambda: ticks_at_release.append(ticks))

    async def ticker():
        nonlocal ticks
        while True:
            ticks += 1
            await asyncio.sleep(0.02)

    p1, p2, p3 = _connect_patches()
    with p1, p2, p3:
        ticking = asyncio.create_task(ticker())
        await asyncio.sleep(0)
        started = ticks
        unlock.start()
        try:
            await conn.connect()
        finally:
            unlock.join()  # never leave the lock held: a waiting copy would sit out its full wait
            ticking.cancel()

    assert released.is_set()
    assert _rows(str(tmp_path / "account.session.bak")) == [(2, FAKE_KEY)]
    # About LOCK_HELD_SECONDS / 0.02 = 50 ticks when the loop runs. A copy on
    # the loop thread stops the ticker for the whole wait.
    assert ticks_at_release[0] - started >= 10


async def test_a_cancelled_connect_holds_its_lock_until_the_copy_ends(tmp_path):
    conn, unlock, released = _locked_session_connection(tmp_path)
    p1, p2, p3 = _connect_patches()
    with p1, p2, p3:
        unlock.start()
        try:
            connecting = asyncio.create_task(conn.connect())
            # Let the connect reach the copy, which now waits for the lock.
            deadline = time.monotonic() + LOCK_HELD_SECONDS / 2
            while not conn._connect_lock.locked() and time.monotonic() < deadline:
                await asyncio.sleep(0.01)
            await asyncio.sleep(0.2)
            assert not released.is_set()
            connecting.cancel()
            with pytest.raises(asyncio.CancelledError):
                await connecting
            # The copy thread could not be stopped, so the cancellation waited for it.
            assert released.is_set()
            assert not conn._connect_lock.locked()
        finally:
            unlock.join()  # never leave the lock held: a waiting copy would sit out its full wait
    assert [name for name in os.listdir(tmp_path) if name.endswith(".tmp")] == []


def _link_file(link, target):
    """A file symlink; on Windows without the symlink right, a hard link."""
    try:
        os.symlink(target, link)
    except OSError:
        if os.name != "nt":
            raise
        os.link(target, link)


def test_a_target_that_is_the_live_session_refuses_and_loses_nothing(tmp_path):
    live = str(tmp_path / "account.session")
    holder = _make_live_session(live)
    try:
        backup = str(tmp_path / "account.session.bak")
        _link_file(backup, live)

        try:
            copy_live_session(live, backup)
        except shutil.SameFileError:
            refused = True
        else:
            refused = False

        # The holder still writes the file everyone else opens. A checkpoint
        # moves the commit from -wal into the database file the holder has open.
        holder.execute("INSERT INTO sessions VALUES (4, ?)", (FAKE_KEY,))
        holder.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    finally:
        holder.close()
    assert [r[0] for r in _rows(live)] == [2, 4]
    assert refused
    assert [name for name in os.listdir(tmp_path) if name.endswith(".tmp")] == []


def test_a_target_symlink_gets_the_copy_at_its_file_and_stays_a_link(tmp_path):
    live = str(tmp_path / "account.session")
    holder = _make_live_session(live)
    try:
        elsewhere = tmp_path / "elsewhere"
        elsewhere.mkdir()
        real_backup = elsewhere / "real.bak"
        real_backup.write_bytes(b"an older backup")
        backup = str(tmp_path / "account.session.bak")
        try:
            os.symlink(str(real_backup), backup)
        except OSError as e:
            pytest.skip(f"this user cannot create a file symlink here: {e}")

        copy_live_session(live, backup)

        assert os.path.islink(backup)
        assert _rows(str(real_backup)) == [(2, FAKE_KEY)]
    finally:
        holder.close()
    leftovers = [name for name in os.listdir(tmp_path) + os.listdir(elsewhere) if name.endswith(".tmp")]
    assert leftovers == []


@pytest.mark.parametrize(
    ("path", "windows", "uri"),
    [
        ("/data/session/a b#?%.session", False, "file:///data/session/a%20b%23%3F%25.session?mode=rw"),
        ("C:\\data\\x.session", True, "file:///C:/data/x.session?mode=rw"),
        ("\\\\nas\\share\\x.session", True, "file:////nas/share/x.session?mode=rw"),
        ("\\\\?\\UNC\\nas\\share\\x.session", True, "file:////nas/share/x.session?mode=rw"),
        ("\\\\?\\C:\\data\\x.session", True, "file:///C:/data/x.session?mode=rw"),
    ],
)
def test_the_source_uri_has_no_authority(path, windows, uri):
    assert _sqlite_rw_uri(path, windows=windows) == uri


def _admin_share(tmp_path):
    """``tmp_path`` as a UNC path through this machine's administrative share."""
    drive, rest = os.path.splitdrive(str(tmp_path))
    unc_dir = "\\\\localhost\\" + drive.rstrip(":") + "$" + rest
    if not os.path.isdir(unc_dir):
        pytest.skip(f"the administrative share {unc_dir!r} is not reachable here")
    return unc_dir


@pytest.mark.skipif(os.name != "nt", reason="UNC paths exist only on Windows")
def test_a_windows_unc_path_works(tmp_path):
    # As in use: the client and the copy both open the session by its UNC path.
    # One process holding the session by its local path and opening it again
    # through this UNC path is not supported: on Windows closing the UNC
    # connection then blocked in the kernel, and even TerminateProcess waited.
    unc_dir = _admin_share(tmp_path)
    live = unc_dir + "\\account.session"
    holder = _make_live_session(live)
    try:
        copy_live_session(live, unc_dir + "\\account.session.bak")
        assert _rows(str(tmp_path / "account.session.bak")) == [(2, FAKE_KEY)]
    finally:
        holder.close()


# The holder runs in its own process, as the backup does: it copies its own open
# session, a second process opens and closes the session, the holder commits once
# more and is killed before it can close cleanly.
_HOLDER = textwrap.dedent(
    """
    import os, shutil, sqlite3, subprocess, sys
    from telegram_archive.connection import copy_live_session

    live, target, copier, closer = sys.argv[1:5]
    conn = sqlite3.connect(live, isolation_level=None)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, auth_key BLOB)")
    conn.execute("INSERT INTO sessions VALUES (2, ?)", (b"\\x01" * 256,))
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    if copier == "file-copy":
        shutil.copy2(live, target)
    else:
        copy_live_session(live, target)
    subprocess.run(
        [closer, "-c", "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.execute('SELECT count(*) FROM sessions').fetchall(); c.close()", live],
        check=True,
    )
    conn.execute("INSERT INTO sessions VALUES (4, ?)", (b"\\x01" * 256,))
    os._exit(0)
    """
)


def _closer_python():
    configured = os.environ.get(CLOSER_ENV)
    if configured:
        return configured, True
    if os.path.exists("/usr/bin/python3"):
        return "/usr/bin/python3", False
    return None, False


def _sqlite_version_of(python):
    out = subprocess.run(
        [python, "-c", "import sqlite3; print(sqlite3.sqlite_version)"],
        check=True,
        capture_output=True,
        text=True,
    )
    return out.stdout.strip()


def _commits_after_kill(tmp_path, copier, closer):
    run_dir = tmp_path / copier
    run_dir.mkdir()
    live = str(run_dir / "account.session")
    subprocess.run(
        [sys.executable, "-c", _HOLDER, live, live + ".authenticated", copier, closer],
        check=True,
        cwd=os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    )
    return [r[0] for r in _rows(live)]


@pytest.mark.skipif(os.name == "nt", reason="POSIX lock semantics; Windows locks are per handle")
def test_copy_keeps_the_holders_locks_so_a_later_commit_survives_a_kill(tmp_path):
    closer, required = _closer_python()
    if closer is None:
        pytest.skip(f"no second Python to close the session; set {CLOSER_ENV}")
    version = _sqlite_version_of(closer)

    # Control: the plain file copy must lose the last commit with this closer,
    # or the closer's SQLite keeps -wal and the test proves nothing.
    if _commits_after_kill(tmp_path, "file-copy", closer) == [2, 4]:
        message = f"SQLite {version} in the closing process keeps -wal, so the old file copy loses nothing here"
        if required:
            pytest.fail(message)
        pytest.skip(message)

    assert _commits_after_kill(tmp_path, "backup-api", closer) == [2, 4], (
        f"the last commit was lost with SQLite {version} in the closing process"
    )
