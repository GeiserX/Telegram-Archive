"""The lifetime lock on the session directory (``.tg-archive.lock``).

The holders and probes run in their own processes: a lock taken inside the test
process would stay held by it. Synthetic paths and credentials only.
"""

import errno
import logging
import os
import re
import shutil
import subprocess
import sys
import textwrap
import time

import pytest

from telegram_archive import session_lock

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# Takes the lock, then opens and closes the lock file twice in the same
# process (with os.open and with open()). With BSD flock that does not drop the
# lock; with lockf/F_SETLK it would. Holds until stdin closes.
_HOLDER = textwrap.dedent(
    """
    import os, sys
    from telegram_archive.session_lock import LOCK_FILE_NAME, hold_session_lock
    session_dir = sys.argv[1]
    print(hold_session_lock(session_dir), flush=True)
    print(hold_session_lock(session_dir), flush=True)
    path = os.path.join(session_dir, LOCK_FILE_NAME)
    os.close(os.open(path, os.O_RDWR))
    open(path, "rb").close()
    print("ready", flush=True)
    sys.stdin.read()
    """
)

_PROBE = textwrap.dedent(
    """
    import sys
    from telegram_archive.session_lock import SessionLockHeld, hold_session_lock
    try:
        hold_session_lock(sys.argv[1])
    except SessionLockHeld:
        print("held")
    else:
        print("free")
    """
)


def _env(tmp_path, session_dir, **extra):
    env = dict(
        os.environ,
        SESSION_DIR=session_dir,
        BACKUP_PATH=str(tmp_path / "backups"),
        DATABASE_DIR=str(tmp_path / "db"),
        TELEGRAM_API_ID="12345",
        TELEGRAM_API_HASH="0123456789abcdef0123456789abcdef",
        TELEGRAM_PHONE="+15550100",
    )
    for name in ("DATABASE_URL", "DB_TYPE", "SESSION_NAME"):
        env.pop(name, None)
    # Keep the synthetic single account: drop a developer's own accounts, and
    # stop config.py's load_dotenv() from reading a local .env back in.
    for name in [key for key in env if key.startswith("TG_ACCOUNT_")]:
        del env[name]
    env["PYTHON_DOTENV_DISABLED"] = "1"
    env.update(extra)
    return env


def _python(code, *args, **kwargs):
    return subprocess.Popen(
        [sys.executable, "-c", code, *args],
        cwd=REPO_ROOT,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        **kwargs,
    )


def _start_holder(session_dir):
    holder = _python(_HOLDER, session_dir)
    lines = [holder.stdout.readline().strip() for _ in range(3)]
    assert lines == ["True", "True", "ready"], (lines, holder.stderr.read() if holder.poll() is not None else "")
    return holder


def _stop(proc):
    if proc.poll() is None:
        proc.stdin.close()
        proc.wait(timeout=30)


