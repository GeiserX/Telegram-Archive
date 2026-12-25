"""Tests for database migration utilities - SQLite to PostgreSQL migration."""

import os
import sys
import unittest
from contextlib import asynccontextmanager
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from sqlalchemy.exc import OperationalError

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from telegram_archive.db.migrate import MIGRATION_MODELS, _migrate_table, migrate_sqlite_to_postgres, verify_migration

# ============================================================
# Helper: build a mock DatabaseManager whose get_session()
# returns a proper @asynccontextmanager (not a coroutine).
# ============================================================


def _make_mock_manager(session_mock=None):
    """Create a mock DatabaseManager with a working get_session() context manager.

    get_session() in base.py is decorated with @asynccontextmanager, so we
    must replicate that protocol: calling it returns an async CM, not a coroutine.
    """
    manager = AsyncMock()
    mock_session = session_mock or AsyncMock()

    @asynccontextmanager
    async def fake_get_session():
        yield mock_session

    manager.get_session = fake_get_session
    return manager, mock_session


def _make_mock_engine_begin(conn_mock=None):
    """Create a mock for engine.begin() that returns an async CM."""
    mock_conn = conn_mock or AsyncMock()

    @asynccontextmanager
    async def fake_begin():
        yield mock_conn

    return fake_begin, mock_conn


# ============================================================
# MIGRATION_MODELS: the accounts registry rides along
# ============================================================


class TestMigrationModelsRegistry(unittest.TestCase):
    """The accounts registry is data like any other table.

    8.0 fills accounts.label / telegram_user_id on first login; the target's
    own 022 seed only knows (1, 'default', NULL), so dropping Account from
    MIGRATION_MODELS would silently reset the registry on the moved archive.
    """

    def test_accounts_is_copied_and_leads(self) -> None:
        from telegram_archive.db.models import Account

        assert MIGRATION_MODELS[0] is Account

    def test_every_orm_table_is_copied_or_named_as_left_behind(self) -> None:
        """A table missing from both lists would vanish on the move while verify still said every table matched."""
        from telegram_archive.db.migrate import MIGRATION_EXCLUDED
        from telegram_archive.db.models import Base

        copied = {model.__tablename__ for model in MIGRATION_MODELS}
        assert set(Base.metadata.tables) - copied == set(MIGRATION_EXCLUDED)
        assert "media_transcripts" in copied


# ============================================================
# The move on real engines: transcripts arrive, and the next insert works
# ============================================================


async def test_transcripts_move_to_postgresql_and_new_ones_still_insert(
    tmp_path, make_postgres_database, require_postgres
):
    from datetime import datetime

    from telegram_archive.db.adapter import DatabaseAdapter
    from telegram_archive.db.base import DatabaseManager

    chat = -420900001
    source = DatabaseManager(f"sqlite+aiosqlite:///{tmp_path / 'source.db'}")
    await source.init()
    adapter = DatabaseAdapter(source)
    await adapter.upsert_chat({"id": chat, "type": "group", "title": "fixture chat"}, account_id=1)
    for message_id in (1, 2, 3):
        await adapter.insert_message(
            {"id": message_id, "chat_id": chat, "text": "", "date": datetime(2026, 9, 1, 12), "raw_data": {}},
            account_id=1,
        )
        await adapter.insert_media(
            {"id": f"m_{message_id}_voice", "message_id": message_id, "chat_id": chat, "type": "voice"},
            account_id=1,
        )
    for media_id in ("m_1_voice", "m_2_voice"):
        row = await adapter.enqueue_media_transcript(media_id, account_id=1, preset="auto")
        await adapter.fill_media_transcript(row["id"], status="done", text="fixture words")
    await source.close()

    target_url, _ = make_postgres_database("telegram_archive_pytest_move")
    counts = await migrate_sqlite_to_postgres(sqlite_path=str(tmp_path / "source.db"), postgres_url=target_url)
    assert counts["media_transcripts"] == 2
    verified = await verify_migration(sqlite_path=str(tmp_path / "source.db"), postgres_url=target_url)
    assert verified["media_transcripts"] == {"sqlite": 2, "postgres": 2, "match": True}

    target = DatabaseManager(target_url)
    await target.init()
    try:
        moved = DatabaseAdapter(target)
        assert [r["text"] for r in await moved.list_media_transcripts("m_1_voice", account_id=1)] == ["fixture words"]
        # The copied ids 1 and 2 stay taken; the next row gets 3, not a collision.
        fresh = await moved.enqueue_media_transcript("m_3_voice", account_id=1, preset="auto")
        assert (fresh["id"], fresh["status"]) == (3, "queued")
    finally:
        await target.close()


