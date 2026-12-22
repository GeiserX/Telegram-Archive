"""Sign every viewer out before a rollback from v10 to the 9.x release you ran before.

That is 9.14.2 or later; 9.15.1 is the latest 9.x release.

v10 stores SHA-256 of each viewer cookie in ``viewer_sessions``. A 9.x viewer
compares the cookie with that column as is, so after a rollback a stored digest
would work as a cookie. This script deletes every row of ``viewer_sessions``
and v10's clean-stop record (``viewer_clean_stop`` in ``metadata``), and
nothing else. Share links (``viewer_tokens``) and the archive stay as they
are. Users sign in again after the rollback. A later return to v10 clears the
stored push subscriptions at its first start.

Run it once, with both containers stopped, in the restored 9.x viewer
service, so it reads that service's database settings::

    docker compose run --no-deps --rm -T --entrypoint python telegram-viewer \\
        - --revoke-all < scripts/prepare_viewer_rollback.py

The script runs from standard input and imports only SQLAlchemy, the
database driver and python-dotenv, which the viewer image already has. Like the
9.x viewer, it first loads a ``.env`` file without overriding variables that
are already set. It:

- refuses any command other than ``--revoke-all`` (exit 2);
- refuses a database whose Alembic revision is not exactly ``044``;
- never creates a database, a directory or a table, and runs no migration;
  SQLite opens an existing file in read-write mode only (SQLite itself may
  add its usual ``-wal``/``-shm``/``-journal`` files next to it);
- after the commit, checks on a new connection that ``viewer_sessions`` is
  empty, that the clean-stop record is gone, that the revision is still ``044`` and that every share link row is
  unchanged;
- prints fixed messages only: no URL, path, host, token or user name.

Exit 0 means the check passed and the viewer may start. Any other exit code
means do not start the viewer.
"""

from __future__ import annotations

import asyncio
import hashlib
import os
import sys
from collections.abc import Mapping, Sequence
from urllib.parse import quote, quote_plus, urlsplit

EXPECTED_REVISION = "044"
COMMAND = "--revoke-all"
CLEAN_STOP_KEY = "viewer_clean_stop"
USAGE = f"usage: python scripts/prepare_viewer_rollback.py {COMMAND}"

EXIT_OK = 0
EXIT_FAILED = 1
EXIT_USAGE = 2


class RollbackCheckFailed(Exception):
    """A precondition or a post-commit check failed. The message holds no values."""


def resolve_database_url(environ: Mapping[str, str]) -> str:
    """Return the URL the restored 9.x viewer would open, without touching the disk.

    Mirrors ``DatabaseManager._build_database_url`` in
    ``telegram_archive/db/base.py`` (unchanged since 9.14.2), minus its
    ``os.makedirs`` call: this script must not create a directory.
    tests/test_prepare_viewer_rollback.py keeps the two in step.
    """
    database_url = environ.get("DATABASE_URL")
    if database_url:
        return _to_async_url(database_url)

    db_type = environ.get("DB_TYPE", "sqlite").lower()
    if db_type in ("postgresql", "postgres"):
        host = environ.get("POSTGRES_HOST", "localhost")
        port = environ.get("POSTGRES_PORT", "5432")
        user = quote_plus(environ.get("POSTGRES_USER", "telegram"))
        password = quote_plus(environ.get("POSTGRES_PASSWORD", ""))
        database = environ.get("POSTGRES_DB", "telegram_backup")
        return f"postgresql+asyncpg://{user}:{password}@{host}:{port}/{database}"

    db_path = environ.get("DATABASE_PATH")
    if not db_path:
        db_dir = environ.get("DATABASE_DIR")
        if db_dir:
            db_path = os.path.join(db_dir, "telegram_backup.db")
    if not db_path:
        db_path = environ.get("DB_PATH")
    if not db_path:
        db_path = os.path.join(environ.get("BACKUP_PATH", "/data/backups"), "telegram_backup.db")
    return f"sqlite+aiosqlite:///{os.path.abspath(db_path)}"


