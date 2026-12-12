"""Sign every viewer out before a rollback from v10 to 9.14.2.

v10 stores SHA-256 of each viewer cookie in ``viewer_sessions``. A 9.x viewer
compares the cookie with that column as is, so after a rollback a stored digest
would work as a cookie. This script deletes every row of ``viewer_sessions``
and nothing else. Share links (``viewer_tokens``) and the archive stay as they
are. Users sign in again after the rollback.

Run it once, with both containers stopped, in the restored 9.14.2 viewer
service, so it reads that service's database settings::

    docker compose run --no-deps --rm -T --entrypoint python telegram-viewer \\
        - --revoke-all < scripts/prepare_viewer_rollback.py

The script runs from standard input and imports only SQLAlchemy and the
database driver the viewer image already has. It:

- refuses any command other than ``--revoke-all`` (exit 2);
- refuses a database whose Alembic revision is not exactly ``044``;
- never creates a database, a directory or a table, and runs no migration;
  SQLite opens an existing file in read-write mode only (SQLite itself may
  add its usual ``-wal``/``-shm``/``-journal`` files next to it);
- after the commit, checks on a new connection that ``viewer_sessions`` is
  empty, that the revision is still ``044`` and that every share link row is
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
from urllib.parse import quote, quote_plus, unquote, urlsplit

EXPECTED_REVISION = "044"
COMMAND = "--revoke-all"
USAGE = f"usage: python - {COMMAND} < scripts/prepare_viewer_rollback.py"

EXIT_OK = 0
EXIT_FAILED = 1
EXIT_USAGE = 2


class RollbackCheckFailed(Exception):
    """A precondition or a post-commit check failed. The message holds no values."""


def resolve_database_url(environ: Mapping[str, str]) -> str:
    """Return the URL the 9.14.2 viewer would open, without touching the disk.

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


def _sqlite_file(database: str | None, query: Mapping[str, object]) -> str:
    """The absolute path of the file a SQLite URL names, or refuse the URL.

    Accepts a plain path, or a ``file:`` URI with ``uri=true``. Refuses an
    in-memory database, unknown query parameters and repeated ones.
    """
    unknown = set(query) - _SQLITE_OPTIONS - {"uri"}
    if unknown or any(not isinstance(value, str) for value in query.values()):
        raise RollbackCheckFailed("this SQLite database setting is not supported here")
    uri = str(query.get("uri", "false")).lower()
    if uri not in _TRUE | _FALSE:
        raise RollbackCheckFailed("this SQLite database setting is not supported here")
    if not database or database == ":memory:":
        raise RollbackCheckFailed("this SQLite database setting is not supported here")
    if uri in _FALSE:
        # Without uri=true SQLite reads "file:..." as a plain file name.
        if database.startswith("file:"):
            raise RollbackCheckFailed("this SQLite database setting is not supported here")
        return os.path.abspath(database)
    parts = urlsplit(database)
    if (
        parts.scheme != "file"
        or parts.netloc not in ("", "localhost")
        or parts.query
        or parts.fragment
        or not parts.path
    ):
        raise RollbackCheckFailed("this SQLite database setting is not supported here")
    return os.path.abspath(unquote(parts.path))


def _open_engine(url: str):
    """An engine that can only reach an existing database."""
    from sqlalchemy.engine import URL, make_url
    from sqlalchemy.ext.asyncio import create_async_engine
    from sqlalchemy.pool import NullPool

    parsed = make_url(url)
    backend = parsed.get_backend_name()
    if backend == "sqlite":
        path = _sqlite_file(parsed.database, parsed.query)
        if not os.path.isfile(path):
            raise RollbackCheckFailed("the SQLite database file does not exist")
        # mode=rw: open the existing file, never create one. Connection
        # options the viewer passes in its URL, such as timeout, stay.
        options = {key: value for key, value in parsed.query.items() if key in _SQLITE_OPTIONS}
        parsed = URL.create(
            parsed.drivername,
            database=f"file:{quote(path)}",
            query={**options, "mode": "rw", "uri": "true"},
        )
    elif backend != "postgresql":
        raise RollbackCheckFailed("only SQLite and PostgreSQL are supported")
    return create_async_engine(parsed, poolclass=NullPool, hide_parameters=True)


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
    """Delete every viewer session in one transaction, then verify on a new connection."""
    from sqlalchemy import text

    async with engine.begin() as conn:
        revisions, _, links_before = await _read_state(conn)
        _check_revision(revisions)
        await conn.execute(text("DELETE FROM viewer_sessions"))
    await verify(engine, links_before)


async def verify(engine, links_before: str) -> None:
    """The post-commit check. Raises unless the revocation holds and nothing else moved."""
    async with engine.connect() as conn:
        revisions, sessions, links_after = await _read_state(conn)
    if list(revisions) != [EXPECTED_REVISION]:
        raise RollbackCheckFailed(f"the revision changed from {EXPECTED_REVISION} during the run")
    if sessions != 0:
        raise RollbackCheckFailed("viewer_sessions is not empty after the commit; is a viewer still running?")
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
    print("prepare_viewer_rollback: every viewer login is revoked; share links and the archive are unchanged.")
    return EXIT_OK


def main() -> None:
    sys.exit(asyncio.run(run(sys.argv[1:], os.environ)))


if __name__ == "__main__":
    main()
