"""Tests for fixes to issues #142, #144, and #145.

#142: INFO log emitted before TelegramClient instantiation with session path
#144: os.path.abspath() applied to resolve relative DB paths in _build_database_url()
#145: Dockerfile changes (no unit test needed — infra only)
"""

import os
import unittest
from unittest.mock import AsyncMock, MagicMock, patch

# ============================================================
# Issue #142: Session path logging before TelegramClient creation
# ============================================================


class TestSessionPathLogging:
    """Test that INFO log with session DB path is emitted before TelegramClient instantiation."""

    def _make_backup(self):
        """Create a TelegramBackup instance with mocked dependencies."""
        from telegram_archive.telegram_backup import TelegramBackup

        backup = TelegramBackup.__new__(TelegramBackup)
        backup.account_id = 1
        backup.config = MagicMock()
        backup.config.session_path = "/data/sessions/my_session"
        backup.config.api_id = 12345
        backup.config.api_hash = "testhash"
        backup.config.get_telegram_client_kwargs = MagicMock(return_value={"flood_sleep_threshold": 0})
        # v8.0.0: the own-client path reads the account's credential fields,
        # which for a zero-config deployment mirror the legacy config ones —
        # reuse the config mock so the assignments above cover both.
        backup.account = backup.config
        backup._account_resolver = None
        backup.db = AsyncMock()
        backup.client = None
        backup._owns_client = True
        return backup

    async def test_backup_connect_logs_session_path_at_info_level(self):
        """telegram_backup.connect() emits INFO log with session DB path before client creation."""
        backup = self._make_backup()

        with (
            patch("telegram_archive.telegram_backup.TelegramClient") as mock_client_cls,
            patch("telegram_archive.telegram_backup.logger") as mock_logger,
        ):
            mock_client_cls.return_value = MagicMock()
            mock_client_cls.return_value.connect = AsyncMock()
            mock_client_cls.return_value.is_user_authorized = AsyncMock(return_value=True)
            mock_client_cls.return_value.get_me = AsyncMock(return_value=MagicMock(first_name="Test"))
            await backup.connect()

        # Verify INFO log was called with the session path
        info_calls = [call for call in mock_logger.info.call_args_list]
        session_log_found = any(
            "session" in str(call).lower() and "/data/sessions/my_session" in str(call) for call in info_calls
        )
        assert session_log_found, f"Expected INFO log with session path, got: {info_calls}"

    async def test_backup_connect_logs_before_client_instantiation(self):
        """The session path log appears BEFORE TelegramClient() is called."""
        backup = self._make_backup()

        call_order = []

        def track_log(*args, **kwargs):
            call_order.append("log")

        def track_client(*args, **kwargs):
            mock = MagicMock()
            mock.connect = AsyncMock()
            mock.is_user_authorized = AsyncMock(return_value=True)
            mock.get_me = AsyncMock(return_value=MagicMock(first_name="Test"))
            call_order.append("client")
            return mock

        with (
            patch("telegram_archive.telegram_backup.TelegramClient", side_effect=track_client),
            patch("telegram_archive.telegram_backup.logger") as mock_logger,
        ):
            mock_logger.info = track_log
            mock_logger.debug = MagicMock()
            await backup.connect()

        assert "log" in call_order
        assert "client" in call_order
        assert call_order.index("log") < call_order.index("client")


