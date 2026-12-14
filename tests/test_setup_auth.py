"""Tests for interactive authentication setup module."""

import io
import os
import shutil
import sqlite3
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from telethon.errors import SessionPasswordNeededError

from telegram_archive.config import Config, telegram_device_kwargs
from telegram_archive.setup_auth import (
    QR_LOGIN_GRACE_SECONDS,
    QR_LOGIN_MAX_TOKENS,
    QR_LOGIN_TOKEN_SECONDS,
    _print_permission_error_help,
    _print_qr,
    _same_phone_number,
    main,
    setup_authentication,
)


class TestSamePhoneNumber(unittest.TestCase):
    """#272: confirm WHICH account authenticated without logging the number.

    The setup flow reports a boolean comparing the authenticated account against
    TELEGRAM_PHONE. That is only useful if the comparison is right: Telegram
    returns ``me.phone`` with no leading ``+``, so a raw string comparison would
    report a mismatch for every correctly configured account and train operators
    to ignore the warning.
    """

    def test_a_leading_plus_does_not_make_it_a_different_number(self) -> None:
        self.assertTrue(_same_phone_number("+15555550100", "15555550100"))

    def test_the_00_international_prefix_is_the_same_number(self) -> None:
        """Both forms are in common use; the caller fails closed, so this matters."""
        self.assertTrue(_same_phone_number("0015555550100", "+15555550100"))

    def test_separators_are_ignored(self) -> None:
        self.assertTrue(_same_phone_number("+34 687 01 69 94", "+34-687-016-994"))

    def test_a_genuinely_different_number_is_reported(self) -> None:
        self.assertFalse(_same_phone_number("+15555550100", "+15555550101"))

    def test_a_missing_value_is_never_a_match(self) -> None:
        """An unauthorized client yields no phone; that must not read as success."""
        self.assertFalse(_same_phone_number(None, "+15555550100"))
        self.assertFalse(_same_phone_number("+15555550100", None))
        self.assertFalse(_same_phone_number("", ""))

    def test_a_substring_is_not_a_match(self) -> None:
        """Loose matching would hide the stale-session case this exists to catch."""
        self.assertFalse(_same_phone_number("+15555550100", "5555550100"))


@pytest.mark.asyncio
async def test_setup_fails_closed_when_the_session_belongs_to_another_account():
    """#272: a stale session for a different account must not report success.

    This is the case the check exists for. The session is genuinely authorized,
    so every downstream check passes — the daemons verify authorization and
    never identity — which is why setup itself has to be the one to notice.
    """
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session-mismatch"
    config.api_id = 12345
    config.api_hash = "hash"
    config.phone = "+15555550100"
    config.get_telegram_client_kwargs.return_value = {}
    config._indexed_accounts = False
    config.accounts = [
        MagicMock(index=1, session_path=config.session_path, api_id=config.api_id, api_hash=config.api_hash)
    ]
    config.accounts[0].phone = config.phone

    client = AsyncMock()
    client.is_user_authorized.return_value = True
    # Authorized, but a different number than the one configured.
    client.get_me.return_value = MagicMock(phone="15555550101")

    with (
        patch("telegram_archive.config.Config", return_value=config),
        patch("telegram_archive.config.setup_logging"),
        patch("telegram_archive.setup_auth.TelegramClient", return_value=client),
    ):
        result = await setup_authentication()

    assert result is False
    client.disconnect.assert_awaited()
    # The session was on disk before this run; it is the operator's to remove.
    client.log_out.assert_not_awaited()


@pytest.mark.asyncio
async def test_setup_succeeds_when_the_session_matches_the_configured_number():
    """The same flow with the expected account still reports success."""
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session-match"
    config.api_id = 12345
    config.api_hash = "hash"
    config.phone = "+15555550100"
    config.get_telegram_client_kwargs.return_value = {}
    config._indexed_accounts = False
    config.accounts = [
        MagicMock(index=1, session_path=config.session_path, api_id=config.api_id, api_hash=config.api_hash)
    ]
    config.accounts[0].phone = config.phone

    client = AsyncMock()
    client.is_user_authorized.return_value = True
    # Telegram returns the number without the leading "+".
    client.get_me.return_value = MagicMock(phone="15555550100")

    with (
        patch("telegram_archive.config.Config", return_value=config),
        patch("telegram_archive.config.setup_logging"),
        patch("telegram_archive.setup_auth.TelegramClient", return_value=client),
    ):
        result = await setup_authentication()

    assert result is True