def _probe(session_dir):
    out = subprocess.run(
        [sys.executable, "-c", _PROBE, session_dir],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    return out.stdout.strip()


def _eventually(check, expected):
    """Windows may release a dead process's locks a moment after it exits."""
    deadline = time.monotonic() + 15
    while True:
        result = check()
        if result == expected or time.monotonic() > deadline:
            return result
        time.sleep(0.2)


def test_the_lock_is_held_for_the_holders_lifetime(tmp_path):
    session_dir = str(tmp_path / "session")
    holder = _start_holder(session_dir)
    try:
        assert _probe(session_dir) == "held"
        assert _probe(session_dir) == "held"
    finally:
        _stop(holder)
    # A clean exit releases it too; the lock file stays and means nothing.
    assert os.path.exists(os.path.join(session_dir, session_lock.LOCK_FILE_NAME))
    assert _eventually(lambda: _probe(session_dir), "free") == "free"


def test_the_lock_is_released_when_the_holder_is_killed(tmp_path):
    session_dir = str(tmp_path / "session")
    holder = _start_holder(session_dir)
    try:
        assert _probe(session_dir) == "held"
        holder.kill()  # SIGKILL on POSIX, TerminateProcess on Windows
        holder.wait(timeout=30)
        assert _eventually(lambda: _probe(session_dir), "free") == "free"
    finally:
        _stop(holder)


@pytest.mark.parametrize(
    "command",
    [
        ["schedule"],
        ["backup"],
        ["fill-gaps"],
        ["backfill-topics", "-c", "-1001234567890"],
        ["auth"],
    ],
    ids=lambda command: command[0],
)
def test_a_second_instance_refuses_to_start(tmp_path, command):
    session_dir = str(tmp_path / "session")
    holder = _start_holder(session_dir)
    try:
        second = subprocess.run(
            [sys.executable, "-m", "telegram_archive", *command],
            cwd=REPO_ROOT,
            env=_env(tmp_path, session_dir),
            capture_output=True,
            text=True,
            timeout=120,
        )
        output = second.stdout + second.stderr
        assert second.returncode == 1
        assert "Another Telegram Archive process is using the session folder" in output
        assert "docker compose stop telegram-backup" in output
        # It stopped before any work: no startup summary, no scheduler or login
        # banner, and backfill-topics did not reach its cursor reset (an empty
        # archive would have answered "not in the archive yet").
        assert "Configuration loaded successfully" not in output
        assert "Telegram Backup Automation" not in output
        assert "Telegram Authentication Setup" not in output
        assert "not in the archive yet" not in output
        # The holder is unaffected.
        assert holder.poll() is None
        assert _probe(session_dir) == "held"
    finally:
        _stop(holder)


@pytest.fixture
def fresh_lock_state(monkeypatch):
    """Empty lock state for one test; the locks it took are released after it."""
    held = {}
    monkeypatch.setattr(session_lock, "_held", held)
    monkeypatch.setattr(session_lock, "_warned", set())
    yield held
    for fd in held.values():
        os.close(fd)


class _FakeWinError(OSError):
    """An OSError as ctypes.WinError() raises it, on any platform."""

    winerror = property(lambda self: self._winerror)

    def __init__(self, winerror):
        super().__init__(errno.EINVAL, f"Windows error {winerror}")
        self._winerror = winerror


@pytest.mark.parametrize(
    "error",
    [
        OSError(errno.ENOLCK, os.strerror(errno.ENOLCK)),
        OSError(errno.EOPNOTSUPP, os.strerror(errno.EOPNOTSUPP)),
        OSError(errno.ENOSYS, os.strerror(errno.ENOSYS)),
        _FakeWinError(50),  # ERROR_NOT_SUPPORTED
        _FakeWinError(1),  # ERROR_INVALID_FUNCTION
    ],
    ids=["ENOLCK", "EOPNOTSUPP", "ENOSYS", "winerror-50", "winerror-1"],
)
def test_a_filesystem_that_cannot_lock_warns_once_and_continues(tmp_path, monkeypatch, caplog, fresh_lock_state, error):
    def no_locks(fd):
        raise error

    monkeypatch.setattr(session_lock, "_try_lock", no_locks)
    session_dir = str(tmp_path / "session")

    with caplog.at_level(logging.WARNING, logger="telegram_archive.session_lock"):
        assert session_lock.hold_session_lock(session_dir) is False
        assert session_lock.hold_session_lock(session_dir) is False
        session_lock.hold_session_locks_or_exit([os.path.join(session_dir, "account")])  # never exits

    warnings = [r for r in caplog.records if r.levelno == logging.WARNING]
    assert len(warnings) == 1
    assert "Running without the lock" in warnings[0].getMessage()


@pytest.mark.parametrize(
    "error",
    [PermissionError(errno.EACCES, os.strerror(errno.EACCES)), _FakeWinError(5)],
    ids=["EACCES", "winerror-5"],
)
def test_any_other_lock_error_refuses_to_start(tmp_path, monkeypatch, caplog, fresh_lock_state, error):
    def broken(fd):
        raise error

    monkeypatch.setattr(session_lock, "_try_lock", broken)
    session_dir = str(tmp_path / "session")

    with pytest.raises(session_lock.SessionLockError) as raised:
        session_lock.hold_session_lock(session_dir)
    assert not isinstance(raised.value, session_lock.SessionLockHeld)
    assert session_dir in str(raised.value)

    with caplog.at_level(logging.ERROR, logger="telegram_archive.session_lock"), pytest.raises(SystemExit) as exited:
        session_lock.hold_session_locks_or_exit([os.path.join(session_dir, "account")])
    assert exited.value.code == 1
    assert session_dir in caplog.text


# In this process too, not only in child processes, so the lock code itself runs
# under the coverage of the test job.


def test_this_process_holds_the_lock_until_it_closes_it(tmp_path, fresh_lock_state):
    session_dir = str(tmp_path / "session")
    assert session_lock.hold_session_lock(session_dir) is True
    assert session_lock.hold_session_lock(session_dir) is True  # kept, not taken twice
    assert len(fresh_lock_state) == 1
    assert _probe(session_dir) == "held"
    os.close(fresh_lock_state.popitem()[1])
    assert _eventually(lambda: _probe(session_dir), "free") == "free"


def test_this_process_refuses_while_another_process_holds_the_lock(tmp_path, fresh_lock_state):
    session_dir = str(tmp_path / "session")
    holder = _start_holder(session_dir)
    try:
        with pytest.raises(session_lock.SessionLockHeld) as raised:
            session_lock.hold_session_lock(session_dir)
        assert os.path.realpath(session_dir) in str(raised.value)
        assert "docker compose stop telegram-backup" in str(raised.value)
        assert fresh_lock_state == {}
        assert _probe(session_dir) == "held"  # the holder keeps it
    finally:
        _stop(holder)


def test_a_lock_folder_that_cannot_be_created_refuses_to_start(tmp_path, fresh_lock_state):
    blocker = tmp_path / "a-file"
    blocker.write_bytes(b"")
    session_dir = str(blocker / "session")
    with pytest.raises(session_lock.SessionLockError) as raised:
        session_lock.hold_session_lock(session_dir)
    assert not isinstance(raised.value, session_lock.SessionLockHeld)
    assert os.path.realpath(session_dir) in str(raised.value)
    assert fresh_lock_state == {}


def test_a_folder_without_a_file_id_is_known_by_its_path(tmp_path, monkeypatch, fresh_lock_state):
    # FAT and some network shares report no file ID (st_ino 0).
    session_dir = tmp_path / "session"
    session_dir.mkdir()
    real_stat = os.stat

    def no_file_id(path, *args, **kwargs):
        st = real_stat(path, *args, **kwargs)
        fields = list(st[:10])
        fields[1] = 0  # st_ino
        return os.stat_result(fields)

    monkeypatch.setattr(session_lock.os, "stat", no_file_id)
    assert session_lock.hold_session_lock(str(session_dir)) is True
    assert session_lock.hold_session_lock(str(session_dir)) is True
    assert list(fresh_lock_state) == [("path", os.path.normcase(os.path.realpath(session_dir)))]


def test_a_lock_failure_that_is_not_contention_is_not_reported_as_held(tmp_path, monkeypatch):
    lock_file = tmp_path / session_lock.LOCK_FILE_NAME
    lock_file.write_bytes(b"")
    fd = os.open(lock_file, os.O_RDWR)
    try:
        if os.name == "nt":
            # LockFileEx fails with ERROR_ACCESS_DENIED instead of a lock violation.
            import ctypes

            def denied(*args):
                ctypes.set_last_error(5)
                return 0

            monkeypatch.setattr(session_lock, "_LockFileEx", denied)
            with pytest.raises(OSError) as raised:
                session_lock._try_lock(fd)
            assert raised.value.winerror == 5
        else:
            # flock on a descriptor that is no longer open fails with EBADF.
            os.close(fd)
            with pytest.raises(OSError) as raised:
                session_lock._try_lock(fd)
            assert raised.value.errno == errno.EBADF
        assert not isinstance(raised.value, BlockingIOError)
    finally:
        if os.name == "nt":
            os.close(fd)


def _deny_access(path):
    """Make ``path`` unopenable for this user. Returns the undo step."""
    if os.name == "nt":
        user = os.environ["USERNAME"]
        # Deny only reading and writing the data. The (R) and (W) groups also deny
        # READ_CONTROL and SYNCHRONIZE, and then icacls cannot read the ACL to undo it.
        subprocess.run(["icacls", str(path), "/deny", f"{user}:(RD,WD)"], check=True, capture_output=True)

        def undo():
            if subprocess.run(["icacls", str(path), "/remove:d", user], capture_output=True).returncode:
                subprocess.run(["takeown", "/f", str(path)], check=True, capture_output=True)
                subprocess.run(["icacls", str(path), "/reset"], check=True, capture_output=True)

        return undo
    path.chmod(0)
    return lambda: path.chmod(0o600)


@pytest.mark.skipif(
    os.name != "nt" and os.geteuid() == 0,
    reason="root opens any file whatever its mode",
)
def test_a_lock_file_this_user_cannot_open_refuses_to_start(tmp_path, fresh_lock_state):
    session_dir = tmp_path / "session"
    session_dir.mkdir()
    lock_file = session_dir / session_lock.LOCK_FILE_NAME
    lock_file.touch()
    undo = _deny_access(lock_file)
    try:
        # The real open fails, so this proves the error path without any mock.
        with pytest.raises(OSError):
            open(lock_file, "r+b").close()
        with pytest.raises(session_lock.SessionLockError, match=re.escape(str(session_dir))):
            session_lock.hold_session_lock(str(session_dir))
    finally:
        undo()


# The documented Python API builds its own client: it must take the lock too.
_RUN_BACKUP = textwrap.dedent(
    """
    import asyncio, sys
    import telegram_archive.telegram_backup as telegram_backup

    class NoClient:
        def __init__(self, *args, **kwargs):
            print("CLIENT BUILT", flush=True)
            raise SystemExit(3)

    telegram_backup.TelegramClient = NoClient
    from telegram_archive import Config, run_backup
    from telegram_archive.session_lock import SessionLockHeld
    try:
        asyncio.run(run_backup(Config()))
    except SessionLockHeld:
        print("REFUSED", flush=True)
        sys.exit(1)
    """
)


def test_run_backup_refuses_while_another_process_holds_the_lock(tmp_path):
    session_dir = str(tmp_path / "session")
    holder = _start_holder(session_dir)
    try:
        out = subprocess.run(
            [sys.executable, "-c", _RUN_BACKUP],
            cwd=REPO_ROOT,
            env=_env(tmp_path, session_dir),
            capture_output=True,
            text=True,
            timeout=120,
        )
        assert "REFUSED" in out.stdout, (out.stdout, out.stderr[-2000:])
        assert "CLIENT BUILT" not in out.stdout
        # It refused before any archive database work.
        db_dir = tmp_path / "db"
        assert not db_dir.exists() or os.listdir(db_dir) == []
    finally:
        _stop(holder)


# scripts/auth_noninteractive.py, parked inside connect() while it holds its lock.
_PARKED_SCRIPT = textwrap.dedent(
    """
    import asyncio, sys
    import scripts.auth_noninteractive as script

    class ParkedClient:
        def __init__(self, *args, **kwargs):
            pass

        async def connect(self):
            print("ready", flush=True)
            await asyncio.get_running_loop().run_in_executor(None, sys.stdin.read)
            raise SystemExit(0)

    script.TelegramClient = ParkedClient
    sys.argv = ["auth_noninteractive.py", "send"]
    asyncio.run(script.main())
    """
)


def test_a_nested_session_name_gives_the_script_and_the_scheduler_one_lock(tmp_path):
    session_dir = str(tmp_path / "session")
    env = _env(tmp_path, session_dir, SESSION_NAME="work/account")
    script = _python(_PARKED_SCRIPT, env=env)
    try:
        first = script.stdout.readline().strip()
        assert first == "ready", (first, script.stderr.read() if script.poll() is not None else "")
        # The lock lives in the folder that holds the .session file.
        assert os.path.exists(os.path.join(session_dir, "work", session_lock.LOCK_FILE_NAME))
        second = subprocess.run(
            [sys.executable, "-m", "telegram_archive", "schedule"],
            cwd=REPO_ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=90,
        )
        assert second.returncode == 1
        assert "Another Telegram Archive process is using the session folder" in second.stdout + second.stderr
    finally:
        _stop(script)


# --- The lock folder is the folder the operating system opens ---


def _link_dir(link, target):
    """A directory symlink; on Windows without the symlink right, a junction."""
    try:
        os.symlink(target, link, target_is_directory=True)
    except OSError:
        if os.name != "nt":
            raise
        import _winapi

        _winapi.CreateJunction(str(target), str(link))


def _opened_folder(path, candidates):
    """Which of ``candidates`` the operating system writes to through ``path``."""
    marker = "where-am-i.txt"
    with open(os.path.join(path, marker), "w"):
        pass
    found = [folder for folder in candidates if os.path.exists(os.path.join(folder, marker))]
    assert len(found) == 1, found
    os.remove(os.path.join(found[0], marker))
    return found[0]


def test_the_lock_resolves_a_symlink_and_dotdot_the_way_the_os_does(tmp_path):
    root = tmp_path / "data"
    (root / "other" / "child").mkdir(parents=True)
    _link_dir(root / "link", root / "other" / "child")
    through_link = os.path.join(str(root), "link", "..")
    candidates = [str(root), str(root / "other")]
    real = _opened_folder(through_link, candidates)
    wrong = next(folder for folder in candidates if folder != real)
    if os.name != "nt":
        # POSIX follows the link first, so link/.. is other/, not data/.
        assert real == str(root / "other")

    holder = _start_holder(through_link)
    try:
        assert _probe(real) == "held"
        assert _probe(wrong) == "free"
    finally:
        _stop(holder)

    # The other way round: a session name that goes through the link (Telethon
    # opens <SESSION_DIR>/link/../account.session) meets the lock on the real folder.
    holder = _start_holder(real)
    try:
        second = subprocess.run(
            [sys.executable, "-m", "telegram_archive", "schedule"],
            cwd=REPO_ROOT,
            env=_env(tmp_path, str(root), SESSION_NAME=os.path.join("link", "..", "account")),
            capture_output=True,
            text=True,
            timeout=120,
        )
        output = second.stdout + second.stderr
        assert second.returncode == 1, output[-2000:]
        assert "Another Telegram Archive process is using the session folder" in output
    finally:
        _stop(holder)


# Takes the lock through one name, then through another, in one process.
_HOLD_TWICE = textwrap.dedent(
    """
    import sys
    from telegram_archive.session_lock import hold_session_lock
    print(hold_session_lock(sys.argv[1]), hold_session_lock(sys.argv[2]), flush=True)
    """
)


def _hold_twice(first, second):
    out = subprocess.run(
        [sys.executable, "-c", _HOLD_TWICE, first, second],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=60,
    )
    return out.stdout.strip(), out.stderr[-2000:]


def test_a_process_takes_the_lock_once_through_a_symlinked_folder(tmp_path):
    real = tmp_path / "session"
    real.mkdir()
    _link_dir(tmp_path / "alias", real)
    assert _hold_twice(str(real), str(tmp_path / "alias"))[0] == "True True"


def test_a_process_takes_the_lock_once_through_another_name_for_the_folder(tmp_path):
    # A name that realpath() keeps as written: the lock must know the folder by
    # its identity (device and inode), not by its path text.
    folder = str(tmp_path / "Session")
    os.mkdir(folder)
    alias = str(tmp_path / "sESSION")
    if not (os.path.exists(alias) and os.path.samefile(alias, folder)):
        bind = os.environ.get("TG_ARCHIVE_TEST_LOCK_ALIAS")
        if not bind:
            pytest.skip(
                "case-sensitive filesystem and no TG_ARCHIVE_TEST_LOCK_ALIAS bind mount: no second name for one folder"
            )
        folder, alias = bind.split(os.pathsep)
        assert os.path.samefile(alias, folder)
    if os.name != "nt":
        # On Windows realpath() also fixes the case; on POSIX the text stays apart.
        assert os.path.realpath(alias) != os.path.realpath(folder)
    assert _hold_twice(folder, alias)[0] == "True True"
    holder = _start_holder(folder)
    try:
        assert _probe(alias) == "held"
    finally:
        _stop(holder)


# connect() while another process holds the lock. No Telegram client may be built.
_CONNECT = textwrap.dedent(
    """
    import asyncio, sys
    import telegram_archive.connection as connection

    class NoClient:
        def __init__(self, *args, **kwargs):
            print("CLIENT BUILT", flush=True)
            raise SystemExit(3)

    connection.TelegramClient = NoClient
    from telegram_archive import Config
    from telegram_archive.session_lock import SessionLockHeld
    config = Config()
    try:
        asyncio.run(connection.TelegramConnection(config, account=config.accounts[0]).connect())
    except SessionLockHeld:
        print("REFUSED", flush=True)
        sys.exit(1)
    """
)


def _session_db(path, auth_key):
    import sqlite3

    db = sqlite3.connect(path)
    db.execute("CREATE TABLE sessions (auth_key BLOB)")
    db.execute("INSERT INTO sessions (auth_key) VALUES (?)", (auth_key,))
    db.commit()
    db.close()


def test_a_refused_connect_leaves_the_session_and_its_backups_untouched(tmp_path):
    session_dir = tmp_path / "session"
    session_dir.mkdir()
    # Both backup tiers would write here: the live session has no auth key, so
    # tier 1 would restore the authenticated copy over it, and tier 2 would then
    # snapshot it over the .bak.
    _session_db(session_dir / "account.session", None)
    _session_db(session_dir / "account.session.authenticated", b"synthetic-auth-key")
    (session_dir / "account.session.bak").write_bytes(b"an older snapshot")
    files = ["account.session", "account.session.authenticated", "account.session.bak"]
    before = {name: (session_dir / name).read_bytes() for name in files}

    holder = _start_holder(str(session_dir))
    try:
        out = subprocess.run(
            [sys.executable, "-c", _CONNECT],
            cwd=REPO_ROOT,
            env=_env(tmp_path, str(session_dir), SESSION_NAME="account"),
            capture_output=True,
            text=True,
            timeout=120,
        )
        assert "REFUSED" in out.stdout, (out.stdout, out.stderr[-2000:])
        assert "CLIENT BUILT" not in out.stdout
        assert {name: (session_dir / name).read_bytes() for name in files} == before
        assert sorted(os.listdir(session_dir)) == sorted([*files, session_lock.LOCK_FILE_NAME])
    finally:
        _stop(holder)


# Two threads ask for the lock at the same moment; the attempt is slowed so
# both would pass the "already held?" check before either records its lock.
_TWO_THREADS = textwrap.dedent(
    """
    import sys, threading, time
    from telegram_archive import session_lock

    real_try_lock = session_lock._try_lock

    def slow_try_lock(fd):
        time.sleep(0.5)
        real_try_lock(fd)

    session_lock._try_lock = slow_try_lock
    start = threading.Barrier(2)
    results = []

    def take():
        start.wait()
        try:
            results.append(str(session_lock.hold_session_lock(sys.argv[1])))
        except Exception as e:
            results.append(type(e).__name__)

    threads = [threading.Thread(target=take) for _ in range(2)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    print(" ".join(sorted(results)), flush=True)
    """
)


def test_two_threads_of_one_process_both_get_the_lock(tmp_path):
    out = subprocess.run(
        [sys.executable, "-c", _TWO_THREADS, str(tmp_path / "session")],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert out.stdout.strip() == "True True", (out.stdout, out.stderr[-2000:])


# The first attempt hits ENOLCK (Linux: the kernel ran short of lock records for
# a moment). The next call must try again, take the lock and keep it.
_ENOLCK_ONCE = textwrap.dedent(
    """
    import errno, os, sys
    from telegram_archive import session_lock

    real_try_lock = session_lock._try_lock
    calls = []

    def enolck_once(fd):
        calls.append(fd)
        if len(calls) == 1:
            raise OSError(errno.ENOLCK, os.strerror(errno.ENOLCK))
        real_try_lock(fd)

    session_lock._try_lock = enolck_once
    print(session_lock.hold_session_lock(sys.argv[1]), flush=True)
    print(session_lock.hold_session_lock(sys.argv[1]), flush=True)
    print("ready", flush=True)
    sys.stdin.read()
    """
)


def test_a_passing_enolck_does_not_turn_the_lock_off(tmp_path):
    session_dir = str(tmp_path / "session")
    holder = _python(_ENOLCK_ONCE, session_dir)
    try:
        lines = [holder.stdout.readline().strip() for _ in range(3)]
        assert lines == ["False", "True", "ready"], (lines, holder.stderr.read() if holder.poll() is not None else "")
        assert _probe(session_dir) == "held"
    finally:
        _stop(holder)


# --- Interoperability with Rust's std::fs::File::try_lock(), which v10 uses ---

_RUST_TRY_LOCK = r"""
use std::fs::{OpenOptions, TryLockError};
use std::io::{Read, Write};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&args[1]).expect("open");
    match file.try_lock() {
        Ok(()) => {
            println!("locked");
            std::io::stdout().flush().unwrap();
            if args.len() > 2 && args[2] == "hold" {
                let mut rest = Vec::new();
                let _ = std::io::stdin().read_to_end(&mut rest);
            }
        }
        Err(TryLockError::WouldBlock) => println!("wouldblock"),
        Err(TryLockError::Error(e)) => {
            println!("error {e}");
            std::process::exit(2);
        }
    }
}
"""


@pytest.fixture(scope="module")
def rust_try_lock(tmp_path_factory):
    rustc = shutil.which("rustc")
    if rustc is None:
        pytest.skip("rustc is not installed; the Rust interoperability test needs it")
    version = subprocess.run([rustc, "--version"], capture_output=True, text=True, check=True).stdout
    match = re.search(r"(\d+)\.(\d+)", version)
    if not match or (int(match.group(1)), int(match.group(2))) < (1, 89):
        pytest.skip(f"File::try_lock needs rustc 1.89 or newer, found {version.strip()}")
    build = tmp_path_factory.mktemp("rust-try-lock")
    source = build / "try_lock.rs"
    source.write_text(_RUST_TRY_LOCK)
    binary = build / ("try_lock.exe" if os.name == "nt" else "try_lock")
    subprocess.run([rustc, "--edition", "2021", "-o", str(binary), str(source)], check=True, timeout=300)
    return str(binary)


def test_rust_try_lock_would_block_while_python_holds_the_lock(tmp_path, rust_try_lock):
    session_dir = str(tmp_path / "session")
    holder = _start_holder(session_dir)
    try:
        lock_file = os.path.join(session_dir, session_lock.LOCK_FILE_NAME)
        out = subprocess.run([rust_try_lock, lock_file], capture_output=True, text=True, timeout=60)
        assert out.stdout.strip() == "wouldblock", out
    finally:
        _stop(holder)

    def rust_try_lock_result():
        return subprocess.run([rust_try_lock, lock_file], capture_output=True, text=True, timeout=60).stdout.strip()

    assert _eventually(rust_try_lock_result, "locked") == "locked"


def test_python_sees_the_lock_held_while_rust_holds_it(tmp_path, rust_try_lock):
    session_dir = tmp_path / "session"
    session_dir.mkdir()
    lock_file = str(session_dir / session_lock.LOCK_FILE_NAME)
    rust = subprocess.Popen(
        [rust_try_lock, lock_file, "hold"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        assert rust.stdout.readline().strip() == "locked"
        assert _probe(str(session_dir)) == "held"
    finally:
        _stop(rust)
    assert _eventually(lambda: _probe(str(session_dir)), "free") == "free"