class TestListenerSessionPathLogging:
    """Test that listener.py emits INFO log with session DB path before TelegramClient creation."""

    def _make_listener(self):
        """Create a TelegramListener instance with mocked dependencies."""
        from telegram_archive.listener import TelegramListener

        config = MagicMock()
        config.api_id = 12345
        config.api_hash = "testhash"
        config.phone = "+1234567890"
        config.session_path = "/data/sessions/listener_session"
        config.global_include_ids = set()
        config.private_include_ids = set()
        config.groups_include_ids = set()
        config.channels_include_ids = set()
        config.validate_credentials = MagicMock()
        config.whitelist_mode = False
        config.chat_ids = set()
        config.listen_edits = True
        config.listen_deletions = False
        config.listen_new_messages = False
        config.listen_new_messages_media = False
        config.listen_chat_actions = False
        config.skip_topic_ids = {}
        config.mass_operation_threshold = 10
        config.mass_operation_window_seconds = 30
        config.mass_operation_buffer_delay = 2.0
        config.get_telegram_client_kwargs = MagicMock(return_value={"flood_sleep_threshold": 0})
        # v8.0.0: client construction reads accounts[0]; mirror the legacy
        # attributes above so the real __init__ resolves the same values.
        account = MagicMock()
        account.index = 1
        account.label = "default"
        account.session_path = config.session_path
        account.api_id = config.api_id
        account.api_hash = config.api_hash
        account.phone = config.phone
        config.accounts = [account]

        db = AsyncMock()
        db.get_all_chats = AsyncMock(return_value=[])
        db.close = AsyncMock()

        listener = TelegramListener(config, db, account_id=1)
        return listener

    async def test_listener_connect_logs_session_path_at_info_level(self):
        """listener.connect() emits INFO log with session DB path before client creation."""
        listener = self._make_listener()

        with (
            patch("telegram_archive.listener.TelegramClient") as mock_client_cls,
            patch("telegram_archive.listener.logger") as mock_logger,
            patch("telegram_archive.db.get_db_manager", new_callable=AsyncMock) as mock_get_db,
            patch("telegram_archive.listener.RealtimeNotifier") as mock_notifier_cls,
        ):
            mock_client = AsyncMock()
            mock_client.connect = AsyncMock()
            mock_client.is_user_authorized = AsyncMock(return_value=True)
            mock_client.get_me = AsyncMock(return_value=MagicMock(first_name="Test", phone="+1234567890"))
            mock_client.on = MagicMock(return_value=lambda f: f)
            mock_client_cls.return_value = mock_client
            mock_notifier_cls.return_value = AsyncMock()

            await listener.connect()

        info_calls = [call for call in mock_logger.info.call_args_list]
        session_log_found = any(
            "session" in str(call).lower() and "/data/sessions/listener_session" in str(call) for call in info_calls
        )
        assert session_log_found, f"Expected INFO log with session path, got: {info_calls}"

    async def test_listener_connect_logs_before_client_instantiation(self):
        """The session path log appears BEFORE TelegramClient() is called in listener."""
        listener = self._make_listener()

        call_order = []

        def track_log(*args, **kwargs):
            call_order.append("log")

        def track_client(*args, **kwargs):
            mock_client = AsyncMock()
            mock_client.connect = AsyncMock()
            mock_client.is_user_authorized = AsyncMock(return_value=True)
            mock_client.get_me = AsyncMock(return_value=MagicMock(first_name="Test", phone="+1234567890"))
            mock_client.on = MagicMock(return_value=lambda f: f)
            call_order.append("client")
            return mock_client

        with (
            patch("telegram_archive.listener.TelegramClient", side_effect=track_client),
            patch("telegram_archive.listener.logger") as mock_logger,
            patch("telegram_archive.db.get_db_manager", new_callable=AsyncMock),
            patch("telegram_archive.listener.RealtimeNotifier") as mock_notifier_cls,
        ):
            mock_logger.info = track_log
            mock_logger.debug = MagicMock()
            mock_logger.warning = MagicMock()
            mock_logger.error = MagicMock()
            mock_notifier_cls.return_value = AsyncMock()

            await listener.connect()

        assert "log" in call_order
        assert "client" in call_order
        assert call_order.index("log") < call_order.index("client")


# ============================================================
# Issue #144: os.path.abspath() resolves relative DB paths
# ============================================================


class TestRelativeDbPathResolution(unittest.TestCase):
    """Test that _build_database_url() resolves relative paths to absolute via os.path.abspath()."""

    def test_relative_db_path_gets_resolved_to_absolute(self):
        """DB_PATH=data/telegram_backup.db (relative) becomes an absolute path in the URL."""
        from telegram_archive.db.base import DatabaseManager

        env = {"DB_PATH": "data/telegram_backup.db"}
        with patch.dict(os.environ, env, clear=True), patch("os.makedirs"):
            manager = DatabaseManager()
            # The path in the URL must be absolute (starts with /)
            url_path = manager.database_url.replace("sqlite+aiosqlite:///", "")
            self.assertTrue(
                os.path.isabs(url_path),
                f"Expected absolute path in URL, got: {url_path}",
            )

    def test_absolute_db_path_remains_unchanged(self):
        """DB_PATH=/data/backups/telegram_backup.db (already absolute) is not modified."""
        from telegram_archive.db.base import DatabaseManager

        env = {"DB_PATH": "/data/backups/telegram_backup.db"}
        with patch.dict(os.environ, env, clear=True), patch("os.makedirs"):
            manager = DatabaseManager()
            url_path = manager.database_url.replace("sqlite+aiosqlite:///", "")
            expected_path = os.path.abspath("/data/backups/telegram_backup.db")
            self.assertEqual(url_path, expected_path)

    def test_relative_database_path_env_gets_resolved(self):
        """DATABASE_PATH=./my.db (relative) becomes an absolute path."""
        from telegram_archive.db.base import DatabaseManager

        env = {"DATABASE_PATH": "./my.db"}
        with patch.dict(os.environ, env, clear=True), patch("os.makedirs"):
            manager = DatabaseManager()
            url_path = manager.database_url.replace("sqlite+aiosqlite:///", "")
            self.assertTrue(
                os.path.isabs(url_path),
                f"Expected absolute path in URL, got: {url_path}",
            )
            self.assertNotIn("./", url_path)

    def test_absolute_database_path_env_remains_unchanged(self):
        """DATABASE_PATH=/custom/path/my.db (already absolute) is unchanged."""
        from telegram_archive.db.base import DatabaseManager

        env = {"DATABASE_PATH": "/custom/path/my.db"}
        with patch.dict(os.environ, env, clear=True), patch("os.makedirs"):
            manager = DatabaseManager()
            url_path = manager.database_url.replace("sqlite+aiosqlite:///", "")
            expected_path = os.path.abspath("/custom/path/my.db")
            self.assertEqual(url_path, expected_path)

    def test_default_path_is_absolute(self):
        """Default path (no env vars set) produces an absolute path."""
        from telegram_archive.db.base import DatabaseManager

        with patch.dict(os.environ, {}, clear=True), patch("os.makedirs"):
            manager = DatabaseManager()
            url_path = manager.database_url.replace("sqlite+aiosqlite:///", "")
            self.assertTrue(
                os.path.isabs(url_path),
                f"Expected absolute path in URL, got: {url_path}",
            )

    def test_relative_database_dir_gets_resolved(self):
        """DATABASE_DIR=data (relative directory) produces an absolute path."""
        from telegram_archive.db.base import DatabaseManager

        env = {"DATABASE_DIR": "data"}
        with patch.dict(os.environ, env, clear=True), patch("os.makedirs"):
            manager = DatabaseManager()
            url_path = manager.database_url.replace("sqlite+aiosqlite:///", "")
            self.assertTrue(
                os.path.isabs(url_path),
                f"Expected absolute path in URL, got: {url_path}",
            )
            self.assertTrue(url_path.endswith("telegram_backup.db"))

    def test_relative_backup_path_gets_resolved(self):
        """BACKUP_PATH=backups (relative) produces an absolute path."""
        from telegram_archive.db.base import DatabaseManager

        env = {"BACKUP_PATH": "backups"}
        with patch.dict(os.environ, env, clear=True), patch("os.makedirs"):
            manager = DatabaseManager()
            url_path = manager.database_url.replace("sqlite+aiosqlite:///", "")
            self.assertTrue(
                os.path.isabs(url_path),
                f"Expected absolute path in URL, got: {url_path}",
            )


