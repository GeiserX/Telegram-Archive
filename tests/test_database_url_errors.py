"""No log line shows a part of the database password, however DATABASE_URL is written.

A password holds characters that end or split a URL when they are not
percent-encoded. The parsers then take a piece of it for the host or the port,
and their error text quotes that piece. Real parsers and real drivers here;
nothing answers on port 1.

The reason of a failed connection does show, when the address is certain and
the server or the network gave it.
"""

import asyncio
import contextlib
import functools
import hashlib
import logging
import os
import re
import socket
import subprocess
import sys
from pathlib import Path
from urllib.parse import quote, unquote, urlsplit

import asyncpg
import psycopg2
import pytest
from psycopg2 import sql

from telegram_archive.config import Config
from telegram_archive.db.base import DatabaseManager, database_address_is_certain
from telegram_archive.db.models import User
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
    "at": f"{A}@{B}",
    "compatibility character": f"{A}\u2100{B}",
    "bracket": f"{A}[{B}",
}


def leaked(text: str, address: str) -> list[str]:
    """The three-character parts that ``text`` holds of the secret pieces in ``address``.

    A host name is printed in lower case. A line number of a traceback is no part of a password.
    """
    text = re.sub(r"\bline \d+", "line", text.lower())
    pieces = [piece for piece in (A, B, C, DIGITS) if piece in unquote(address)]
    assert pieces, "the address holds no secret piece"
    return sorted({p[i : i + 3] for p in pieces for i in range(len(p) - 2) if p[i : i + 3] in text})


# What the drivers say when the server or the network answers. None of it may show for a raw password.
REASONS = ("refused", "translate host name", "Errno", "connection to server", "FATAL", "does not exist")


def shown_reasons(text: str) -> list[str]:
    return [reason for reason in REASONS if reason in text]


def run_entrypoint(tmp_path: Path, **environ: str) -> tuple[subprocess.CompletedProcess, list[str]]:
    """Run the shipped script with a harmless command; returns the result and every wait it asked for."""
    if sys.platform == "win32":
        pytest.skip("the image's shell script")
    waits = tmp_path / "waits"
    waits.write_text("")
    # The script's own Python loads this first. The waits are written down, not waited, and after one real
    # failure the other attempts repeat its error at once.
    (tmp_path / "sitecustomize.py").write_text(
        f"""
import time
import psycopg2

time.sleep = lambda s: open({str(waits)!r}, "a").write(f"{{s}}\\n")
connect, failed = psycopg2.connect, []


def once(**settings):
    if failed:
        raise failed[0]
    try:
        return connect(**settings)
    except psycopg2.OperationalError as e:
        failed.append(e)
        raise


psycopg2.connect = once
"""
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
    url = f"{scheme}://localhost:{RAW[shape]}@{SERVER}"
    result, waits = run_entrypoint(tmp_path, DATABASE_URL=url)
    output = result.stdout + result.stderr
    assert leaked(output, url) == []
    assert result.returncode == 1 and "app started" not in output
    assert "ercent-encode" in output and "POSTGRES_*" in output
    assert shown_reasons(output) == []
    assert waits in ([], ["2"] * 29)


def test_a_host_cut_out_of_the_password_is_never_named(tmp_path):
    """A raw @ and / and an encoded @: the parser takes the piece between the first two for the host."""
    url = f"postgresql://alice:p@{A}/{B}%40127.0.0.1:5432/postgres"
    result, waits = run_entrypoint(tmp_path, DATABASE_URL=url)
    assert leaked(result.stdout + result.stderr, url) == []
    lines = result.stdout.splitlines()
    assert lines[1] == "Connecting to PostgreSQL at the server in DATABASE_URL..."
    assert "ERROR: Could not connect to PostgreSQL at the server in DATABASE_URL after 30 attempts" in lines
    assert (result.returncode, waits) == (1, ["2"] * 29)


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
        + "ERROR: Could not connect to PostgreSQL at 127.0.0.1:1 after 30 attempts\n"
        + 'Error: connection to server at "127.0.0.1", port 1 failed: Connection refused\n'
        + "\tIs the server running on that host and accepting TCP/IP connections?\n\n"
    )
    assert result.stdout == expected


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
    assert leaked(result.stderr, password) == []