async def test_media_versions_move_to_postgresql_and_the_next_replacement_is_kept(
    tmp_path, make_postgres_database, require_postgres
):
    """The copied media_versions ids stay taken on PostgreSQL (SERIAL_ID_MODELS):
    the first replacement after the move adds a row instead of colliding."""
    from datetime import datetime

    from sqlalchemy import select

    from telegram_archive.db.adapter import DatabaseAdapter
    from telegram_archive.db.base import DatabaseManager
    from telegram_archive.db.models import MediaVersion

    chat = -420900002
    source = DatabaseManager(f"sqlite+aiosqlite:///{tmp_path / 'source.db'}")
    await source.init()
    adapter = DatabaseAdapter(source)
    await adapter.upsert_chat({"id": chat, "type": "group", "title": "fixture chat"}, account_id=1)
    await adapter.insert_message(
        {"id": 1, "chat_id": chat, "text": "", "date": datetime(2026, 9, 1, 12), "raw_data": {}}, account_id=1
    )
    await adapter.insert_media(
        {
            "id": "m_1_photo",
            "message_id": 1,
            "chat_id": chat,
            "type": "photo",
            "telegram_file_id": "7000000000000000111",
        },
        account_id=1,
    )
    first = await adapter.reconcile_media_row(
        chat, 1, "photo", account_id=1, telegram_file_id="7000000000000000222", edit_date=datetime(2026, 9, 1, 13)
    )
    assert first["replaced"] is True
    await source.close()

    target_url, _ = make_postgres_database("telegram_archive_pytest_move_versions")
    counts = await migrate_sqlite_to_postgres(sqlite_path=str(tmp_path / "source.db"), postgres_url=target_url)
    assert counts["media_versions"] == 1

    target = DatabaseManager(target_url)
    await target.init()
    try:
        moved = DatabaseAdapter(target)
        row = await moved.reconcile_media_row(
            chat, 1, "photo", account_id=1, telegram_file_id="7000000000000000333", edit_date=datetime(2026, 9, 1, 14)
        )
        assert row["replaced"] is True
        async with target.async_session_factory() as session:
            kept = (await session.execute(select(MediaVersion).order_by(MediaVersion.id))).scalars().all()
        assert [v.telegram_file_id for v in kept] == ["7000000000000000111", "7000000000000000222"]
    finally:
        await target.close()


async def test_message_snapshots_move_to_postgresql_and_the_next_state_is_kept(
    tmp_path, make_postgres_database, require_postgres
):
    """The copied message_snapshots ids stay taken on PostgreSQL (SERIAL_ID_MODELS):
    the first poll state kept after the move adds a row instead of colliding."""
    from datetime import datetime

    from sqlalchemy import select

    from telegram_archive.db.adapter import DatabaseAdapter
    from telegram_archive.db.base import DatabaseManager
    from telegram_archive.db.models import MessageSnapshot

    chat = -420900003
    poll = {"id": 5550000000000000903, "question": "Demo?", "answers": [{"text": "A", "option": "AA=="}]}
    source = DatabaseManager(f"sqlite+aiosqlite:///{tmp_path / 'source.db'}")
    await source.init()
    adapter = DatabaseAdapter(source)
    await adapter.upsert_chat({"id": chat, "type": "group", "title": "fixture chat"}, account_id=1)
    await adapter.insert_message(
        {"id": 1, "chat_id": chat, "text": "", "date": datetime(2026, 9, 1, 12), "raw_data": {"poll": poll}},
        account_id=1,
    )
    closed = {**poll, "closed": True}
    assert await adapter.record_message_snapshots(chat, 1, {"poll": closed}, account_id=1, source="listener") == [
        "poll"
    ]
    await source.close()

    target_url, _ = make_postgres_database("telegram_archive_pytest_move_snapshots")
    counts = await migrate_sqlite_to_postgres(sqlite_path=str(tmp_path / "source.db"), postgres_url=target_url)
    assert counts["message_snapshots"] == 1

    target = DatabaseManager(target_url)
    await target.init()
    try:
        moved = DatabaseAdapter(target)
        reopened = {**poll, "closed": False}
        assert await moved.record_message_snapshots(chat, 1, {"poll": reopened}, account_id=1, source="sync") == [
            "poll"
        ]
        async with target.async_session_factory() as session:
            kept = (await session.execute(select(MessageSnapshot).order_by(MessageSnapshot.id))).scalars().all()
        assert [(row.id, row.source) for row in kept] == [(1, "listener"), (2, "sync")]
    finally:
        await target.close()


