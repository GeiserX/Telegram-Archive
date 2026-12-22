"""No log line shows a part of the database password, however DATABASE_URL is written.

A password holds characters that end or split a URL when they are not
percent-encoded. The parsers then take a piece of it for the host or the port,
and their error text quotes that piece. Real parsers and real drivers here;
nothing answers on port 1.
"""

import asyncio
import hashlib
import logging
import os
import subprocess
import sys
from pathlib import Path
from urllib.parse import quote, urlsplit

import psycopg2
import pytest
from psycopg2 import sql

from telegram_archive.config import Config
from telegram_archive.db.base import DatabaseManager
from telegram_archive.realtime import RealtimeListener

ROOT = Path(__file__).resolve().parents[1]
ENTRYPOINT = ROOT / "scripts" / "entrypoint.sh"
SERVER = "127.0.0.1:1/db"


def piece(number: int) -> str:
    """Eight letters that no message contains by chance."""
    digest = hashlib.sha256(b"synthetic %d" % number).digest()
    return "".join("qxzjkvw"[byte % 7] for byte in digest[:8])


A, B, C = piece(1), piece(2), piece(3)
DIGITS = "48151"

# What each driver or parser cannot take in a raw password.
RAW = {
    "slash": f"{A}/{B}",
    "question mark": f"{A}?{B}",
    "hash": f"{A}#{B}",
    "digits, slash": f"{DIGITS}/{A}",
    "digits, question mark": f"{DIGITS}?{A}",
    "digits, hash": f"{DIGITS}#{A}",
    "at, slash": f"{A}@{B}/{C}",
    "at, question mark": f"{A}@{B}?{C}",
    "at, colon": f"{A}@{B}:{C}",
    "slash, at": f"{A}/{B}@{C}",
    "compatibility character": f"{A}\u2100{B}",
    "bracket": f"{A}[{B}",
}


def leaked(text: str) -> list[str]:
    """The three-character parts of the secret pieces that ``text`` holds. A host name is printed in lower case."""
    text = text.lower()
    return sorted({p[i : i + 3] for p in (A, B, C, DIGITS) for i in range(len(p) - 2) if p[i : i + 3] in text})


def run_entrypoint(tmp_path: Path, **environ: str) -> tuple[subprocess.CompletedProcess, list[str]]:
    """Run the shipped script with a harmless command; returns the result and every wait it asked for."""
    if sys.platform == "win32":
        pytest.skip("the image's shell script")
    waits = tmp_path / "waits"
    waits.write_text("")
    # The script's own Python loads this first: the waits are written down, not waited.
    (tmp_path / "sitecustomize.py").write_text(
        f"import time\ntime.sleep = lambda s: open({str(waits)!r}, 'a').write(f'{{s}}\\n')\n"
    )
    env = {
        "PATH": f"{Path(sys.executable).parent}{os.pathsep}{os.environ['PATH']}",
        "PYTHONPATH": f"{tmp_path}{os.pathsep}{ROOT}",
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONUTF8": "1",
        "HOME": str(tmp_path),
        **environ,
    }
    result = subprocess.run(
        ["bash", str(ENTRYPOINT), "echo", "app started"], cwd=ROOT, env=env, capture_output=True, text=True, timeout=120
    )
    return result, waits.read_text().split()


# ============================================================================
# scripts/entrypoint.sh
# ============================================================================

NOT_READY = "".join(f"PostgreSQL not ready (attempt {n}/30), waiting 2s...\n" for n in range(1, 30))


@pytest.mark.parametrize(
    "scheme, shape",
    [("postgresql", shape) for shape in RAW] + [("postgres", "slash"), ("postgresql+asyncpg", "digits, slash")],
)
def test_the_entrypoint_never_prints_a_raw_password(tmp_path, scheme, shape):
    # "localhost" as the user name: a URL cut inside the password takes it for the host, and it refuses at once.
    result, waits = run_entrypoint(tmp_path, DATABASE_URL=f"{scheme}://localhost:{RAW[shape]}@{SERVER}")
    output = result.stdout + result.stderr
    assert leaked(output) == []
    assert result.returncode == 1 and "app started" not in output
    assert "ercent-encode" in output and "POSTGRES_*" in output
    assert waits in ([], ["2"] * 29)


