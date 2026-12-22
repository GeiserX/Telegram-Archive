"""Shared pytest fixtures.

The point of this file is ``real_adapter``: a genuine :class:`DatabaseAdapter`
bound to a genuine engine, parameterised over SQLite *and* PostgreSQL.

Why it exists
-------------
Most adapter tests build a ``MagicMock`` DatabaseManager and assert that
``session.execute`` was awaited. That proves the Python branch was taken; it
does not prove the statement compiles, and it certainly does not prove the
database accepts it. Every dialect-specific branch in ``telegram_archive/db/adapter.py``
(``sqlite_insert`` vs ``pg_insert``, ``SELECT ... FOR UPDATE`` vs the SQLite
no-op-write lock, ``ilike`` escaping) is therefore untested against the backend
it exists for. A test that cannot go red is not a test.

Using it
--------
Request ``real_adapter`` (or ``real_db`` for the manager itself) and the test
runs twice: once on a throwaway SQLite file, once on PostgreSQL. The PostgreSQL
leg skips cleanly when no server is reachable, so a laptop without Docker still
gets a green suite — it just gets half the coverage, and says so.

Pointing it at a server
-----------------------
``TEST_POSTGRES_URL`` (preferred) or ``DATABASE_URL``. Either way the suite
connects to the *server* in that URL but never reads or writes the database
named in it: it creates and uses a dedicated ``telegram_archive_pytest``
database, whose ``public`` schema is dropped and rebuilt once per session.
"""

import atexit
import os
import tempfile
from urllib.parse import urlsplit, urlunsplit

import pytest

# Config() creates BACKUP_PATH (default /data/backups) at construction, and /
# is read-only here — so every test module that builds a real Config without
# its own tmp path only passed when an alphabetically earlier module had
# already set the variable. Set a safe default before any test imports Config;
# tests that patch.dict(os.environ, ..., clear=True) are unaffected.
if "BACKUP_PATH" not in os.environ:
    _backup_path_dir = tempfile.TemporaryDirectory(prefix="telegram-archive-tests-")
    atexit.register(_backup_path_dir.cleanup)
    os.environ["BACKUP_PATH"] = _backup_path_dir.name
import sqlalchemy as sa
from sqlalchemy import text

from telegram_archive import session_lock
from telegram_archive.db.adapter import DatabaseAdapter
from telegram_archive.db.base import DatabaseManager
from telegram_archive.db.models import Base


@pytest.fixture(autouse=True)
def _no_session_lock_in_process(request, monkeypatch):
    """Keep in-process entry point tests away from the real session lock.

    Most of them run ``main()`` with a mocked Config, so the lock file would be
    created next to a mock's path and held for the rest of the run.
    tests/test_session_lock.py tests the real lock, mostly in child processes.
    """
    if request.module.__name__.rsplit(".", 1)[-1] == "test_session_lock":
        return
    monkeypatch.setattr(session_lock, "hold_session_lock", lambda lock_dir: True)


# Backends every ``real_adapter`` test runs against. PostgreSQL is a
# first-class supported backend, so it is in this list unconditionally and is
# skipped only when no server answers.
REAL_BACKENDS = ("sqlite", "postgresql")

# The suite owns this database entirely and recreates its schema each session.
# It is never the database named in TEST_POSTGRES_URL/DATABASE_URL.
POSTGRES_TEST_DB = "telegram_archive_pytest"

_POSTGRES_SCHEMES = ("postgresql", "postgres")

# Skip reason for the PostgreSQL leg. .github/workflows/tests.yml greps pytest's
# `-rs` output for this exact string and fails the job if it appears: in CI a
# skipped PostgreSQL leg is a broken service container, not a valid outcome.
# Change it here and there together.
NO_POSTGRES_REASON = "no PostgreSQL server reachable — set TEST_POSTGRES_URL or DATABASE_URL"


def rewrite_url(url: str, *, driver: str | None = None, database: str | None = None) -> str:
    """Return ``url`` with its DBAPI driver and/or database name replaced.

    ``postgres://`` is normalised to ``postgresql://`` because SQLAlchemy 2.x
    rejects the legacy scheme outright.
    """
    parts = urlsplit(url)
    backend = parts.scheme.split("+", 1)[0]
    if backend == "postgres":
        backend = "postgresql"
    scheme = f"{backend}+{driver}" if driver else backend
    path = f"/{database}" if database is not None else parts.path
    return urlunsplit((scheme, parts.netloc, path, parts.query, parts.fragment))


def _configured_postgres_url() -> str | None:
    """Read the PostgreSQL URL the developer or CI supplied, if any."""
    for var in ("TEST_POSTGRES_URL", "DATABASE_URL"):
        raw = (os.getenv(var) or "").strip()
        if raw and urlsplit(raw).scheme.split("+", 1)[0] in _POSTGRES_SCHEMES:
            return raw
    return None