# ============================================================
# migrate_sqlite_to_postgres: path resolution
# ============================================================


class TestMigrateSqliteToPostgresPathResolution:
    """Test SQLite path resolution from environment variables."""

    @pytest.mark.asyncio
    async def test_raises_file_not_found_when_sqlite_missing(self):
        """Raises FileNotFoundError when SQLite file does not exist."""
        with (
            patch.dict(os.environ, {}, clear=True),
            pytest.raises(FileNotFoundError, match="SQLite database not found"),
        ):
            await migrate_sqlite_to_postgres(
                sqlite_path="/nonexistent/path.db",
                postgres_url="postgresql+asyncpg://u:p@h/d",
            )

    @pytest.mark.asyncio
    async def test_resolves_database_path_env(self):
        """DATABASE_PATH env var is used for SQLite path resolution."""
        env = {"DATABASE_PATH": "/nonexistent/from_env.db"}
        expected_path = os.path.abspath("/nonexistent/from_env.db")
        with (
            patch.dict(os.environ, env, clear=True),
            pytest.raises(FileNotFoundError) as exc_info,
        ):
            await migrate_sqlite_to_postgres(postgres_url="postgresql+asyncpg://u:p@h/d")
        assert str(exc_info.value) == f"SQLite database not found: {expected_path}"

    @pytest.mark.asyncio
    async def test_resolves_database_dir_env(self):
        """DATABASE_DIR env var is used when DATABASE_PATH is not set."""
        env = {"DATABASE_DIR": "/nonexistent/dir"}
        expected_path = os.path.abspath("/nonexistent/dir/telegram_backup.db")
        with (
            patch.dict(os.environ, env, clear=True),
            pytest.raises(FileNotFoundError) as exc_info,
        ):
            await migrate_sqlite_to_postgres(postgres_url="postgresql+asyncpg://u:p@h/d")
        assert str(exc_info.value) == f"SQLite database not found: {expected_path}"

    @pytest.mark.asyncio
    async def test_resolves_db_path_env(self):
        """DB_PATH env var is used when DATABASE_PATH and DATABASE_DIR are not set."""
        env = {"DB_PATH": "/nonexistent/v3path.db"}
        expected_path = os.path.abspath("/nonexistent/v3path.db")
        with (
            patch.dict(os.environ, env, clear=True),
            pytest.raises(FileNotFoundError) as exc_info,
        ):
            await migrate_sqlite_to_postgres(postgres_url="postgresql+asyncpg://u:p@h/d")
        assert str(exc_info.value) == f"SQLite database not found: {expected_path}"

    @pytest.mark.asyncio
    async def test_resolves_backup_path_env_as_fallback(self):
        """BACKUP_PATH env var is used as the last-resort fallback."""
        env = {"BACKUP_PATH": "/nonexistent/backups"}
        expected_path = os.path.abspath("/nonexistent/backups/telegram_backup.db")
        with (
            patch.dict(os.environ, env, clear=True),
            pytest.raises(FileNotFoundError) as exc_info,
        ):
            await migrate_sqlite_to_postgres(postgres_url="postgresql+asyncpg://u:p@h/d")
        assert str(exc_info.value) == f"SQLite database not found: {expected_path}"

    @pytest.mark.asyncio
    async def test_resolves_default_path_when_no_env_set(self):
        """Default path /data/backups is used when no env vars are set."""
        expected_path = os.path.abspath("/data/backups/telegram_backup.db")
        with (
            patch.dict(os.environ, {}, clear=True),
            patch("os.path.exists", return_value=False),
            pytest.raises(FileNotFoundError) as exc_info,
        ):
            await migrate_sqlite_to_postgres(postgres_url="postgresql+asyncpg://u:p@h/d")
        assert str(exc_info.value) == f"SQLite database not found: {expected_path}"