def _to_async_url(url: str) -> str:
    if url.startswith("sqlite:///"):
        return url.replace("sqlite:///", "sqlite+aiosqlite:///")
    if url.startswith("postgresql://"):
        return url.replace("postgresql://", "postgresql+asyncpg://")
    if url.startswith("postgres://"):
        return url.replace("postgres://", "postgresql+asyncpg://")
    return url


# Connection options SQLAlchemy's SQLite dialects take from the URL query.
# They change how the file is opened, never which file.
_SQLITE_OPTIONS = frozenset({"timeout", "check_same_thread", "isolation_level", "cached_statements", "detect_types"})
_TRUE = frozenset({"true", "1", "yes", "on"})
_FALSE = frozenset({"false", "0", "no", "off"})
_UNSUPPORTED = "this SQLite database setting is not supported here"


def _file_uri(path: str, *, path_module=None, windows: bool | None = None) -> str:
    """A SQLite URI for ``path`` as written: SQLite, not this script, resolves it."""
    if path_module is None:
        path_module = os.path
    if windows is None:
        windows = os.name == "nt"
    if windows and path_module.isabs(path):
        if path.startswith("\\\\?\\UNC\\"):
            path = "\\\\" + path[8:]
        elif path.startswith("\\\\?\\"):
            path = path[4:]
        path = path.replace("\\", "/")
        if not path.startswith("/"):
            path = "/" + path
        return "file://" + quote(path, safe="/:")
    if path_module.isabs(path):
        return "file://" + quote(path)
    return "file:" + quote(path)


def _viewer_uri(url) -> str:
    """The file the viewer's SQLite URL opens, as a SQLite URI without options.

    Accepts a plain path, or a ``file:`` URI with ``uri=true``. Refuses an
    in-memory database, unknown query parameters and repeated ones. The file
    name is the one SQLAlchemy's own SQLite dialect hands to ``sqlite3`` for
    this URL, so the script reads the URL exactly as the viewer does: a plain
    path goes through SQLAlchemy's normalisation, a URI does not.
    """
    from sqlalchemy.ext.asyncio import create_async_engine
    from sqlalchemy.pool import NullPool

    query, database = url.query, url.database
    unknown = set(query) - _SQLITE_OPTIONS - {"uri"}
    if unknown or any(not isinstance(value, str) for value in query.values()):
        raise RollbackCheckFailed(_UNSUPPORTED)
    uri = str(query.get("uri", "false")).lower()
    if uri not in _TRUE | _FALSE:
        raise RollbackCheckFailed(_UNSUPPORTED)
    if not database or database == ":memory:":
        raise RollbackCheckFailed(_UNSUPPORTED)
    if uri in _FALSE and database.startswith("file:"):
        # Without uri=true SQLite reads "file:..." as a plain file name.
        raise RollbackCheckFailed(_UNSUPPORTED)
    if uri in _TRUE:
        parts = urlsplit(database)
        if parts.scheme != "file" or parts.netloc not in ("", "localhost") or parts.query or parts.fragment:
            raise RollbackCheckFailed(_UNSUPPORTED)
    # Creating an engine opens nothing; it only builds the dialect.
    args, kwargs = create_async_engine(url, poolclass=NullPool).dialect.create_connect_args(url)
    if len(args) != 1 or not isinstance(args[0], str):
        raise RollbackCheckFailed(_UNSUPPORTED)
    return args[0] if kwargs.get("uri") else _file_uri(args[0])


def _main_file(conn) -> str:
    """The file SQLite has open as the main database of ``conn``."""
    for _, name, path in conn.execute("PRAGMA database_list").fetchall():
        if name == "main" and path:
            return path
    raise RollbackCheckFailed(_UNSUPPORTED)


def _identity(path: str) -> tuple[int, int]:
    st = os.stat(path)
    return st.st_dev, st.st_ino


_HOT_ROLLBACK_MESSAGE = "a hot rollback journal is present: with the backup and viewer stopped, run one query on the database read-write with sqlite3 (for example `PRAGMA quick_check;`), then run this script again"