@pytest.mark.asyncio
async def test_setup_sends_the_device_identity():
    """The login client is built with Config's device fields, so the new login is named."""
    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session-device"
    config.api_id = 12345
    config.api_hash = "hash"
    config.phone = "+1 555 0100"
    config.telegram_proxy = None
    config.should_skip_topic = MagicMock(return_value=False)
    config.download_youtube_videos = False
    config.telegram_device_model = "Test Device A"
    config.get_telegram_client_kwargs = lambda: Config.get_telegram_client_kwargs(config)
    config._indexed_accounts = False
    config.accounts = [
        MagicMock(index=1, session_path=config.session_path, api_id=config.api_id, api_hash=config.api_hash)
    ]
    config.accounts[0].phone = config.phone

    client = AsyncMock()
    client.is_user_authorized.return_value = True
    client.get_me.return_value = MagicMock(phone="15550100")

    with (
        patch("telegram_archive.config.Config", return_value=config),
        patch("telegram_archive.config.setup_logging"),
        patch("telegram_archive.setup_auth.TelegramClient", return_value=client) as client_cls,
    ):
        result = await setup_authentication()

    assert result is True
    client_cls.assert_called_once_with(
        "/tmp/test-session-device",
        12345,
        "hash",
        flood_sleep_threshold=0,
        **telegram_device_kwargs("Test Device A"),
    )


class TestPrintPermissionErrorHelp(unittest.TestCase):
    """Test _print_permission_error_help output."""

    def test_prints_permission_error_guidance(self):
        """Prints Podman and Docker permission guidance to stdout."""
        with patch("builtins.print") as mock_print:
            _print_permission_error_help()

        # Verify key guidance sections are printed
        printed_text = " ".join(str(call) for call in mock_print.call_args_list)
        assert "PERMISSION ERROR" in printed_text
        assert "Podman" in printed_text
        assert "Docker" in printed_text
        assert "userns=keep-id" in printed_text

    @unittest.skipIf(os.name == "nt", "os.getuid/getgid not available on Windows")
    def test_includes_uid_and_gid(self):
        """Prints the current UID and GID for the docker --user suggestion."""
        with patch("builtins.print") as mock_print:
            _print_permission_error_help()

        printed_text = " ".join(str(call) for call in mock_print.call_args_list)
        assert str(os.getuid()) in printed_text
        assert str(os.getgid()) in printed_text


@pytest.mark.asyncio
async def test_setup_authentication_already_authorized():
    """Returns True and skips code request when already authorized."""
    temp_dir = tempfile.mkdtemp()
    try:
        mock_client = AsyncMock()
        mock_client.is_user_authorized = AsyncMock(return_value=True)
        mock_me = MagicMock(first_name="John", last_name="Doe", username="johndoe", phone="+1234567890")
        mock_client.get_me = AsyncMock(return_value=mock_me)

        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch("telegram_archive.setup_auth.TelegramClient", return_value=mock_client),
        ):
            result = await setup_authentication()

        assert result is True
        mock_client.connect.assert_awaited_once()
        mock_client.is_user_authorized.assert_awaited_once()
        mock_client.send_code_request.assert_not_awaited()
        mock_client.disconnect.assert_awaited_once()
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_with_code_input():
    """Authenticates with verification code when not yet authorized."""
    temp_dir = tempfile.mkdtemp()
    try:
        mock_client = AsyncMock()
        mock_client.is_user_authorized = AsyncMock(return_value=False)
        mock_client.sign_in = AsyncMock()
        mock_me = MagicMock(first_name="John", last_name=None, username=None, phone="+1234567890")
        mock_client.get_me = AsyncMock(return_value=mock_me)

        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch("telegram_archive.setup_auth.TelegramClient", return_value=mock_client),
            patch("builtins.input", return_value="12345"),
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is True
        mock_client.send_code_request.assert_awaited_once_with("+1234567890")
        mock_client.sign_in.assert_awaited_once_with("+1234567890", "12345")
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_with_2fa_password():
    """Authenticates with 2FA password when sign_in raises password error."""
    temp_dir = tempfile.mkdtemp()
    try:
        mock_client = AsyncMock()
        mock_client.is_user_authorized = AsyncMock(return_value=False)
        mock_client.sign_in = AsyncMock(side_effect=[Exception("Two-steps verification is enabled"), None])
        mock_me = MagicMock(first_name="John", last_name="Doe", username="johndoe", phone="+1234567890")
        mock_client.get_me = AsyncMock(return_value=mock_me)

        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch("telegram_archive.setup_auth.TelegramClient", return_value=mock_client),
            patch("builtins.input", return_value="12345") as mock_input,
            patch("telegram_archive.setup_auth.getpass.getpass", return_value="my2fapassword") as mock_getpass,
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is True
        # The code is typed visibly; the password goes through getpass, which does not echo.
        mock_input.assert_called_once()
        mock_getpass.assert_called_once()
        # First call: code sign-in (raises), second call: password sign-in
        assert mock_client.sign_in.await_count == 2
        mock_client.sign_in.assert_any_call(password="my2fapassword")
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_sign_in_non_2fa_error_reraises():
    """Re-raises sign_in errors that are not 2FA-related."""
    temp_dir = tempfile.mkdtemp()
    try:
        mock_client = AsyncMock()
        mock_client.is_user_authorized = AsyncMock(return_value=False)
        mock_client.sign_in = AsyncMock(side_effect=Exception("Invalid code"))

        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch("telegram_archive.setup_auth.TelegramClient", return_value=mock_client),
            patch("builtins.input", return_value="12345"),
            patch("builtins.print"),
        ):
            # The non-2FA error bubbles up to the outer except, returns False
            result = await setup_authentication()

        assert result is False
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_value_error_returns_false():
    """Returns False on ValueError (missing credentials)."""
    env_vars = {}
    with patch.dict(os.environ, env_vars, clear=True):
        result = await setup_authentication()
    assert result is False