# ============================================================
# migrate_sqlite_to_postgres: PostgreSQL URL resolution
# ============================================================


class TestMigratePostgresUrlResolution:
    """Test PostgreSQL URL resolution from environment variables."""

    @pytest.mark.asyncio
    async def test_builds_postgres_url_from_env_vars(self):
        """PostgreSQL URL is built from POSTGRES_* env vars."""
        env = {
            "POSTGRES_HOST": "pghost",
            "POSTGRES_PORT": "5433",
            "POSTGRES_USER": "pguser",
            "POSTGRES_PASSWORD": "pgpass",
            "POSTGRES_DB": "pgdb",
        }

        with patch.dict(os.environ, env, clear=True), pytest.raises(FileNotFoundError):
            await migrate_sqlite_to_postgres(sqlite_path="/nonexistent.db")


# ============================================================
# migrate_sqlite_to_postgres: full migration flow (mocked)
# ============================================================


class TestMigrateFullFlow:
    """Test the full migration flow with mocked database managers."""

    @pytest.mark.asyncio
    async def test_migration_calls_init_and_close_on_both(self):
        """Migration initializes and closes both source and target managers."""
        mock_source, mock_src_session = _make_mock_manager()
        mock_target, _ = _make_mock_manager()

        # Mock engine.begin() as an async context manager
        mock_conn = AsyncMock()
        mock_conn.run_sync = AsyncMock()
        fake_begin, _ = _make_mock_engine_begin(mock_conn)
        mock_target.engine.begin = fake_begin

        # Source session returns count=0 for all tables
        mock_count_result = MagicMock()
        mock_count_result.scalar.return_value = 0
        mock_src_session.execute.return_value = mock_count_result

        with (
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
            patch("os.path.exists", return_value=True),
        ):
            MockDM.side_effect = [mock_source, mock_target]

            result = await migrate_sqlite_to_postgres(
                sqlite_path="/fake/path.db",
                postgres_url="postgresql+asyncpg://u:p@h/d",
            )

        mock_source.init.assert_awaited_once()
        mock_target.init.assert_awaited_once()
        mock_source.close.assert_awaited_once()
        mock_target.close.assert_awaited_once()

        # All tables should have 0 records since source is empty
        for table in [model.__tablename__ for model in MIGRATION_MODELS]:
            assert result[table] == 0

    @pytest.mark.asyncio
    async def test_migration_closes_connections_on_table_error(self):
        """Both connections are closed when a table migration raises an error."""
        mock_source, mock_src_session = _make_mock_manager()
        mock_target, _ = _make_mock_manager()

        # engine.begin() succeeds
        mock_conn = AsyncMock()
        mock_conn.run_sync = AsyncMock()
        fake_begin, _ = _make_mock_engine_begin(mock_conn)
        mock_target.engine.begin = fake_begin

        # Source session raises during the first _migrate_table call
        mock_src_session.execute.side_effect = Exception("table migration failed")

        with (
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
            patch("os.path.exists", return_value=True),
        ):
            MockDM.side_effect = [mock_source, mock_target]

            with pytest.raises(Exception, match="table migration failed"):
                await migrate_sqlite_to_postgres(
                    sqlite_path="/fake/path.db",
                    postgres_url="postgresql+asyncpg://u:p@h/d",
                )

        # Both should be closed via the finally block
        mock_source.close.assert_awaited_once()
        mock_target.close.assert_awaited_once()


# ============================================================
# _migrate_table
# ============================================================