@pytest.fixture(scope="session")
def postgres_server_url() -> str | None:
    """A reachable PostgreSQL server URL, or ``None``.

    Probing here (once per session) is what lets the PostgreSQL leg skip
    cleanly instead of erroring on every test that wants it.
    """
    url = _configured_postgres_url()
    if not url:
        return None
    engine = sa.create_engine(rewrite_url(url, driver="psycopg2"), connect_args={"connect_timeout": 5})
    try:
        with engine.connect() as conn:
            conn.execute(text("SELECT 1"))
    except Exception as exc:  # pragma: no cover - depends on the environment
        # Type name only: a connection error can carry the host and user.
        print(f"PostgreSQL leg disabled: {type(exc).__name__} while probing the configured server")
        return None
    finally:
        engine.dispose()
    return url


def create_postgres_database(server_url: str, database: str) -> str:
    """Create ``database`` on ``server_url`` with an empty ``public`` schema.

    Returns the asyncpg URL for it. Safe to call repeatedly: the database is
    created only if missing, and its schema is always reset, so a run never
    inherits objects from the previous one.
    """
    admin = sa.create_engine(
        rewrite_url(server_url, driver="psycopg2"),
        isolation_level="AUTOCOMMIT",
        connect_args={"connect_timeout": 5},
    )
    try:
        with admin.connect() as conn:
            exists = conn.execute(text("SELECT 1 FROM pg_database WHERE datname = :name"), {"name": database}).scalar()
            if not exists:
                # Identifier is a module constant, never user input.
                conn.execute(text(f'CREATE DATABASE "{database}"'))
    finally:
        admin.dispose()

    target = sa.create_engine(
        rewrite_url(server_url, driver="psycopg2", database=database),
        connect_args={"connect_timeout": 5},
    )
    try:
        with target.begin() as conn:
            conn.execute(text("DROP SCHEMA IF EXISTS public CASCADE"))
            conn.execute(text("CREATE SCHEMA public"))
    finally:
        target.dispose()

    return rewrite_url(server_url, driver="asyncpg", database=database)


@pytest.fixture
def require_postgres(postgres_server_url: str | None) -> str:
    """Skip the requesting test unless a PostgreSQL server is reachable."""
    if not postgres_server_url:
        pytest.skip(NO_POSTGRES_REASON)
    return postgres_server_url


@pytest.fixture(scope="session")
def make_postgres_database(postgres_server_url: str | None):
    """Factory: ``name -> (asyncpg url, psycopg2 url)`` for a clean database.

    Used by the schema-parity harness, which needs two independent databases to
    build the ORM schema and the Alembic schema side by side.
    """

    def factory(name: str) -> tuple[str, str]:
        if not postgres_server_url:
            raise RuntimeError("no PostgreSQL server reachable")
        async_url = create_postgres_database(postgres_server_url, name)
        return async_url, rewrite_url(async_url, driver="psycopg2")

    return factory


@pytest.fixture(scope="session")
def postgres_test_url(postgres_server_url: str | None) -> str | None:
    """asyncpg URL for a dedicated, ORM-provisioned PostgreSQL test database."""
    if not postgres_server_url:
        return None
    async_url = create_postgres_database(postgres_server_url, POSTGRES_TEST_DB)
    sync_engine = sa.create_engine(
        rewrite_url(postgres_server_url, driver="psycopg2", database=POSTGRES_TEST_DB),
        connect_args={"connect_timeout": 5},
    )
    try:
        with sync_engine.begin() as conn:
            Base.metadata.create_all(conn)
    finally:
        sync_engine.dispose()
    return async_url


async def _truncate_all(manager: DatabaseManager) -> None:
    """Empty every ORM table so each test starts from a known state."""
    tables = ", ".join(f'"{table.name}"' for table in Base.metadata.sorted_tables)
    async with manager.engine.begin() as conn:
        await conn.execute(text(f"TRUNCATE TABLE {tables} RESTART IDENTITY CASCADE"))


@pytest.fixture(params=REAL_BACKENDS)
async def real_db(request, postgres_test_url, tmp_path):
    """An initialised :class:`DatabaseManager` on a real engine, per backend."""
    if request.param == "postgresql":
        if not postgres_test_url:
            pytest.skip(NO_POSTGRES_REASON)
        manager = DatabaseManager(postgres_test_url)
        await manager.init()
        await _truncate_all(manager)
    else:
        manager = DatabaseManager(f"sqlite+aiosqlite:///{tmp_path / 'archive.db'}")
        await manager.init()

    try:
        yield manager
    finally:
        await manager.close()