def test_the_migrations_after_the_connection_hide_it_too(tmp_path, role):
    """This password connects, because the first parser takes the last @. Alembic's takes the first one."""
    password = RAW["at, colon"]
    name, server = role(password)
    result, _ = run_entrypoint(tmp_path, DATABASE_URL=f"postgresql://{name}:{password}@{server}/{name}")
    assert "PostgreSQL connection established." in result.stdout
    assert leaked(result.stdout + result.stderr, password) == []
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
    url = f"postgresql://localhost:{RAW[shape]}@{SERVER}"
    waits = await listen(monkeypatch, url)
    assert leaked(caplog.text, url) == []
    assert waits == [5, 5]
    errors = [r.getMessage() for r in caplog.records if r.levelno == logging.ERROR]
    assert len(errors) == 2 and all(e.startswith("PostgreSQL LISTEN error: ") for e in errors)
    assert "ercent-encode" in errors[0] and "POSTGRES_*" in errors[0]
    assert shown_reasons(errors[0]) == []


async def test_a_server_that_is_down_is_retried_as_before(monkeypatch, caplog):
    waits = await listen(monkeypatch, f"postgresql://user:{quote(RAW['slash'], safe='')}@{SERVER}", rounds=3)
    assert waits == [5, 5, 5]
    errors = [r.getMessage() for r in caplog.records if r.levelno == logging.ERROR]
    assert errors == ["PostgreSQL LISTEN error: [Errno 111] Connect call failed ('127.0.0.1', 1)"] * 3


# ============================================================================
# The reason of a failed connection, in both places
# ============================================================================


@pytest.fixture
def silent_server():
    """The address of a server that takes a connection and never answers."""
    with socket.create_server(("127.0.0.1", 0)) as server:
        yield f"127.0.0.1:{server.getsockname()[1]}"


def settings_of(url: str) -> dict[str, str]:
    """The POSTGRES_* settings that say the same as ``url``."""
    parts = urlsplit(url)
    return {
        "DB_TYPE": "postgresql",
        "POSTGRES_HOST": parts.hostname,
        "POSTGRES_PORT": str(parts.port or 5432),
        "POSTGRES_USER": parts.username,
        "POSTGRES_PASSWORD": unquote(parts.password),
        "POSTGRES_DB": parts.path.lstrip("/"),
    }


async def both_reasons(tmp_path, monkeypatch, caplog, url: str) -> list[str]:
    """What the entrypoint says last, from the URL and from the settings, and what the listener logs."""
    reasons = []
    for environ in ({"DATABASE_URL": url}, settings_of(url)):
        result, waits = run_entrypoint(tmp_path, PGCONNECT_TIMEOUT="2", **environ)
        assert (result.returncode, waits, result.stderr) == (1, ["2"] * 29, "")
        assert leaked(result.stdout, url) == []
        reasons.append(result.stdout.split(" after 30 attempts\nError: ", 1)[1])
    monkeypatch.setattr(asyncpg, "connect", functools.partial(asyncpg.connect, timeout=2))
    assert await listen(monkeypatch, url, rounds=1) == [5]
    assert leaked(caplog.text, url) == []
    (record,) = [r for r in caplog.records if r.levelno == logging.ERROR]
    return [*reasons, record.getMessage().removeprefix("PostgreSQL LISTEN error: ")]