def _sqlite_open_error_message(error) -> str:
    """Classify SQLite's read-only hot-journal error without exposing driver details."""
    code = getattr(error, "sqlite_errorcode", None)
    if code is not None:
        return _HOT_ROLLBACK_MESSAGE if code == 776 else "the SQLite database file does not exist"
    if "attempt to write a readonly database" in str(error).lower():
        return _HOT_ROLLBACK_MESSAGE
    return "the SQLite database file does not exist"


def _open_viewer_file(viewer_uri: str) -> tuple[str, tuple[int, int]]:
    """Ask SQLite which file the viewer's URL opens, read-only, so nothing is created."""
    import sqlite3

    try:
        conn = sqlite3.connect(f"{viewer_uri}?mode=ro", uri=True)
    except sqlite3.Error as error:
        raise RollbackCheckFailed(_sqlite_open_error_message(error)) from None
    try:
        conn.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchall()
        path = _main_file(conn)
        return path, _identity(path)
    except sqlite3.Error as error:
        raise RollbackCheckFailed(_sqlite_open_error_message(error)) from None
    finally:
        conn.close()


def _open_engine(url: str):
    """An engine that can only reach the existing database the viewer opens."""
    from sqlalchemy import event
    from sqlalchemy.engine import URL, make_url
    from sqlalchemy.ext.asyncio import create_async_engine
    from sqlalchemy.pool import NullPool

    parsed = make_url(url)
    backend = parsed.get_backend_name()
    expected = None
    if backend == "sqlite":
        path, expected = _open_viewer_file(_viewer_uri(parsed))
        # mode=rw: open the existing file, never create one. Connection
        # options the viewer passes in its URL, such as timeout, stay.
        options = {key: value for key, value in parsed.query.items() if key in _SQLITE_OPTIONS}
        parsed = URL.create(
            parsed.drivername,
            database=_file_uri(path),
            query={**options, "mode": "rw", "uri": "true"},
        )
    elif backend != "postgresql":
        raise RollbackCheckFailed("only SQLite and PostgreSQL are supported")
    engine = create_async_engine(parsed, poolclass=NullPool, hide_parameters=True)
    if expected is not None:

        @event.listens_for(engine.sync_engine, "connect")
        def _same_file(dbapi_connection, _record):
            # Every connection, before any statement, must hold the file the
            # viewer opens: same device and inode, whatever the path said.
            cursor = dbapi_connection.cursor()
            try:
                cursor.execute("PRAGMA database_list")
                files = [row[2] for row in cursor.fetchall() if row[1] == "main"]
            finally:
                cursor.close()
            if len(files) != 1 or not files[0] or _identity(files[0]) != expected:
                raise RollbackCheckFailed("the SQLite file opened is not the viewer's database")

    return engine


async def _read_state(conn) -> tuple[list[str], int, str]:
    """Revision rows, viewer_sessions row count and a digest of every share link row."""
    from sqlalchemy import text

    revisions = [row[0] for row in (await conn.execute(text("SELECT version_num FROM alembic_version"))).all()]
    sessions = (await conn.execute(text("SELECT COUNT(*) FROM viewer_sessions"))).scalar_one()
    links = (await conn.execute(text("SELECT * FROM viewer_tokens ORDER BY id"))).all()
    digest = hashlib.sha256(repr([tuple(row) for row in links]).encode()).hexdigest()
    return revisions, sessions, digest


def _check_revision(revisions: Sequence[str]) -> None:
    if list(revisions) != [EXPECTED_REVISION]:
        raise RollbackCheckFailed(f"the database is not at revision {EXPECTED_REVISION}; nothing was changed")


async def revoke_all(engine) -> None:
    """Delete every viewer session and the clean-stop record in one transaction, then verify."""
    from sqlalchemy import text

    async with engine.begin() as conn:
        revisions, _, links_before = await _read_state(conn)
        _check_revision(revisions)
        await conn.execute(text("DELETE FROM viewer_sessions"))
        await conn.execute(text("DELETE FROM metadata WHERE key = :key"), {"key": CLEAN_STOP_KEY})
    await verify(engine, links_before)