@pytest.fixture
async def real_adapter(real_db):
    """A :class:`DatabaseAdapter` whose SQL is really compiled and really run."""
    return DatabaseAdapter(real_db)


# ---------------------------------------------------------------------------
# Scope-honouring stand-ins for the two chat-list adapter methods
# ---------------------------------------------------------------------------
#
# /api/chats pushes the viewer's entitlement into SQL (``scope=``) instead of
# loading every chat and filtering in Python. A plain ``AsyncMock`` that hands
# back a fixed list whatever ``scope`` says therefore proves nothing about
# filtering — it would stay green if the route dropped the scope entirely,
# which is exactly the entitlement bypass these tests exist to catch.
#
# ``scoped_chat_source`` builds fakes that apply the scope the way a database
# would. The rule check below is deliberately written out by hand rather than
# delegated to ``ChatScope.allows``: the endpoint tests must fail when the
# route builds the WRONG scope, and reusing the production predicate would hide
# a scope whose fields are all None. (That the SQL and ``allows`` agree is a
# separate claim, proved against a real engine in
# tests/test_chat_scope_equivalence.py.)


def chat_row_in_scope(row: dict, scope) -> bool:
    """Independent restatement of the three visibility rules, for test fakes."""
    if scope is None:
        return True
    if scope.ids is not None and row["id"] not in scope.ids:
        return False
    if scope.accounts is not None and row["account_id"] not in scope.accounts:
        return False
    if scope.refs is not None and row["ref"] not in scope.refs:
        return False
    return True


PRIVATE_CHAT_TYPE = "private"


def chat_row_is_displayed_copy(row: dict, rows: list[dict], scope) -> bool:
    """Independent restatement of the 8.12 folding rule, for test fakes.

    A non-private chat several entitled accounts hold is shown once, through
    its lowest entitled account. Written out by hand for the same reason
    ``chat_row_in_scope`` is: a route that forgets to ask for folding, or asks
    for it with the wrong scope, has to fail here rather than be carried by
    the production predicate.
    """
    if row.get("type") == PRIVATE_CHAT_TYPE:
        return True
    return not any(
        other["id"] == row["id"]
        and other.get("type") != PRIVATE_CHAT_TYPE
        and other["account_id"] < row["account_id"]
        and chat_row_in_scope(other, scope)
        for other in rows
    )


def chat_row_accounts(row: dict, rows: list[dict], scope) -> list[int]:
    """The entitled account ids a folded row names, ascending — test-fake twin."""
    if row.get("type") == PRIVATE_CHAT_TYPE:
        return [row["account_id"]]
    holders = {
        other["account_id"]
        for other in rows
        if other["id"] == row["id"] and other.get("type") != PRIVATE_CHAT_TYPE and chat_row_in_scope(other, scope)
    }
    return sorted(holders) or [row["account_id"]]


def scoped_chat_source(rows: list[dict]):
    """``(get_all_chats, get_chat_count, get_visible_chat_pairs)`` fakes over ``rows``.

    All three honour ``scope`` through the same predicate the real adapter
    compiles to SQL, so a route that switches between them keeps reading the
    same visibility rules here as it does in production.

    ``fold_shared`` is honoured the same way, including the ``accounts`` field
    the real adapter attaches, so a route test sees the row set and the badge
    data production would produce.

    ``archived``/``folder_id``/``search`` are ignored: callers that need those
    pass rows already narrowed to the case under test.
    """

    def _visible(scope, fold_shared):
        selected = [row for row in rows if chat_row_in_scope(row, scope)]
        if fold_shared:
            selected = [row for row in selected if chat_row_is_displayed_copy(row, rows, scope)]
        materialised = [dict(row) for row in selected]
        if fold_shared:
            for built, source in zip(materialised, selected, strict=True):
                built["accounts"] = chat_row_accounts(source, rows, scope)
        return materialised

    async def get_all_chats(
        limit=None,
        offset=0,
        search=None,
        archived=None,
        folder_id=None,
        *,
        account_id=None,
        scope=None,
        fold_shared=False,
        with_preview=False,
        senders=None,
    ):
        visible = _visible(scope, fold_shared)
        return visible[offset:] if limit is None else visible[offset : offset + limit]

    async def get_chat_count(
        search=None, archived=None, folder_id=None, *, account_id=None, scope=None, fold_shared=False
    ):
        return len(_visible(scope, fold_shared))

    async def get_visible_chat_pairs(scope):
        # The account is half the key: a bare id names two chats once two
        # accounts archive into one database.
        return {(row["account_id"], row["id"]) for row in rows if chat_row_in_scope(row, scope)}

    return get_all_chats, get_chat_count, get_visible_chat_pairs