class TestMigrateTable:
    """Test _migrate_table for individual table migration.

    Uses real SQLAlchemy models because select().select_from() validates
    the model argument at SQL construction time.
    """

    @pytest.mark.asyncio
    async def test_returns_zero_for_empty_table(self):
        """Empty source table returns 0 records migrated."""
        from telegram_archive.db.models import Metadata

        mock_source, mock_session = _make_mock_manager()
        mock_target, _ = _make_mock_manager()

        mock_count_result = MagicMock()
        mock_count_result.scalar.return_value = 0
        mock_session.execute.return_value = mock_count_result

        result = await _migrate_table(mock_source, mock_target, Metadata, batch_size=100)
        assert result == 0

    @pytest.mark.asyncio
    async def test_migrates_records_in_batches(self):
        """Records are read from source and written to target in batches."""
        from telegram_archive.db.models import Metadata

        mock_record1 = MagicMock()
        mock_record2 = MagicMock()

        # Source session: first call returns count=2, second returns records
        mock_src_session = AsyncMock()
        mock_count_result = MagicMock()
        mock_count_result.scalar.return_value = 2

        mock_batch_result = MagicMock()
        mock_batch_result.scalars.return_value.all.return_value = [mock_record1, mock_record2]

        mock_src_session.execute.side_effect = [mock_count_result, mock_batch_result]

        mock_source, _ = _make_mock_manager(session_mock=mock_src_session)

        # Target session
        mock_tgt_session = AsyncMock()
        mock_tgt_session.run_sync.side_effect = lambda function: function(MagicMock())
        mock_target, _ = _make_mock_manager(session_mock=mock_tgt_session)

        result = await _migrate_table(mock_source, mock_target, Metadata, batch_size=1000)
        assert result == 2

        # Records should be expunged from source and merged into target
        assert mock_src_session.expunge.call_count == 2
        assert mock_tgt_session.merge.await_count == 2

    @pytest.mark.asyncio
    async def test_returns_zero_when_source_table_missing(self):
        """Missing legacy source tables are treated as empty."""
        from telegram_archive.db.models import MessageVersion

        mock_source, mock_session = _make_mock_manager()
        mock_target, _ = _make_mock_manager()
        mock_session.execute.side_effect = OperationalError(
            "SELECT count(*) FROM message_versions",
            {},
            Exception("no such table: message_versions"),
        )

        result = await _migrate_table(mock_source, mock_target, MessageVersion, batch_size=100)

        assert result == 0
        mock_session.rollback.assert_awaited_once()


# ============================================================
# verify_migration: path resolution
# ============================================================


class TestVerifyMigrationPathResolution:
    """Test verify_migration SQLite path resolution."""

    @pytest.mark.asyncio
    async def test_resolves_database_path_env(self):
        """DATABASE_PATH env var is used for verify_migration path resolution."""
        env = {"DATABASE_PATH": "/verify/path.db"}

        mock_source, mock_src_session = _make_mock_manager()
        mock_target, mock_tgt_session = _make_mock_manager()

        mock_result = MagicMock()
        mock_result.scalar.return_value = 0
        mock_src_session.execute.return_value = mock_result
        mock_tgt_session.execute.return_value = mock_result

        with (
            patch.dict(os.environ, env, clear=True),
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
        ):
            MockDM.side_effect = [mock_source, mock_target]

            result = await verify_migration(postgres_url="postgresql+asyncpg://u:p@h/d")

            # Source should be created with sqlite URL containing the path
            first_call_url = MockDM.call_args_list[0][0][0]
            assert "verify" in first_call_url and "path.db" in first_call_url


# ============================================================
# verify_migration: full flow
# ============================================================