@pytest.mark.asyncio
async def test_setup_authentication_permission_error_returns_false():
    """Returns False and prints help on PermissionError."""
    temp_dir = tempfile.mkdtemp()
    try:
        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch("telegram_archive.setup_auth.TelegramClient", side_effect=PermissionError("No write access")),
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is False
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_sqlite_unable_to_open_returns_false():
    """Returns False and prints help on sqlite3 unable to open database."""
    temp_dir = tempfile.mkdtemp()
    try:
        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch(
                "telegram_archive.setup_auth.TelegramClient",
                side_effect=sqlite3.OperationalError("unable to open database file"),
            ),
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is False
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_sqlite_other_error_returns_false():
    """Returns False on non-permission sqlite3 errors."""
    temp_dir = tempfile.mkdtemp()
    try:
        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch(
                "telegram_archive.setup_auth.TelegramClient",
                side_effect=sqlite3.OperationalError("database is locked"),
            ),
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is False
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_generic_permission_denied_returns_false():
    """Returns False on generic exception containing 'permission denied'."""
    temp_dir = tempfile.mkdtemp()
    try:
        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch(
                "telegram_archive.setup_auth.TelegramClient",
                side_effect=RuntimeError("permission denied on /data"),
            ),
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is False
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_generic_unable_to_open_db_returns_false():
    """Returns False on generic exception containing 'unable to open database file'."""
    temp_dir = tempfile.mkdtemp()
    try:
        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch(
                "telegram_archive.setup_auth.TelegramClient",
                side_effect=RuntimeError("unable to open database file: /data/session"),
            ),
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is False
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_setup_authentication_generic_error_returns_false():
    """Returns False on generic unexpected exception."""
    temp_dir = tempfile.mkdtemp()
    try:
        env_vars = {
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "abcdef",
            "TELEGRAM_PHONE": "+1234567890",
            "CHAT_TYPES": "private",
            "BACKUP_PATH": temp_dir,
        }
        with (
            patch.dict(os.environ, env_vars, clear=True),
            patch(
                "telegram_archive.setup_auth.TelegramClient",
                side_effect=RuntimeError("unexpected failure"),
            ),
            patch("builtins.print"),
        ):
            result = await setup_authentication()

        assert result is False
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