@pytest.mark.parametrize("wrong", ["password", "database", "role"])
async def test_the_servers_own_answer_shows(tmp_path, monkeypatch, caplog, role, wrong):
    good, bad = RAW["at, slash"], f"{C}/{B}?#@:%"
    name, server = role(good)
    with contextlib.suppress(psycopg2.OperationalError):
        host, port = server.rsplit(":", 1)
        psycopg2.connect(host=host, port=port, user=name, password=bad, dbname=name).close()
        pytest.skip("this server takes any password")
    user = "nobody_pytest" if wrong == "role" else name
    database = "nowhere_pytest" if wrong == "database" else name
    password = bad if wrong == "password" else good
    url = f"postgresql://{user}:{quote(password, safe='')}@{server}/{database}"
    reasons = await both_reasons(tmp_path, monkeypatch, caplog, url)
    expected = {
        "password": f'password authentication failed for user "{name}"',
        "database": 'database "nowhere_pytest" does not exist',
        "role": 'password authentication failed for user "nobody_pytest"',
    }[wrong]
    assert [expected in reason for reason in reasons] == [True] * 3, reasons


async def test_the_networks_own_answer_shows(tmp_path, monkeypatch, caplog, silent_server):
    async def reasons(server):
        caplog.clear()
        with monkeypatch.context() as patch:
            url = f"postgresql://user:{quote(RAW['at, slash'], safe='')}@{server}/db"
            return await both_reasons(tmp_path, patch, caplog, url)

    *entry, listener = await reasons("127.0.0.1:1")
    assert all("port 1 failed: Connection refused" in reason for reason in entry)
    assert listener == "[Errno 111] Connect call failed ('127.0.0.1', 1)"
    *entry, listener = await reasons("no-such-host.invalid:5432")
    assert all(reason.startswith('could not translate host name "no-such-host.invalid" to address') for reason in entry)
    assert listener.startswith("[Errno -")
    *entry, listener = await reasons(silent_server)
    assert all("failed: timeout expired" in reason for reason in entry)
    assert listener == "TimeoutError"


# Addresses a parser can read, but not as they were meant. Each puts a part of the password into the database
# name, and the server answers: database "..." does not exist.
MISREAD = {
    "three slashes": f"postgresql:///alice:{A}@localhost/db",
    "slash in the user": f"postgresql://localhost:5432/ice:{A}@localhost/db",
    "three slashes, encoded at": f"postgresql:///alice:{A}%40localhost/db",
    "database option": f"postgresql://localhost:5432/ice?dbname=alice:{A}@localhost",
}


@pytest.fixture
def default_server(postgres_server_url, tmp_path, monkeypatch):
    """The environment that lets an address without a user and password in it log in to the real test server."""
    parts = urlsplit(postgres_server_url or "")
    if (parts.hostname, parts.port or 5432, parts.username) != ("localhost", 5432, "telegram"):
        pytest.skip("needs the test server on localhost:5432 with the default user")
    passfile = tmp_path / "pgpass"
    passfile.write_text(f"*:*:*:*:{unquote(parts.password)}\n")
    passfile.chmod(0o600)
    environ = {"PGPASSFILE": str(passfile), "PGHOST": "localhost", "PGUSER": "telegram"}
    for name, value in environ.items():
        monkeypatch.setenv(name, value)
    with pytest.raises(psycopg2.OperationalError) as answer:
        psycopg2.connect(host="localhost", user="telegram", dbname=f"alice:{A}@localhost/db")
    assert leaked(str(answer.value), A), "the server's answer no longer quotes the name, so these tests prove nothing"
    return environ


@pytest.mark.parametrize("shape", MISREAD)
async def test_the_servers_answer_stays_hidden_when_the_address_is_misread(
    tmp_path, monkeypatch, caplog, default_server, shape
):
    result, waits = run_entrypoint(tmp_path, DATABASE_URL=MISREAD[shape], **default_server)
    assert leaked(result.stdout + result.stderr, A) == []
    assert shown_reasons(result.stdout) == [] and "Error: OperationalError. " in result.stdout
    assert (result.returncode, waits) == (1, ["2"] * 29)
    await listen(monkeypatch, MISREAD[shape], rounds=1)
    assert leaked(caplog.text, A) == [] and shown_reasons(caplog.text) == []
    assert "PostgreSQL LISTEN error: " in caplog.text and "ercent-encode" in caplog.text