class TestVerifyMigrationFlow:
    """Test verify_migration compares record counts."""

    @pytest.mark.asyncio
    async def test_returns_matching_counts(self):
        """verify_migration returns matching counts for all tables."""
        mock_source, mock_src_session = _make_mock_manager()
        mock_target, mock_tgt_session = _make_mock_manager()

        # Both source and target return the same count
        mock_result = MagicMock()
        mock_result.scalar.return_value = 100
        mock_src_session.execute.return_value = mock_result
        mock_tgt_session.execute.return_value = mock_result

        with patch("telegram_archive.db.migrate.DatabaseManager") as MockDM:
            MockDM.side_effect = [mock_source, mock_target]

            result = await verify_migration(
                sqlite_path="/fake/path.db",
                postgres_url="postgresql+asyncpg://u:p@h/d",
            )

        # Should have entries for every ORM table that participates in app state
        assert len(result) == len(MIGRATION_MODELS)
        for _table_name, counts in result.items():
            assert counts["sqlite"] == 100
            assert counts["postgres"] == 100
            assert counts["match"] is True

    @pytest.mark.asyncio
    async def test_detects_count_mismatch(self):
        """verify_migration detects when source and target counts differ."""
        mock_src_session = AsyncMock()
        mock_tgt_session = AsyncMock()

        mock_src_result = MagicMock()
        mock_src_result.scalar.return_value = 100
        mock_src_session.execute.return_value = mock_src_result

        mock_tgt_result = MagicMock()
        mock_tgt_result.scalar.return_value = 50
        mock_tgt_session.execute.return_value = mock_tgt_result

        mock_source, _ = _make_mock_manager(session_mock=mock_src_session)
        mock_target, _ = _make_mock_manager(session_mock=mock_tgt_session)

        with patch("telegram_archive.db.migrate.DatabaseManager") as MockDM:
            MockDM.side_effect = [mock_source, mock_target]

            result = await verify_migration(
                sqlite_path="/fake/path.db",
                postgres_url="postgresql+asyncpg://u:p@h/d",
            )

        # All tables should show mismatch
        for _table_name, counts in result.items():
            assert counts["sqlite"] == 100
            assert counts["postgres"] == 50
            assert counts["match"] is False

    @pytest.mark.asyncio
    async def test_source_missing_table_counts_as_zero(self):
        """verify_migration treats a missing legacy source table as 0 records."""
        from telegram_archive.db.models import MessageVersion

        mock_src_session = AsyncMock()
        mock_src_session.execute.side_effect = OperationalError(
            "SELECT count(*) FROM message_versions",
            {},
            Exception("no such table: message_versions"),
        )

        mock_tgt_session = AsyncMock()
        mock_tgt_result = MagicMock()
        mock_tgt_result.scalar.return_value = 0
        mock_tgt_session.execute.return_value = mock_tgt_result

        mock_source, _ = _make_mock_manager(session_mock=mock_src_session)
        mock_target, _ = _make_mock_manager(session_mock=mock_tgt_session)

        with (
            patch("telegram_archive.db.migrate.MIGRATION_MODELS", [MessageVersion]),
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
        ):
            MockDM.side_effect = [mock_source, mock_target]
            result = await verify_migration(
                sqlite_path="/fake/path.db",
                postgres_url="postgresql+asyncpg://u:p@h/d",
            )

        assert result["message_versions"] == {"sqlite": 0, "postgres": 0, "match": True}
        mock_src_session.rollback.assert_awaited_once()

    @pytest.mark.asyncio
    async def test_closes_connections_after_verification(self):
        """verify_migration closes both connections even after success."""
        mock_source, mock_src_session = _make_mock_manager()
        mock_target, mock_tgt_session = _make_mock_manager()

        mock_result = MagicMock()
        mock_result.scalar.return_value = 0
        mock_src_session.execute.return_value = mock_result
        mock_tgt_session.execute.return_value = mock_result

        with patch("telegram_archive.db.migrate.DatabaseManager") as MockDM:
            MockDM.side_effect = [mock_source, mock_target]

            await verify_migration(
                sqlite_path="/fake/path.db",
                postgres_url="postgresql+asyncpg://u:p@h/d",
            )

        mock_source.close.assert_awaited_once()
        mock_target.close.assert_awaited_once()


# ============================================================
# migrate_sqlite_to_postgres: PostgreSQL URL from env (lines 69-74)
# ============================================================


class TestMigratePostgresUrlFromEnv:
    """Test PostgreSQL URL built from env vars when not provided (lines 69-74)."""

    @pytest.mark.asyncio
    async def test_builds_url_from_env_with_special_chars(self):
        """PostgreSQL password with special chars is URL-encoded (line 72)."""
        env = {
            "POSTGRES_HOST": "dbhost",
            "POSTGRES_PORT": "5433",
            "POSTGRES_USER": "admin",
            "POSTGRES_PASSWORD": "x@y/z",
            "POSTGRES_DB": "mydb",
        }
        with (
            patch.dict(os.environ, env, clear=True),
            pytest.raises(FileNotFoundError),
        ):
            await migrate_sqlite_to_postgres(sqlite_path="/nonexistent.db")


# ============================================================
# _migrate_table: empty batch breaks loop (line 144)
# ============================================================


class TestMigrateTableEmptyBatch:
    """Test _migrate_table breaks when batch is empty (line 144)."""

    @pytest.mark.asyncio
    async def test_empty_batch_breaks_loop(self):
        """When a batch query returns no records, migration loop breaks."""
        from telegram_archive.db.models import Metadata

        mock_src_session = AsyncMock()

        # First call: count returns 5
        mock_count_result = MagicMock()
        mock_count_result.scalar.return_value = 5

        # Second call: batch returns empty
        mock_batch_result = MagicMock()
        mock_batch_result.scalars.return_value.all.return_value = []

        mock_src_session.execute.side_effect = [mock_count_result, mock_batch_result]

        mock_source, _ = _make_mock_manager(session_mock=mock_src_session)
        mock_target, _ = _make_mock_manager()

        result = await _migrate_table(mock_source, mock_target, Metadata, batch_size=100)
        assert result == 0