async def verify(engine, links_before: str) -> None:
    """The post-commit check. Raises unless the revocation holds and nothing else moved."""
    from sqlalchemy import text

    async with engine.connect() as conn:
        revisions, sessions, links_after = await _read_state(conn)
        query = text("SELECT COUNT(*) FROM metadata WHERE key = :key")
        records = (await conn.execute(query, {"key": CLEAN_STOP_KEY})).scalar_one()
    if list(revisions) != [EXPECTED_REVISION]:
        raise RollbackCheckFailed(f"the revision changed from {EXPECTED_REVISION} during the run")
    if sessions != 0:
        raise RollbackCheckFailed("viewer_sessions is not empty after the commit; is a viewer still running?")
    if records != 0:
        raise RollbackCheckFailed("the clean-stop record is still there after the commit; is a viewer still running?")
    if links_after != links_before:
        raise RollbackCheckFailed("share links changed during the run; is a viewer still running?")


async def run(argv: Sequence[str], environ: Mapping[str, str]) -> int:
    if list(argv) != [COMMAND]:
        print(USAGE, file=sys.stderr)
        return EXIT_USAGE
    engine = None
    try:
        engine = _open_engine(resolve_database_url(environ))
        await revoke_all(engine)
    except RollbackCheckFailed as e:
        print(f"prepare_viewer_rollback: FAILED: {e}. Do not start the viewer.", file=sys.stderr)
        return EXIT_FAILED
    except Exception as e:
        # The class name only: driver messages can carry hosts, paths or values.
        print(
            f"prepare_viewer_rollback: FAILED ({type(e).__name__}). Do not start the viewer.",
            file=sys.stderr,
        )
        return EXIT_FAILED
    finally:
        if engine is not None:
            await engine.dispose()
    print(
        "prepare_viewer_rollback: every viewer login is revoked and the clean-stop record is removed; "
        "share links and the archive are unchanged."
    )
    return EXIT_OK


def _viewer_dotenv_dir() -> str:
    """The folder where the 9.x viewer starts its search for ``.env``.

    9.x calls ``load_dotenv()`` when ``telegram_archive/config.py`` is
    imported. python-dotenv then searches upwards from the folder of that
    file. Without an importable 9.x package, start in the current folder,
    which the rollback guide sets to the restored project.
    """
    import importlib.util

    try:
        spec = importlib.util.find_spec("telegram_archive")
    except (ImportError, ValueError):
        spec = None
    if spec is not None and spec.submodule_search_locations:
        return os.path.abspath(list(spec.submodule_search_locations)[0])
    return os.getcwd()


def _find_dotenv(start: str) -> str | None:
    """The first ``.env`` file from ``start`` upwards, as python-dotenv finds it."""
    current = os.path.abspath(start)
    while True:
        candidate = os.path.join(current, ".env")
        if os.path.isfile(candidate):
            return candidate
        parent = os.path.dirname(current)
        if parent == current:
            return None
        current = parent


def load_viewer_dotenv() -> None:
    """Load the ``.env`` the 9.x viewer loads. Variables already set win, as in 9.x."""
    path = _find_dotenv(_viewer_dotenv_dir())
    if path is None:
        return
    try:
        from dotenv import load_dotenv
    except ImportError:
        raise RollbackCheckFailed(
            "a .env file is present but python-dotenv is missing; run this in the 9.x viewer environment"
        ) from None
    load_dotenv(path)


def main() -> None:
    try:
        load_viewer_dotenv()
    except RollbackCheckFailed as e:
        print(f"prepare_viewer_rollback: FAILED: {e}. Do not start the viewer.", file=sys.stderr)
        sys.exit(EXIT_FAILED)
    sys.exit(asyncio.run(run(sys.argv[1:], os.environ)))


if __name__ == "__main__":
    main()