def test_a_url_the_parser_refuses_stops_at_once(tmp_path):
    result, waits = run_entrypoint(tmp_path, DATABASE_URL=f"postgresql://user:{RAW['slash']}@{SERVER}")
    assert (result.returncode, waits, result.stderr) == (1, [], "")
    assert result.stdout.splitlines()[0] == "Running database migrations..."
    assert result.stdout.splitlines()[1].startswith("ERROR: DATABASE_URL cannot be read (ValueError).")


def test_a_password_that_starts_with_digits_keeps_the_retries(tmp_path):
    url = f"postgresql://localhost:{RAW['digits, slash']}@{SERVER}"
    result, waits = run_entrypoint(tmp_path, DATABASE_URL=url)
    assert (result.returncode, waits) == (1, ["2"] * 29)
    assert "Connecting to PostgreSQL at the server in DATABASE_URL...\n" + NOT_READY in result.stdout


@pytest.mark.parametrize(
    "environ",
    [
        {"DATABASE_URL": f"postgresql://user:{quote(RAW['at, slash'], safe='')}@{SERVER}"},
        {"DATABASE_URL": f"postgresql://user:{A}@{SERVER}?sslmode=disable"},
        {
            "DB_TYPE": "postgresql",
            "POSTGRES_HOST": "127.0.0.1",
            "POSTGRES_PORT": "1",
            "POSTGRES_PASSWORD": RAW["at, slash"],
        },
    ],
    ids=["percent-encoded", "query", "settings"],
)
def test_a_server_that_is_down_is_named_as_before(tmp_path, environ):
    result, waits = run_entrypoint(tmp_path, **environ)
    assert (result.returncode, waits, result.stderr) == (1, ["2"] * 29, "")
    expected = (
        "Running database migrations...\nConnecting to PostgreSQL at 127.0.0.1:1...\n"
        + NOT_READY
        + "ERROR: Could not connect to PostgreSQL at 127.0.0.1:1 after 30 attempts\nError: OperationalError."
    )
    assert result.stdout.startswith(expected) and result.stdout.count("\n") == expected.count("\n") + 1
    assert leaked(result.stdout) == []


@pytest.fixture
def role(postgres_server_url):
    """``make(password)`` gives a role with that password and an empty database, on the real test server."""
    if not postgres_server_url:
        pytest.skip("no PostgreSQL server reachable")
    admin = psycopg2.connect(postgres_server_url)
    admin.autocommit = True
    name = "url_errors_pytest"
    ident = sql.Identifier(name)

    def drop(cursor):
        cursor.execute(sql.SQL("DROP DATABASE IF EXISTS {}").format(ident))
        cursor.execute(sql.SQL("DROP ROLE IF EXISTS {}").format(ident))

    def make(password: str) -> tuple[str, str]:
        with admin.cursor() as cursor:
            drop(cursor)
            cursor.execute(sql.SQL("CREATE ROLE {} LOGIN PASSWORD {}").format(ident, sql.Literal(password)))
            cursor.execute(sql.SQL("CREATE DATABASE {} OWNER {}").format(ident, ident))
        parts = urlsplit(postgres_server_url)
        return name, f"{parts.hostname}:{parts.port or 5432}"

    yield make
    with admin.cursor() as cursor:
        drop(cursor)
    admin.close()


@pytest.mark.parametrize("path", ["percent-encoded", "settings"])
def test_a_good_password_prints_what_it_always_did(tmp_path, role, path):
    password = f"{RAW['at, slash']}?#%:{DIGITS}"
    name, server = role(password)
    host, port = server.rsplit(":", 1)
    environ = {"DATABASE_URL": f"postgresql://{name}:{quote(password, safe='')}@{server}/{name}"}
    if path == "settings":
        environ = {
            "DB_TYPE": "postgresql",
            "POSTGRES_HOST": host,
            "POSTGRES_PORT": port,
            "POSTGRES_USER": name,
            "POSTGRES_PASSWORD": password,
            "POSTGRES_DB": name,
        }
    result, waits = run_entrypoint(tmp_path, **environ)
    assert (result.returncode, waits) == (0, [])
    assert result.stdout == (
        f"Running database migrations...\nConnecting to PostgreSQL at {server}...\n"
        "PostgreSQL connection established.\nMigrations complete.\napp started\n"
    )
    assert leaked(result.stderr) == []