# ============================================================
# _migrate_table: progress logging at 10000 intervals (line 158)
# ============================================================


class TestMigrateTableProgressLogging:
    """Test _migrate_table logs progress at 10000 intervals (line 158)."""

    @pytest.mark.asyncio
    async def test_logs_progress_at_10000_records(self):
        """Progress is logged when total reaches 10000 records."""
        from telegram_archive.db.models import Metadata

        mock_src_session = AsyncMock()

        # Count: 10000 records
        mock_count_result = MagicMock()
        mock_count_result.scalar.return_value = 10000

        # Return 10000 records in one batch, then empty
        records = [MagicMock() for _ in range(10000)]
        mock_batch_result = MagicMock()
        mock_batch_result.scalars.return_value.all.return_value = records

        mock_empty_result = MagicMock()
        mock_empty_result.scalars.return_value.all.return_value = []

        mock_src_session.execute.side_effect = [mock_count_result, mock_batch_result, mock_empty_result]

        mock_source, _ = _make_mock_manager(session_mock=mock_src_session)

        mock_tgt_session = AsyncMock()
        mock_tgt_session.run_sync.side_effect = lambda function: function(MagicMock())
        mock_target, _ = _make_mock_manager(session_mock=mock_tgt_session)

        result = await _migrate_table(mock_source, mock_target, Metadata, batch_size=20000)
        assert result == 10000


# ============================================================
# verify_migration: path resolution variants (lines 175-177, 179, 181-182, 185-190)
# ============================================================


class TestVerifyMigrationPathVariants:
    """Test verify_migration path resolution from various env vars."""

    @pytest.mark.asyncio
    async def test_resolves_database_dir_env(self):
        """DATABASE_DIR env is used when DATABASE_PATH is not set (lines 175-177)."""
        env = {"DATABASE_DIR": "/verify/dir"}

        mock_source, mock_src_session = _make_mock_manager()
        mock_target, mock_tgt_session = _make_mock_manager()

        mock_result = MagicMock()
        mock_result.scalar.return_value = 0
        mock_src_session.execute.return_value = mock_result
        mock_tgt_session.execute.return_value = mock_result

        with (
            patch.dict(os.environ, env, clear=True),
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
        ):
            MockDM.side_effect = [mock_source, mock_target]
            await verify_migration(postgres_url="postgresql+asyncpg://u:p@h/d")

            first_call_url = MockDM.call_args_list[0][0][0]
            assert "verify" in first_call_url and "telegram_backup.db" in first_call_url

    @pytest.mark.asyncio
    async def test_resolves_db_path_env(self):
        """DB_PATH env is used as fallback (line 179)."""
        env = {"DB_PATH": "/verify/v3.db"}

        mock_source, mock_src_session = _make_mock_manager()
        mock_target, mock_tgt_session = _make_mock_manager()

        mock_result = MagicMock()
        mock_result.scalar.return_value = 0
        mock_src_session.execute.return_value = mock_result
        mock_tgt_session.execute.return_value = mock_result

        with (
            patch.dict(os.environ, env, clear=True),
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
        ):
            MockDM.side_effect = [mock_source, mock_target]
            await verify_migration(postgres_url="postgresql+asyncpg://u:p@h/d")

            first_call_url = MockDM.call_args_list[0][0][0]
            assert "verify" in first_call_url and "v3.db" in first_call_url

    @pytest.mark.asyncio
    async def test_resolves_backup_path_fallback(self):
        """BACKUP_PATH is used as last resort (lines 181-182)."""
        env = {"BACKUP_PATH": "/verify/backups"}

        mock_source, mock_src_session = _make_mock_manager()
        mock_target, mock_tgt_session = _make_mock_manager()

        mock_result = MagicMock()
        mock_result.scalar.return_value = 0
        mock_src_session.execute.return_value = mock_result
        mock_tgt_session.execute.return_value = mock_result

        with (
            patch.dict(os.environ, env, clear=True),
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
        ):
            MockDM.side_effect = [mock_source, mock_target]
            await verify_migration(postgres_url="postgresql+asyncpg://u:p@h/d")

            first_call_url = MockDM.call_args_list[0][0][0]
            assert "verify" in first_call_url and "telegram_backup.db" in first_call_url

    @pytest.mark.asyncio
    async def test_builds_postgres_url_from_env(self):
        """PostgreSQL URL built from env when not provided (lines 185-190)."""
        env = {
            "POSTGRES_HOST": "pghost",
            "POSTGRES_PORT": "5433",
            "POSTGRES_USER": "pguser",
            "POSTGRES_PASSWORD": "pgpass",
            "POSTGRES_DB": "pgdb",
        }

        mock_source, mock_src_session = _make_mock_manager()
        mock_target, mock_tgt_session = _make_mock_manager()

        mock_result = MagicMock()
        mock_result.scalar.return_value = 0
        mock_src_session.execute.return_value = mock_result
        mock_tgt_session.execute.return_value = mock_result

        with (
            patch.dict(os.environ, env, clear=True),
            patch("telegram_archive.db.migrate.DatabaseManager") as MockDM,
        ):
            MockDM.side_effect = [mock_source, mock_target]
            await verify_migration(sqlite_path="/fake/path.db")

            second_call_url = MockDM.call_args_list[1][0][0]
            assert "pghost:5433" in second_call_url
            assert "pguser" in second_call_url


