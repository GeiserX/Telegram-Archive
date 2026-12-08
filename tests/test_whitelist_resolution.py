"""Regression tests for whitelist entity resolution, session persistence, and logging."""

import asyncio
import os
import sqlite3
import tempfile
import unittest
from unittest.mock import AsyncMock, MagicMock

from telethon.errors import ChannelPrivateError, ChatIdInvalidError
from telethon.sessions import SQLiteSession
from telethon.tl import types
from telethon.tl.types import Channel, Chat, InputPeerUser, User

from telegram_archive.message_utils import normalize_configured_chat_ids
from telegram_archive.telegram_backup import TelegramBackup


class _FakeDialogIter:
    def __init__(self, dialogs, *, on_item=None, counter=None):
        self._dialogs = list(dialogs)
        self._on_item = on_item
        self._counter = counter

    def __aiter__(self):
        return self

    async def __anext__(self):
        if self._dialogs:
            if self._counter is not None:
                self._counter["count"] += 1
            item = self._dialogs.pop(0)
            if self._on_item is not None:
                self._on_item(item)
            return item
        raise StopAsyncIteration


def _make_backup(chat_ids, *, limit=1000, archived_ids=None, session=None):
    config = MagicMock()
    config.whitelist_mode = True
    config.chat_ids = set(chat_ids)
    config.whitelist_resolve_dialog_limit = limit
    config.follow_chat_migrations = False
    config.global_exclude_ids = set()
    config.groups_exclude_ids = set()
    config.channels_exclude_ids = set()
    config.global_include_ids = set()
    config.private_include_ids = set()
    config.groups_include_ids = set()
    config.channels_include_ids = set()
    config.global_include_folder_ids = set()
    config.private_include_folder_ids = set()
    config.groups_include_folder_ids = set()
    config.channels_include_folder_ids = set()
    config.priority_chat_ids = set()
    config.skip_media_chat_ids = set()
    config.skip_topic_ids = {}
    config.download_media = False
    config.backup_path = tempfile.gettempdir()
    config.account_index = 1
    config.reaction_resweep_days = 0
    config.sync_deletions_edits = False
    config.verify_media = False
    config.download_avatars = False
    config.backup_archived = False
    config.normalize_filter_ids = MagicMock(return_value=(0, 0))

    db = MagicMock()
    db.get_all_chats = AsyncMock(return_value=[{"id": cid} for cid in (archived_ids or ())])
    db.delete_voice_note_audio_twins = AsyncMock(return_value=0)
    db.get_metadata = AsyncMock(return_value=None)
    db.set_metadata = AsyncMock()
    db.get_last_message_id = AsyncMock(return_value=0)
    db.backfill_is_outgoing = AsyncMock()
    db.upsert_chat = AsyncMock()
    db.get_migration_markers = AsyncMock(return_value=[])
    db.calculate_and_store_statistics = AsyncMock(
        return_value={"chats": 1, "messages": 0, "media_files": 0, "total_size_mb": 0}
    )

    client = MagicMock()
    client.start = AsyncMock()
    client.get_me = AsyncMock(return_value=MagicMock(first_name="Test", id=123))
    client.session = session if session is not None else MagicMock()

    backup = TelegramBackup(config, db, client=client, account_id=1)
    backup._backup_dialog = AsyncMock(return_value=0)
    backup._backup_folders = AsyncMock()
    backup._backup_forum_topics = AsyncMock()
    backup._sync_folder_include_filters = AsyncMock()
    backup._ensure_connected = AsyncMock()
    backup._retry_pending_media_downloads = AsyncMock()
    backup._fetch_archived_membership = AsyncMock(return_value=set())
    return backup