class TestMain(unittest.TestCase):
    """Test main() entry point."""

    def test_main_success_exits_zero(self):
        """main() exits with code 0 on successful authentication."""
        with (
            patch("telegram_archive.setup_auth.asyncio.run", return_value=True),
            patch("builtins.print"),
            pytest.raises(SystemExit) as exc_info,
        ):
            main()
        assert exc_info.value.code == 0

    def test_main_failure_exits_one(self):
        """main() exits with code 1 on failed authentication."""
        with (
            patch("telegram_archive.setup_auth.asyncio.run", return_value=False),
            patch("builtins.print"),
            pytest.raises(SystemExit) as exc_info,
        ):
            main()
        assert exc_info.value.code == 1

    def test_main_prints_setup_banner(self):
        """main() prints the setup banner before running auth."""
        with (
            patch("telegram_archive.setup_auth.asyncio.run", return_value=True),
            patch("builtins.print") as mock_print,
            pytest.raises(SystemExit),
        ):
            main()

        printed_text = " ".join(str(call) for call in mock_print.call_args_list)
        assert "Telegram Backup - Authentication Setup" in printed_text
        assert "Make sure you have" in printed_text

    def test_main_prints_next_steps_on_success(self):
        """main() prints next steps after successful auth."""
        with (
            patch("telegram_archive.setup_auth.asyncio.run", return_value=True),
            patch("builtins.print") as mock_print,
            pytest.raises(SystemExit),
        ):
            main()

        printed_text = " ".join(str(call) for call in mock_print.call_args_list)
        assert "Setup completed successfully" in printed_text
        assert "Next steps" in printed_text

    def test_main_prints_failure_message_on_error(self):
        """main() prints failure message after failed auth."""
        with (
            patch("telegram_archive.setup_auth.asyncio.run", return_value=False),
            patch("builtins.print") as mock_print,
            pytest.raises(SystemExit),
        ):
            main()

        printed_text = " ".join(str(call) for call in mock_print.call_args_list)
        assert "Setup failed" in printed_text


# --- #590: QR login when the verification code never arrives ---

_QR_ENV = {
    "TELEGRAM_API_ID": "12345",
    "TELEGRAM_API_HASH": "abcdef",
    "TELEGRAM_PHONE": "+1 555 0100",
    "CHAT_TYPES": "private",
}


def _qr_client(me_phone: str = "15550100"):
    """A client that is not authorized yet and offers a QR login."""
    client = AsyncMock()
    client.is_user_authorized = AsyncMock(return_value=False)
    client.sign_in = AsyncMock()
    client.get_me = AsyncMock(return_value=MagicMock(phone=me_phone))
    qr = MagicMock(url="tg://login?token=test")
    qr.expires = datetime.now(UTC) + timedelta(seconds=30)
    qr.wait = AsyncMock(return_value=MagicMock(phone=me_phone))
    qr.recreate = AsyncMock()
    client.qr_login = AsyncMock(return_value=qr)
    return client, qr


async def _run_setup(client, qr_flag=True, input_value="12345"):
    """Run setup_authentication with the given client; returns (result, input, print_qr) mocks."""
    temp_dir = tempfile.mkdtemp()
    try:
        with (
            patch.dict(os.environ, {**_QR_ENV, "BACKUP_PATH": temp_dir}, clear=True),
            patch("telegram_archive.setup_auth.TelegramClient", return_value=client),
            patch("builtins.input", return_value=input_value) as mock_input,
            patch("builtins.print"),
            patch("telegram_archive.setup_auth._print_qr") as mock_print_qr,
        ):
            result = await setup_authentication(qr=qr_flag)
        return result, mock_input, mock_print_qr
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


@pytest.mark.asyncio
async def test_qr_flag_skips_the_code_request():
    client, qr = _qr_client()
    result, mock_input, _ = await _run_setup(client)

    assert result is True
    client.qr_login.assert_awaited_once()
    client.send_code_request.assert_not_awaited()
    client.sign_in.assert_not_awaited()
    mock_input.assert_not_called()


@pytest.mark.asyncio
async def test_qr_login_recreates_an_expired_token():
    client, qr = _qr_client()
    qr.wait.side_effect = [TimeoutError(), MagicMock(phone="15550100")]
    result, _, mock_print_qr = await _run_setup(client)

    assert result is True
    qr.recreate.assert_awaited_once()
    assert mock_print_qr.call_count == 2


@pytest.mark.asyncio
async def test_qr_login_asks_for_the_2fa_password_without_echo():
    client, qr = _qr_client()
    qr.wait.side_effect = SessionPasswordNeededError(None)
    with patch("telegram_archive.setup_auth.getpass.getpass", return_value="test@value/here") as mock_getpass:
        result, mock_input, _ = await _run_setup(client)

    assert result is True
    mock_getpass.assert_called_once()
    client.sign_in.assert_awaited_once_with(password="test@value/here")
    mock_input.assert_not_called()


