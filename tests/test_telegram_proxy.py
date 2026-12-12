import importlib
import os
import sys
import tempfile
import types
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from scripts import auth_noninteractive, restore_chat
from telegram_archive.setup_auth import setup_authentication


@pytest.fixture(autouse=True)
def _fake_db(monkeypatch):
    """Scope the fake telegram_archive.db module to each test to avoid cross-test leakage."""
    fake_db_module = types.ModuleType("telegram_archive.db")
    fake_db_module.DatabaseAdapter = object
    fake_db_module.create_adapter = AsyncMock()
    fake_db_module.get_db_manager = AsyncMock()
    monkeypatch.setitem(sys.modules, "telegram_archive.db", fake_db_module)

    # Re-import so the modules pick up the faked dependency
    import telegram_archive.connection
    import telegram_archive.listener
    import telegram_archive.telegram_backup

    importlib.reload(telegram_archive.connection)
    importlib.reload(telegram_archive.listener)
    importlib.reload(telegram_archive.telegram_backup)

    yield

    # Restore the REAL telegram_archive.db before reloading: this teardown runs before
    # monkeypatch's own undo, so without this the reload re-imports the modules
    # against the fake again and leaves later test files a stale create_adapter.
    monkeypatch.undo()
    # Reload again to restore real module state for other test files
    if "telegram_archive.db" in sys.modules:
        importlib.reload(telegram_archive.connection)
        importlib.reload(telegram_archive.listener)
        importlib.reload(telegram_archive.telegram_backup)


def _wire_default_account(config):
    """Mirror Config on a MagicMock: ``accounts[0]`` carries the credentials.

    v8.0.0: client construction reads the session path and API credentials
    from the AccountConfig (defaulting to ``config.accounts[0]``), never from
    the legacy config attributes — a real Config always provides that list.
    """
    account = MagicMock()
    account.index = 1
    account.label = "default"
    account.session_path = config.session_path
    account.api_id = config.api_id
    account.api_hash = config.api_hash
    account.phone = config.phone
    config.accounts = [account]
    config._indexed_accounts = False
    return config


def _get_telegram_classes():
    """Import after fixture has set up the fake db module."""
    from telegram_archive.connection import TelegramConnection
    from telegram_archive.listener import TelegramListener
    from telegram_archive.telegram_backup import TelegramBackup

    return TelegramConnection, TelegramListener, TelegramBackup