OPTIONS = {
    "slash in the user, no server": f"postgresql://al/ice:{A}@{SERVER}",
    "host option": f"postgresql://user:{A}?host={B}@{SERVER}",
    "user option": f"postgresql://user:{A}@localhost:1/x?user={B}@{SERVER}",
    "dbname option": f"postgresql://user:{A}@localhost:1/x?dbname={B}@{SERVER}",
}


@pytest.mark.parametrize("shape", OPTIONS)
async def test_an_option_cut_out_of_the_password_hides_the_reason(tmp_path, monkeypatch, caplog, shape):
    result, _ = run_entrypoint(tmp_path, DATABASE_URL=OPTIONS[shape])
    await listen(monkeypatch, OPTIONS[shape], rounds=1)
    for text in (result.stdout + result.stderr, caplog.text):
        assert leaked(text, OPTIONS[shape]) == [] and shown_reasons(text) == [] and "ercent-encode" in text


def test_a_setting_that_cannot_be_read_gives_the_type_only(tmp_path):
    settings = settings_of(f"postgresql://user:{A}@{SERVER}") | {"POSTGRES_PORT": B}
    result, _ = run_entrypoint(tmp_path, **settings)
    assert (
        result.returncode == 1 and "Error: OperationalError. " in result.stdout and "integer value" not in result.stdout
    )


async def test_a_bad_option_in_the_url_gives_the_type_only(monkeypatch, caplog):
    await listen(monkeypatch, f"postgresql://user:{A}@{SERVER}?sslmode={B}", rounds=1)
    assert "PostgreSQL LISTEN error: ClientConfigurationError. " in caplog.text and "sslmode" not in caplog.text


# ============================================================================
# Everything that builds an engine
# ============================================================================


def run_command(
    tmp_path: Path, *command: str, db_url: str | None = None, postgres: str | None = None, **environ
) -> str:
    """Run a script or the command line as a pip user does, without the entrypoint. It must fail; returns its output."""
    if db_url:
        command += (f"--db-url={db_url}",)
    if postgres:
        command += (f"--postgres={postgres}",)
    env = {
        "PATH": os.environ["PATH"],
        "PYTHONUTF8": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
        "HOME": str(tmp_path),
        "BACKUP_PATH": str(tmp_path / "backups"),
        **environ,
    }
    result = subprocess.run([sys.executable, *command], cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)
    assert result.returncode != 0, result.stdout
    return result.stdout + result.stderr


@pytest.fixture
async def sqlite_archive(tmp_path) -> str:
    """A SQLite archive with one row to copy."""
    path = tmp_path / "source.db"
    manager = DatabaseManager(f"sqlite+aiosqlite:///{path}")
    await manager.init()
    async with manager.async_session_factory() as session:
        session.add(User(id=123456789, first_name="Test"))
        await session.commit()
    await manager.close()
    return str(path)


MIGRATION = "scripts/migrate-sqlite-to-postgres.py"


@pytest.mark.parametrize("shape", MISREAD)
async def test_a_misread_address_stays_hidden_in_the_health_check(caplog, default_server, shape):
    manager = DatabaseManager(MISREAD[shape])
    await manager.init()
    assert await manager.health_check() is False
    await manager.close()
    assert "Database health check failed: " in caplog.text and "ercent-encode" in caplog.text
    assert leaked(caplog.text, A) == [] and shown_reasons(caplog.text) == []