@pytest.mark.asyncio
async def test_qr_login_gives_up_after_the_last_token_expires():
    client, qr = _qr_client()
    qr.wait.side_effect = TimeoutError()
    result, _, mock_print_qr = await _run_setup(client)

    assert result is False
    # One QR per token; a fresh token is fetched before every QR but the first,
    # plus once more after the last one to collect a scan that came late.
    assert mock_print_qr.call_count == QR_LOGIN_MAX_TOKENS
    assert qr.recreate.await_count == QR_LOGIN_MAX_TOKENS


@pytest.mark.asyncio
async def test_qr_login_expiry_logs_one_line_without_a_traceback(caplog):
    """Nobody scanning is an expected outcome, not a crash."""
    client, qr = _qr_client()
    qr.wait.side_effect = TimeoutError()
    with caplog.at_level("ERROR"):
        result, _, _ = await _run_setup(client)

    assert result is False
    errors = [r for r in caplog.records if r.levelname == "ERROR"]
    assert len(errors) == 1
    assert "expired" in errors[0].getMessage()
    assert errors[0].exc_info is None
    client.disconnect.assert_awaited()


@pytest.mark.asyncio
async def test_qr_login_waits_past_the_token_expiry():
    """A scan confirmed in the token's last moment must still be caught."""
    client, qr = _qr_client()
    result, _, _ = await _run_setup(client)

    assert result is True
    assert qr.wait.await_args.kwargs["timeout"] == QR_LOGIN_TOKEN_SECONDS + QR_LOGIN_GRACE_SECONDS


@pytest.mark.asyncio
@pytest.mark.parametrize("skew_seconds", [-60, 0, 60])
async def test_qr_login_wait_does_not_depend_on_the_local_clock(skew_seconds):
    """The expiry is Telegram's clock: a host clock off by a minute either way
    must neither burn tokens in seconds nor keep an expired code on screen."""
    client, qr = _qr_client()
    qr.expires = datetime.now(UTC) + timedelta(seconds=30 + skew_seconds)
    result, _, _ = await _run_setup(client)

    assert result is True
    assert qr.wait.await_args.kwargs["timeout"] == QR_LOGIN_TOKEN_SECONDS + QR_LOGIN_GRACE_SECONDS


@pytest.mark.asyncio
async def test_qr_login_2fa_raised_by_the_next_token_request_asks_for_the_password():
    """A scan accepted just after the wait gave up surfaces on recreate()."""
    client, qr = _qr_client()
    qr.wait.side_effect = TimeoutError()
    qr.recreate.side_effect = SessionPasswordNeededError(None)
    with patch("telegram_archive.setup_auth.getpass.getpass", return_value="test@value/here") as mock_getpass:
        result, _, _ = await _run_setup(client)

    assert result is True
    mock_getpass.assert_called_once()
    client.sign_in.assert_awaited_once_with(password="test@value/here")


def _late_scan_qr(client, replies):
    """A real QRLogin whose first wait() times out and whose next token request
    answers with ``replies`` (the scan landed after the wait gave up)."""
    from telethon.tl.custom.qrlogin import QRLogin
    from telethon.tl.types import auth

    qr = QRLogin(client, ignored_ids=[])
    qr._resp = auth.LoginToken(expires=datetime.now(UTC) + timedelta(seconds=30), token=b"first")
    client.side_effect = list(replies)
    client._switch_dc = AsyncMock()
    client._on_login = AsyncMock()
    qr.wait = AsyncMock(side_effect=TimeoutError())
    return qr


@pytest.mark.asyncio
async def test_qr_login_scan_seen_by_the_next_token_request_finishes_the_login():
    """Without 2FA a late scan comes back from recreate() as LoginTokenSuccess."""
    from telethon.tl.types import User, auth

    from telegram_archive.setup_auth import _qr_login

    user = User(id=1)
    client = AsyncMock()
    qr = _late_scan_qr(client, [auth.LoginTokenSuccess(authorization=auth.Authorization(user=user))])
    client.qr_login = AsyncMock(return_value=qr)
    with patch("telegram_archive.setup_auth._print_qr") as mock_print_qr:
        await _qr_login(client)

    client._on_login.assert_awaited_once_with(user)
    client._switch_dc.assert_not_awaited()
    assert mock_print_qr.call_count == 1


