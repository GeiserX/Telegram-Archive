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
    monkeypatch.setattr(session_lock, "_held", {})
    monkeypatch.setattr(session_lock, "_unavailable", set())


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