class TestWhitelistResolution(unittest.TestCase):
    def _run(self, coro):
        return asyncio.run(coro)

    def test_normalize_configured_chat_ids_corrects_all_unambiguous_mismarks(self):
        """Mis-marked user/group/channel ids normalize to their archived canonical id."""
        existing = {1234567890, 123456789, -1002222222222, -333333333}
        configured = {
            -1001234567890,  # user mistakenly prefixed -100
            -123456789,  # user mistakenly prefixed -
            -2222222222,  # channel mistakenly prefixed - instead of -100
            333333333,  # basic group missing -
        }

        normalized, corrected, unresolved = normalize_configured_chat_ids(configured, existing)

        self.assertEqual(normalized, existing)
        self.assertEqual(corrected, 4)
        self.assertEqual(unresolved, 0)

    def test_normalize_configured_chat_ids_skips_ambiguous_collision(self):
        """If two peer types share a bare id in the archive, never guess."""
        existing = {123456789, -1000123456789}
        configured = {-123456789}

        normalized, corrected, unresolved = normalize_configured_chat_ids(configured, existing)

        self.assertEqual(normalized, {-123456789})
        self.assertEqual(corrected, 0)
        self.assertEqual(unresolved, 1)

    def test_first_pass_resolves_mismarked_negative_ids_from_sqlite_session(self):
        """Mis-marked negative ids whose users are cached in SQLiteSession resolve on pass 1."""
        with tempfile.TemporaryDirectory() as tmpdir:
            session_path = os.path.join(tmpdir, "test.session")
            session = SQLiteSession(session_path)
            session._conn.execute("PRAGMA journal_mode=WAL")
            user_a = User(id=1234567890, access_hash=999888777, first_name="A")
            user_b = User(id=123456789, access_hash=111222333, first_name="B")
            session.process_entities(
                types.contacts.ResolvedPeer(peer=types.PeerUser(1234567890), chats=[], users=[user_a, user_b])
            )
            session.save()

            try:
                backup = _make_backup({-1001234567890, -123456789}, limit=1000, session=session)

                async def fake_get_entity(target):
                    if target == -1001234567890:
                        raise ValueError("Could not find the input entity for PeerChannel(channel_id=1234567890)")
                    if target == -123456789:
                        raise ChatIdInvalidError(request=None)
                    if (
                        isinstance(target, InputPeerUser)
                        and target.user_id == 1234567890
                        and target.access_hash == 999888777
                    ):
                        return user_a
                    if (
                        isinstance(target, InputPeerUser)
                        and target.user_id == 123456789
                        and target.access_hash == 111222333
                    ):
                        return user_b
                    raise AssertionError(f"Unexpected get_entity target: {target!r}")

                backup.client.get_entity = AsyncMock(side_effect=fake_get_entity)
                backup.client.iter_dialogs = MagicMock()

                with self.assertLogs("telegram_archive.telegram_backup", level="INFO") as cm:
                    self._run(backup.backup_all())

                backup.client.iter_dialogs.assert_not_called()
                backed_up = [c.args[0].entity for c in backup._backup_dialog.await_args_list]
                self.assertIn(user_a, backed_up)
                self.assertIn(user_b, backed_up)
                warnings = [r.getMessage() for r in cm.records if r.levelname == "WARNING"]
                self.assertEqual(warnings, [])
            finally:
                session.close()

    def test_sweep_matches_mismarked_ids_early_stops_and_persists_session(self):
        """The dialog sweep matches mis-marked pending ids directly and commits SQLiteSession."""
        with tempfile.TemporaryDirectory() as tmpdir:
            session_path = os.path.join(tmpdir, "test.session")
            session = SQLiteSession(session_path)
            session._conn.execute("PRAGMA journal_mode=WAL")
            session.save()

            try:
                user_a = User(id=1234567890, access_hash=999888777, first_name="A")
                user_b = User(id=123456789, access_hash=111222333, first_name="B")
                user_c = User(id=555555555, access_hash=444333222, first_name="C")

                backup = _make_backup({-1001234567890, -123456789}, limit=1000, session=session)
                backup.client.get_entity = AsyncMock(side_effect=ValueError("Could not find the input entity"))

                dialogs = [
                    MagicMock(id=1234567890, entity=user_a),
                    MagicMock(id=123456789, entity=user_b),
                    MagicMock(id=555555555, entity=user_c),
                ]
                consumed = {"count": 0}

                def on_item(dialog):
                    # Mirror Telethon: process_entities writes without committing.
                    session.process_entities(
                        types.contacts.ResolvedPeer(
                            peer=types.PeerUser(dialog.entity.id),
                            chats=[],
                            users=[dialog.entity],
                        )
                    )

                backup.client.iter_dialogs = MagicMock(
                    side_effect=lambda **kw: _FakeDialogIter(dialogs, on_item=on_item, counter=consumed)
                )

                with self.assertLogs("telegram_archive.telegram_backup", level="INFO") as cm:
                    self._run(backup.backup_all())

                # Both matched in the sweep: early-stopped before 3rd dialog, zero retry calls.
                self.assertEqual(consumed["count"], 2)
                self.assertEqual(backup.client.get_entity.await_count, 2)
                backed_up = [c.args[0].entity for c in backup._backup_dialog.await_args_list]
                self.assertIn(user_a, backed_up)
                self.assertIn(user_b, backed_up)

                # Separate SQLite connection sees committed rows (survives crash/restart).
                check_conn = sqlite3.connect(session_path)
                try:
                    rows = dict(check_conn.execute("SELECT id, hash FROM entities").fetchall())
                finally:
                    check_conn.close()
                self.assertEqual(rows.get(1234567890), 999888777)
                self.assertEqual(rows.get(123456789), 111222333)

                # Zero warnings; one INFO summary showing sweep=2, retry=0; no chat ids logged.
                warnings = [r.getMessage() for r in cm.records if r.levelname == "WARNING"]
                self.assertEqual(warnings, [])
                infos = [r.getMessage() for r in cm.records if r.levelname == "INFO"]
                self.assertTrue(any("resolved 2 of 2 unresolved chat(s) (sweep 2, retry 0)" in m for m in infos))
                for record in cm.records:
                    msg = record.getMessage()
                    self.assertNotIn("1234567890", msg)
                    self.assertNotIn("123456789", msg)
            finally:
                session.close()

    def test_first_pass_miss_resolved_by_fallback_emits_no_warning(self):
        """Per-id first-pass misses recovered by the fallback must not log WARNINGs."""
        backup = _make_backup({12345}, limit=1000)
        dm = User(id=12345, access_hash=777, first_name="DM")
        backup.client.get_entity = AsyncMock(side_effect=ValueError("Could not find the input entity"))
        backup.client.iter_dialogs = MagicMock(
            side_effect=lambda **kw: _FakeDialogIter([MagicMock(id=12345, entity=dm)])
        )

        with self.assertLogs("telegram_archive.telegram_backup", level="INFO") as cm:
            self._run(backup.backup_all())

        warnings = [r.getMessage() for r in cm.records if r.levelname == "WARNING"]
        self.assertEqual(warnings, [])
        infos = [r.getMessage() for r in cm.records if r.levelname == "INFO"]
        self.assertTrue(any("resolved 1 of 1 unresolved chat(s) (sweep 1, retry 0)" in m for m in infos))

    def test_disabled_scan_emits_visible_warning_without_chat_ids(self):
        """When WHITELIST_RESOLVE_DIALOG_LIMIT=0, unresolved ids still emit a WARNING without ids."""
        backup = _make_backup({987654321}, limit=0)
        backup.client.get_entity = AsyncMock(side_effect=ValueError("Could not find the input entity"))
        backup.client.iter_dialogs = MagicMock()

        with self.assertLogs("telegram_archive.telegram_backup", level="WARNING") as cm:
            self._run(backup.backup_all())

        backup.client.iter_dialogs.assert_not_called()
        warnings = [r.getMessage() for r in cm.records if r.levelname == "WARNING"]
        self.assertEqual(len(warnings), 1)
        self.assertIn("dialog scan disabled", warnings[0])
        self.assertNotIn("987654321", warnings[0])

    def test_first_pass_rejects_ambiguous_session_cache_collision(self):
        """If two peer types share a bare id in SQLiteSession, never guess."""
        with tempfile.TemporaryDirectory() as tmpdir:
            session_path = os.path.join(tmpdir, "test.session")
            session = SQLiteSession(session_path)
            session._conn.execute("PRAGMA journal_mode=WAL")
            user = User(id=123456789, access_hash=111222333, first_name="U")
            channel = Channel(
                id=123456789,
                title="C",
                photo=types.ChatPhotoEmpty(),
                date=None,
                access_hash=444555666,
            )
            session.process_entities(
                types.contacts.ResolvedPeer(peer=types.PeerUser(123456789), chats=[channel], users=[user])
            )
            session.save()

            try:
                backup = _make_backup({-123456789}, limit=0, session=session)
                backup.client.get_entity = AsyncMock(side_effect=ChatIdInvalidError(request=None))

                with self.assertLogs("telegram_archive.telegram_backup", level="WARNING") as cm:
                    self._run(backup.backup_all())

                # Exact lookup failed and ambiguity guard kept it unresolved (only 1 get_entity call).
                self.assertEqual(backup.client.get_entity.await_count, 1)
                self.assertEqual(backup._backup_dialog.await_count, 0)
                warnings = [r.getMessage() for r in cm.records if r.levelname == "WARNING"]
                self.assertEqual(len(warnings), 1)
                self.assertIn("dialog scan disabled", warnings[0])
            finally:
                session.close()

    def test_sweep_leaves_ambiguous_bare_id_bucket_for_exact_match(self):
        """When two pending ids share a bare id, a user dialog must not swallow the channel."""
        user = User(id=123456789, access_hash=111222333, first_name="U")
        channel = Channel(
            id=123456789,
            title="C",
            photo=types.ChatPhotoEmpty(),
            date=None,
            access_hash=444555666,
        )
        backup = _make_backup({-123456789, -1000123456789}, limit=1000)
        backup.client.get_entity = AsyncMock(side_effect=ValueError("Could not find the input entity"))
        dialogs = [
            MagicMock(id=123456789, entity=user),
            MagicMock(id=-1000123456789, entity=channel),
        ]
        backup.client.iter_dialogs = MagicMock(side_effect=lambda **kw: _FakeDialogIter(dialogs))

        self._run(backup.backup_all())

        backed_up = [c.args[0].entity for c in backup._backup_dialog.await_args_list]
        self.assertIn(channel, backed_up)
        self.assertNotIn(user, backed_up)

    def test_first_pass_does_not_substitute_user_when_configured_channel_is_cached(self):
        """If the configured channel is cached and fails with an access error, never substitute a user."""
        with tempfile.TemporaryDirectory() as tmpdir:
            session_path = os.path.join(tmpdir, "test.session")
            session = SQLiteSession(session_path)
            session._conn.execute("PRAGMA journal_mode=WAL")
            user = User(id=123456789, access_hash=111222333, first_name="U")
            channel = Channel(
                id=123456789,
                title="C",
                photo=types.ChatPhotoEmpty(),
                date=None,
                access_hash=444555666,
            )
            session.process_entities(
                types.contacts.ResolvedPeer(peer=types.PeerUser(123456789), chats=[channel], users=[user])
            )
            session.save()

            try:
                backup = _make_backup({-1000123456789}, limit=0, session=session)
                backup.client.get_entity = AsyncMock(side_effect=ChannelPrivateError(request=None))

                with self.assertLogs("telegram_archive.telegram_backup", level="WARNING"):
                    self._run(backup.backup_all())

                self.assertEqual(backup.client.get_entity.await_count, 1)
                self.assertEqual(backup._backup_dialog.await_count, 0)
            finally:
                session.close()

    def test_sweep_ambiguous_bare_id_stays_ambiguous_after_exact_match_shrinks_bucket(self):
        """Channel exact match shrinking a shared bare-id bucket must not let a user match the remaining chat."""
        channel = Channel(
            id=123456789,
            title="C",
            photo=types.ChatPhotoEmpty(),
            date=None,
            access_hash=444555666,
        )
        user = User(id=123456789, access_hash=111222333, first_name="U")
        basic_chat = Chat(
            id=123456789,
            title="G",
            photo=types.ChatPhotoEmpty(),
            participants_count=2,
            date=None,
            version=1,
        )
        backup = _make_backup({-1000123456789, -123456789}, limit=1000)
        backup.client.get_entity = AsyncMock(side_effect=ValueError("Could not find the input entity"))
        dialogs = [
            MagicMock(id=-1000123456789, entity=channel),
            MagicMock(id=123456789, entity=user),
            MagicMock(id=-123456789, entity=basic_chat),
        ]
        backup.client.iter_dialogs = MagicMock(side_effect=lambda **kw: _FakeDialogIter(dialogs))

        self._run(backup.backup_all())

        backed_up = [c.args[0].entity for c in backup._backup_dialog.await_args_list]
        self.assertIn(channel, backed_up)
        self.assertIn(basic_chat, backed_up)
        self.assertNotIn(user, backed_up)


if __name__ == "__main__":
    unittest.main()