@pytest.mark.asyncio
async def test_qr_login_late_scan_on_another_dc_imports_the_token_there():
    """A late scan for an account on another DC must be imported on that DC."""
    from telethon.tl.functions.auth import ImportLoginTokenRequest
    from telethon.tl.types import User, auth

    from telegram_archive.setup_auth import _qr_login

    user = User(id=1)
    client = AsyncMock()
    qr = _late_scan_qr(
        client,
        [
            auth.LoginTokenMigrateTo(dc_id=4, token=b"x"),
            auth.LoginTokenSuccess(authorization=auth.Authorization(user=user)),
        ],
    )
    client.qr_login = AsyncMock(return_value=qr)
    with patch("telegram_archive.setup_auth._print_qr") as mock_print_qr:
        await _qr_login(client)

    client._switch_dc.assert_awaited_once_with(4)
    request = client.await_args_list[-1].args[0]
    assert isinstance(request, ImportLoginTokenRequest)
    assert request.token == b"x"
    client._on_login.assert_awaited_once_with(user)
    assert mock_print_qr.call_count == 1


@pytest.mark.asyncio
async def test_qr_login_late_scan_of_the_last_token_finishes_the_login():
    """A scan of the tenth token that lands after its wait is collected, not reported as expired."""
    from telethon.tl.types import User, auth

    from telegram_archive.setup_auth import _qr_login

    user = User(id=1)
    client = AsyncMock()
    fresh = [
        auth.LoginToken(expires=datetime.now(UTC) + timedelta(seconds=30), token=b"t%d" % i)
        for i in range(QR_LOGIN_MAX_TOKENS - 1)
    ]
    qr = _late_scan_qr(client, [*fresh, auth.LoginTokenSuccess(authorization=auth.Authorization(user=user))])
    client.qr_login = AsyncMock(return_value=qr)
    with patch("telegram_archive.setup_auth._print_qr") as mock_print_qr:
        await _qr_login(client)

    client._on_login.assert_awaited_once_with(user)
    assert mock_print_qr.call_count == QR_LOGIN_MAX_TOKENS


@pytest.mark.asyncio
async def test_qr_login_2fa_after_a_late_scan_of_the_last_token_asks_for_the_password():
    client, qr = _qr_client()
    qr.wait.side_effect = TimeoutError()
    qr.recreate.side_effect = [None] * (QR_LOGIN_MAX_TOKENS - 1) + [SessionPasswordNeededError(None)]
    with patch("telegram_archive.setup_auth.getpass.getpass", return_value="test@value/here") as mock_getpass:
        result, _, mock_print_qr = await _run_setup(client)

    assert result is True
    assert mock_print_qr.call_count == QR_LOGIN_MAX_TOKENS
    mock_getpass.assert_called_once()
    client.sign_in.assert_awaited_once_with(password="test@value/here")


@pytest.mark.asyncio
async def test_typing_qr_at_the_code_prompt_switches_to_qr_login():
    client, qr = _qr_client()
    result, _, _ = await _run_setup(client, qr_flag=False, input_value="qr")

    assert result is True
    client.send_code_request.assert_awaited_once_with("+1 555 0100")
    client.qr_login.assert_awaited_once()
    client.sign_in.assert_not_awaited()


@pytest.mark.asyncio
async def test_qr_login_fails_closed_on_the_wrong_account():
    """Any logged-in account can scan the code; the phone check must still catch it."""
    client, qr = _qr_client(me_phone="15550199")
    result, _, _ = await _run_setup(client)

    assert result is False
    # The wrong account's login is revoked and its session file deleted.
    client.log_out.assert_awaited_once()
    client.disconnect.assert_not_awaited()


@pytest.mark.asyncio
async def test_wrong_account_falls_back_to_disconnect_when_log_out_fails():
    client, qr = _qr_client(me_phone="15550199")
    client.log_out.return_value = False
    result, _, _ = await _run_setup(client)

    assert result is False
    client.log_out.assert_awaited_once()
    client.disconnect.assert_awaited()


def test_print_qr_writes_a_block_and_the_url():
    out = io.StringIO()
    with patch("sys.stdout", out):
        _print_qr("tg://login?token=test")

    text = out.getvalue()
    assert "tg://login?token=test" in text
    assert any(ch in text for ch in "\u2588\u2580\u2584")


async def test_qr_login_failure_other_than_expiry_still_disconnects():
    """A QR error that is not expiry must not leave the connection open."""
    client, qr = _qr_client()
    qr.wait.side_effect = ConnectionError("network dropped")
    result, _, _ = await _run_setup(client)

    assert result is False
    client.disconnect.assert_awaited()


if __name__ == "__main__":
    unittest.main()