# ============================================================
# Issue #145: Dockerfile changes — no unit tests needed
# ============================================================


class TestDockerfileAssumptions(unittest.TestCase):
    """Verify runtime assumptions that Dockerfile changes (#145) rely on.

    The Dockerfile removes `chown /app` and sets PYTHONDONTWRITEBYTECODE=1.
    These tests verify that the application does NOT expect to write .pyc files
    or write to /app at runtime (only to configured data paths).
    """

    def test_no_hardcoded_app_directory_writes(self):
        """Source code should not contain hardcoded /app write paths."""
        import pathlib

        # Check source files for hardcoded /app directory writes
        src_dir = pathlib.Path(__file__).parent.parent / "telegram_archive"
        for py_file in (src_dir / "telegram_backup.py", src_dir / "listener.py"):
            content = py_file.read_text(encoding="utf-8")
            # Should not have APP_DIR or open("/app/...") patterns
            self.assertNotIn("APP_DIR", content)
            self.assertNotIn('"/app/', content)

    def test_pythondontwritebytecode_prevents_pyc_creation(self):
        """PYTHONDONTWRITEBYTECODE=1 means sys.dont_write_bytecode is respected."""
        import sys

        # This just documents the expected behavior — if the env var is set,
        # Python will not write .pyc files. The actual enforcement is in the Dockerfile.
        # We verify the mechanism exists.
        self.assertTrue(hasattr(sys, "dont_write_bytecode"))


# ============================================================
# Issue #584: the image's default command
# ============================================================


class TestDockerDefaultCommand(unittest.TestCase):
    """A container started with no command of its own must archive, not print help.

    Unraid's Community Applications template passes no command, so the old
    default (`python -m telegram_archive`, which prints the CLI help) started a
    container that exited at once with nothing that looked like an error.
    """

    def _default_cmd(self, stage="backup"):
        import json
        import pathlib

        dockerfile = pathlib.Path(__file__).parent.parent / "Dockerfile"
        contents = dockerfile.read_text(encoding="utf-8")
        target, _, remaining = contents.split(f" AS {stage}\n", 1)[1].partition("\nFROM ")
        if stage == "backup":
            self.assertFalse(remaining, "Native must be the default build target")
            self.assertIn('ENTRYPOINT ["/usr/local/bin/start-archive"]', target)
        cmd_lines = [line for line in target.splitlines() if line.startswith("CMD ")]
        # HEALTHCHECK's own CMD is indented, so only the image default matches.
        self.assertEqual(len(cmd_lines), 1, "Dockerfile must declare exactly one default CMD")
        return json.loads(cmd_lines[0].removeprefix("CMD "))

    def test_default_command_runs_the_scheduler(self):
        self.assertEqual(self._default_cmd(), ["telegram-archive", "schedule"])
        self.assertEqual(self._default_cmd("python-rollback"), ["python", "-m", "telegram_archive", "schedule"])

    def test_default_command_is_a_subcommand_the_cli_still_has(self):
        """Renaming or dropping the subcommand must fail here, not in a user's log."""
        from telegram_archive.__main__ import create_parser

        args = create_parser().parse_args(self._default_cmd("python-rollback")[3:])
        self.assertEqual(args.command, "schedule")