def test_the_migrations_after_the_connection_hide_it_too(tmp_path, role):
    """This password connects, because the first parser takes the last @. Alembic's takes the first one."""
    password = RAW["at, colon"]
    name, server = role(password)
    result, _ = run_entrypoint(tmp_path, DATABASE_URL=f"postgresql://{name}:{password}@{server}/{name}")
    assert "PostgreSQL connection established." in result.stdout
    assert leaked(result.stdout + result.stderr) == []
    assert result.returncode == 1 and "ercent-encode" in result.stderr


# ============================================================================
# The viewer's listener
# ============================================================================


async def listen(monkeypatch, url: str, rounds: int = 2) -> list[float]:
    """Run ``_listen_postgres`` for some failed rounds; returns the waits between them."""
    listener = RealtimeListener(db_manager=DatabaseManager(url))
    listener._running = True
    waits, real_sleep = [], asyncio.sleep

    async def sleep(seconds):
        if seconds != 5:
            return await real_sleep(seconds)
        waits.append(seconds)
        listener._running = len(waits) < rounds

    monkeypatch.setattr("telegram_archive.realtime.asyncio.sleep", sleep)
    await asyncio.wait_for(listener._listen_postgres(), 60)
    return waits


@pytest.mark.parametrize("shape", RAW)
async def test_the_listener_never_logs_a_raw_password(monkeypatch, caplog, shape):
    caplog.set_level(logging.DEBUG)
    waits = await listen(monkeypatch, f"postgresql://localhost:{RAW[shape]}@{SERVER}")
    assert leaked(caplog.text) == []
    assert waits == [5, 5]
    errors = [r.getMessage() for r in caplog.records if r.levelno == logging.ERROR]
    assert len(errors) == 2 and all(e.startswith("PostgreSQL LISTEN error: ") for e in errors)
    assert "ercent-encode" in errors[0] and "POSTGRES_*" in errors[0]


async def test_a_server_that_is_down_is_retried_as_before(monkeypatch, caplog):
    waits = await listen(monkeypatch, f"postgresql://user:{quote(RAW['slash'], safe='')}@{SERVER}", rounds=3)
    assert waits == [5, 5, 5]
    assert "PostgreSQL LISTEN error: ConnectionRefusedError" in caplog.text


# ============================================================================
# Everything that builds an engine
# ============================================================================


@pytest.mark.parametrize("shape", RAW)
async def test_opening_the_database_never_quotes_a_raw_password(caplog, shape):
    caplog.set_level(logging.DEBUG)
    manager = DatabaseManager(f"postgresql://localhost:{RAW[shape]}@{SERVER}")
    try:
        await manager.init()
        await manager.health_check()
    except Exception:
        logging.getLogger("test").exception("startup failed")
    finally:
        await manager.close()
    assert leaked(caplog.text) == []


async def test_an_unreadable_url_says_what_to_do():
    with pytest.raises(ValueError, match="ercent-encode") as caught:
        await DatabaseManager(f"postgresql://user:{RAW['at, colon']}@{SERVER}").init()
    assert caught.value.__suppress_context__


@pytest.mark.parametrize("shape", RAW)
def test_the_media_path_script_never_prints_a_raw_password(tmp_path, shape):
    result = subprocess.run(
        [
            sys.executable,
            str(ROOT / "scripts" / "migrate_media_paths.py"),
            "--dry-run",
            f"--media-path={tmp_path}",
            f"--db-url=postgresql://localhost:{RAW[shape]}@{SERVER}",
        ],
        env={"PATH": os.environ["PATH"], "PYTHONUTF8": "1", "HOME": str(tmp_path)},
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode != 0
    assert leaked(result.stdout + result.stderr) == []


def test_a_webhook_url_the_parser_refuses_is_not_quoted(monkeypatch, tmp_path, caplog):
    caplog.set_level(logging.DEBUG)
    monkeypatch.setenv("BACKUP_PATH", str(tmp_path))
    monkeypatch.setenv("EVENT_WEBHOOK_ENABLED", "true")
    monkeypatch.setenv("EVENT_WEBHOOK_URL", f"https://user:{RAW['compatibility character']}@hooks.example.invalid/x")
    try:
        assert Config().event_webhook_enabled is False
    except ValueError as e:
        caplog.records.append(logging.LogRecord("test", logging.ERROR, "", 0, f"Configuration error: {e}", None, None))
    assert leaked("\n".join(r.getMessage() for r in caplog.records)) == []