@pytest.mark.asyncio
async def test_connection_passes_proxy_kwargs():
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session"
    config.api_id = 12345
    config.api_hash = "hash"
    config.get_telegram_client_kwargs.return_value = {
        "proxy": {"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080}
    }
    _wire_default_account(config)

    client = AsyncMock()
    client.session = SimpleNamespace(_conn=None)
    client.is_user_authorized.return_value = True
    client.get_me.return_value = SimpleNamespace(first_name="Test", phone="123")

    TelegramConnection, _, _ = _get_telegram_classes()

    with (
        patch("telegram_archive.connection.TelegramClient", return_value=client) as client_cls,
        patch.object(TelegramConnection, "_session_has_auth", return_value=False),
        patch("telegram_archive.connection.shutil.copy2"),
        patch("telegram_archive.connection.copy_live_session"),
    ):
        connection = TelegramConnection(config)
        await connection.connect()

    client_cls.assert_called_once_with(
        "/tmp/test-session",
        12345,
        "hash",
        proxy={"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080},
    )


@pytest.mark.asyncio
async def test_connection_omits_proxy_when_not_configured():
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session"
    config.api_id = 12345
    config.api_hash = "hash"
    config.get_telegram_client_kwargs.return_value = {}
    _wire_default_account(config)

    client = AsyncMock()
    client.session = SimpleNamespace(_conn=None)
    client.is_user_authorized.return_value = True
    client.get_me.return_value = SimpleNamespace(first_name="Test", phone="123")

    TelegramConnection, _, _ = _get_telegram_classes()

    with (
        patch("telegram_archive.connection.TelegramClient", return_value=client) as client_cls,
        patch.object(TelegramConnection, "_session_has_auth", return_value=False),
        patch("telegram_archive.connection.shutil.copy2"),
        patch("telegram_archive.connection.copy_live_session"),
    ):
        connection = TelegramConnection(config)
        await connection.connect()

    client_cls.assert_called_once_with("/tmp/test-session", 12345, "hash")


@pytest.mark.asyncio
async def test_backup_connect_passes_proxy_kwargs():
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session"
    config.api_id = 12345
    config.api_hash = "hash"
    config.phone = "+123456789"
    config.get_telegram_client_kwargs.return_value = {
        "proxy": {"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080}
    }

    _wire_default_account(config)
    _, _, TelegramBackup = _get_telegram_classes()

    db = AsyncMock()
    backup = TelegramBackup(config, db, account_id=1)

    client = AsyncMock()
    client.session = SimpleNamespace(_conn=None)
    client.is_user_authorized.return_value = True
    client.get_me.return_value = SimpleNamespace(first_name="Test", phone="123")

    with patch("telegram_archive.telegram_backup.TelegramClient", return_value=client) as client_cls:
        await backup.connect()

    client_cls.assert_called_once_with(
        "/tmp/test-session",
        12345,
        "hash",
        proxy={"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080},
    )


@pytest.mark.asyncio
async def test_listener_connect_passes_proxy_kwargs():
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session"
    config.api_id = 12345
    config.api_hash = "hash"
    config.phone = "+123456789"
    config.global_include_ids = set()
    config.private_include_ids = set()
    config.groups_include_ids = set()
    config.channels_include_ids = set()
    config.whitelist_mode = False
    config.chat_ids = set()
    config.listen_edits = True
    config.listen_deletions = False
    config.listen_new_messages = True
    config.listen_new_messages_media = False
    config.listen_chat_actions = True
    config.mass_operation_threshold = 10
    config.mass_operation_window_seconds = 30
    config.mass_operation_buffer_delay = 2.0
    config.get_telegram_client_kwargs.return_value = {
        "proxy": {"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080}
    }

    _wire_default_account(config)
    _, TelegramListener, _ = _get_telegram_classes()

    db = AsyncMock()
    db.get_all_chats.return_value = []
    listener = TelegramListener(config, db, account_id=1)

    client = AsyncMock()
    client.is_user_authorized.return_value = True
    client.get_me.return_value = SimpleNamespace(first_name="Test", phone="123")

    notifier = AsyncMock()
    with (
        patch("telegram_archive.listener.TelegramClient", return_value=client) as client_cls,
        patch("telegram_archive.db.get_db_manager", AsyncMock(return_value=object())),
        patch("telegram_archive.listener.RealtimeNotifier", return_value=notifier),
        patch.object(TelegramListener, "_register_handlers"),
    ):
        await listener.connect()

    client_cls.assert_called_once_with(
        "/tmp/test-session",
        12345,
        "hash",
        proxy={"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080},
    )


@pytest.mark.asyncio
async def test_setup_authentication_passes_proxy_kwargs():
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session"
    config.api_id = 12345
    config.api_hash = "hash"
    config.phone = "+123456789"
    config.get_telegram_client_kwargs.return_value = {
        "proxy": {"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080}
    }

    _wire_default_account(config)

    client = AsyncMock()
    client.is_user_authorized.return_value = True
    # Telegram returns the number without a leading "+", so this is the same
    # account as config.phone above. Setup now fails closed when they differ
    # (#272), so an arbitrary value here would abort before the assertions.
    client.get_me.return_value = SimpleNamespace(
        first_name="Test", last_name=None, username="tester", phone="123456789"
    )

    with (
        patch("telegram_archive.config.Config", return_value=config),
        patch("telegram_archive.config.setup_logging"),
        patch("telegram_archive.setup_auth.TelegramClient", return_value=client) as client_cls,
    ):
        result = await setup_authentication()

    assert result is True
    client_cls.assert_called_once_with(
        "/tmp/test-session",
        12345,
        "hash",
        proxy={"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080},
    )


@pytest.mark.asyncio
async def test_auth_noninteractive_passes_proxy_kwargs():
    client = AsyncMock()
    client.is_user_authorized.return_value = True
    client.get_me.return_value = SimpleNamespace(first_name="Test", username="tester")

    env = {
        "TELEGRAM_API_ID": "12345",
        "TELEGRAM_API_HASH": "hash",
        "TELEGRAM_PHONE": "+123456789",
        "BACKUP_PATH": "/tmp/backups",
    }

    with (
        patch.dict(os.environ, env, clear=True),
        patch.object(auth_noninteractive.sys, "argv", ["auth_noninteractive.py", "send"]),
        patch(
            "scripts.auth_noninteractive.build_telegram_client_kwargs",
            return_value={"proxy": {"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080}},
        ),
        patch("scripts.auth_noninteractive.TelegramClient", return_value=client) as client_cls,
        patch("scripts.auth_noninteractive._get_session_path", return_value="SENTINEL_PATH"),
    ):
        await auth_noninteractive.main()

    client_cls.assert_called_once_with(
        "SENTINEL_PATH",
        12345,
        "hash",
        proxy={"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080},
    )


@pytest.mark.asyncio
async def test_auth_noninteractive_verify_uses_saved_phone_code_hash():
    client = AsyncMock()
    client.is_user_authorized.return_value = False
    client.get_me.return_value = SimpleNamespace(first_name="Test", username="tester")

    with tempfile.TemporaryDirectory() as tmpdir:
        session_dir = os.path.join(tmpdir, "session")
        os.makedirs(session_dir)
        hash_path = os.path.join(session_dir, "telegram_backup.phone_code_hash")
        with open(hash_path, "w") as f:
            f.write("saved-hash")

        env = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "hash",
            "TELEGRAM_PHONE": "+123456789",
            "SESSION_DIR": session_dir,
        }

        with (
            patch.dict(os.environ, env, clear=True),
            patch.object(auth_noninteractive.sys, "argv", ["auth_noninteractive.py", "verify", "12345"]),
            patch("scripts.auth_noninteractive.TelegramClient", return_value=client),
        ):
            await auth_noninteractive.main()

    client.send_code_request.assert_not_called()
    client.sign_in.assert_awaited_once_with(phone="+123456789", code="12345", phone_code_hash="saved-hash")


@pytest.mark.asyncio
async def test_restore_chat_client_passes_proxy_kwargs():
    client = AsyncMock()
    client.is_user_authorized.return_value = True

    env = {
        "TELEGRAM_API_ID": "12345",
        "TELEGRAM_API_HASH": "hash",
        "SESSION_PATH": "/tmp/custom-session",
    }

    with (
        patch.dict(os.environ, env, clear=True),
        patch(
            "scripts.restore_chat.build_telegram_client_kwargs",
            return_value={"proxy": {"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080}},
        ),
        patch("scripts.restore_chat.TelegramClient", return_value=client) as client_cls,
    ):
        result = await restore_chat.get_telegram_client()

    assert result is client
    client_cls.assert_called_once_with(
        "/tmp/custom-session",
        12345,
        "hash",
        proxy={"proxy_type": "socks5", "addr": "127.0.0.1", "port": 1080},
    )