async def test_a_misread_address_stays_hidden_in_every_command(tmp_path, default_server, sqlite_archive):
    """A reachable server quotes the database name in its answer, and each command prints its error."""
    url = MISREAD["three slashes"]
    outputs = {
        "migration": run_command(tmp_path, MIGRATION, "-s", sqlite_archive, postgres=url, **default_server),
        "verification": run_command(
            tmp_path, MIGRATION, "--verify-only", "-s", sqlite_archive, postgres=url, **default_server
        ),
        "media paths": run_command(
            tmp_path, "scripts/migrate_media_paths.py", f"--media-path={tmp_path}", db_url=url, **default_server
        ),
    }
    for command in ("migrate", "stats", "list-chats"):
        outputs[command] = run_command(tmp_path, "-m", "telegram_archive", command, DATABASE_URL=url, **default_server)
    assert "Migration failed: " in outputs["migration"] and "Verification failed: " in outputs["verification"]
    for command, output in outputs.items():
        assert leaked(output, A) == [], command
        assert shown_reasons(output) == [] and "ercent-encode" in output, (command, output)


async def test_a_certain_address_still_shows_the_reason_in_every_command(tmp_path, caplog, role, sqlite_archive):
    name, server = role(RAW["at, slash"])
    url = f"postgresql://{name}:{quote(RAW['at, slash'], safe='')}@{server}/nowhere_pytest"
    manager = DatabaseManager(url)
    await manager.init()
    assert await manager.health_check() is False
    await manager.close()
    outputs = [
        caplog.text,
        run_command(tmp_path, MIGRATION, "-s", sqlite_archive, postgres=url),
        run_command(tmp_path, MIGRATION, "--verify-only", "-s", sqlite_archive, postgres=url),
        run_command(tmp_path, "-m", "telegram_archive", "migrate", DATABASE_URL=url),
    ]
    for output in outputs:
        assert 'database "nowhere_pytest" does not exist' in output and leaked(output, url) == []


async def test_a_raw_password_that_works_still_works(role):
    """SQLAlchemy reads a raw slash in a password. The address is uncertain, and the connection is as before."""
    name, server = role(RAW["slash"])
    manager = DatabaseManager(f"postgresql://{name}:{RAW['slash']}@{server}/{name}")
    await manager.init()
    assert await manager.health_check() is True
    await manager.close()


def test_a_sqlite_path_is_always_certain():
    assert database_address_is_certain("sqlite+aiosqlite:////data/me@home/archive.db")


@pytest.mark.parametrize("shape", RAW)
async def test_opening_the_database_never_quotes_a_raw_password(caplog, shape):
    caplog.set_level(logging.DEBUG)
    url = f"postgresql://localhost:{RAW[shape]}@{SERVER}"
    manager = DatabaseManager(url)
    try:
        await manager.init()
        await manager.health_check()
    except Exception:
        logging.getLogger("test").exception("startup failed")
    finally:
        await manager.close()
    assert leaked(caplog.text, url) == []


async def test_an_unreadable_url_says_what_to_do():
    with pytest.raises(ValueError, match="ercent-encode") as caught:
        await DatabaseManager(f"postgresql://user:{RAW['at, colon']}@{SERVER}").init()
    assert caught.value.__suppress_context__


@pytest.mark.parametrize("shape", ["at, colon", "at, slash", "digits, slash"])
def test_the_media_path_script_never_prints_a_raw_password(tmp_path, shape):
    url = f"postgresql://localhost:{RAW[shape]}@{SERVER}"
    output = run_command(
        tmp_path, "scripts/migrate_media_paths.py", "--dry-run", f"--media-path={tmp_path}", db_url=url
    )
    assert leaked(output, url) == []


def test_a_webhook_url_the_parser_refuses_is_not_quoted(monkeypatch, tmp_path, caplog):
    caplog.set_level(logging.DEBUG)
    monkeypatch.setenv("BACKUP_PATH", str(tmp_path))
    monkeypatch.setenv("EVENT_WEBHOOK_ENABLED", "true")
    monkeypatch.setenv("EVENT_WEBHOOK_URL", f"https://user:{RAW['compatibility character']}@hooks.example.invalid/x")
    try:
        assert Config().event_webhook_enabled is False
    except ValueError as e:
        caplog.records.append(logging.LogRecord("test", logging.ERROR, "", 0, f"Configuration error: {e}", None, None))
    assert leaked("\n".join(r.getMessage() for r in caplog.records), RAW["compatibility character"]) == []