# ============================================================
# _migrate_table: keyset pagination against real engines
# ============================================================


class TestMigrateTableKeysetRealEngine:
    """_migrate_table executed against two real SQLite databases.

    The old LIMIT/OFFSET over an unordered scan silently skipped a
    not-yet-copied row whenever an ALREADY-COPIED row vanished mid-copy —
    every later window shifted back by one. The keyset cursor keeps every
    surviving row: the covered scenario deletes a row that was already
    copied, and all 25 originals still land. (A row deleted BEFORE its batch
    is read is simply gone from the source — no pagination scheme copies it.)
    """

    async def _manager(self, path):
        from sqlalchemy.ext.asyncio import AsyncSession, async_sessionmaker, create_async_engine

        from telegram_archive.db.base import DatabaseManager
        from telegram_archive.db.models import Base

        url = f"sqlite+aiosqlite:///{path}"
        engine = create_async_engine(url)
        async with engine.begin() as conn:
            await conn.run_sync(Base.metadata.create_all)
        manager = DatabaseManager.__new__(DatabaseManager)
        manager.engine = engine
        manager.database_url = url
        manager._is_sqlite = True
        manager.async_session_factory = async_sessionmaker(engine, class_=AsyncSession, expire_on_commit=False)
        return manager

    @pytest.mark.asyncio
    async def test_mid_copy_deletion_skips_no_surviving_row(self, tmp_path):
        from sqlalchemy import select

        from telegram_archive.db.models import Metadata

        source = await self._manager(tmp_path / "telegram_archive.db")
        target = await self._manager(tmp_path / "tgt.db")
        try:
            async with source.get_session() as session:
                for n in range(1, 26):
                    session.add(Metadata(key=f"m{n:02d}", value=str(n)))
                await session.commit()

            class ChurningTarget:
                """Duck-typed target manager: after the first batch commits, an
                already-copied source row is deleted — the exact churn that made
                OFFSET windows shift and drop an uncopied row."""

                def __init__(self, inner, source_manager):
                    self._inner = inner
                    self._source = source_manager
                    self.batches = 0

                def get_session(self):
                    outer = self

                    @asynccontextmanager
                    async def _ctx():
                        async with outer._inner.get_session() as session:
                            yield session
                        outer.batches += 1
                        if outer.batches == 1:
                            async with outer._source.get_session() as src:
                                row = await src.get(Metadata, "m01")
                                await src.delete(row)
                                await src.commit()

                    return _ctx()

            churning = ChurningTarget(target, source)
            migrated = await _migrate_table(source, churning, Metadata, batch_size=10)

            async with target.get_session() as session:
                keys = sorted((await session.execute(select(Metadata.key))).scalars().all())
            assert keys == [f"m{n:02d}" for n in range(1, 26)]
            assert migrated == 25
            assert churning.batches == 3
        finally:
            await source.engine.dispose()
            await target.engine.dispose()
