"""Flood-wait visibility (upstream PR #124).

Goal: make Telethon flood-waits visible in the scheduler log so a long silent
pause during backfill can be diagnosed instead of mistaken for a hang.

Three things under test:
1. Config exposes ``flood_sleep_threshold=0`` in the shared client kwargs so
   Telethon always raises ``FloodWaitError`` instead of sleeping silently.
2. A thin retry wrapper around ``client.iter_messages`` catches the error,
   logs the wait (above ``FLOOD_WAIT_LOG_THRESHOLD``), resumes iteration from
   the last yielded message id, and gives up after ``MAX_FLOOD_RETRIES``
   consecutive flood-waits without progress.
3. waits above ``MAX_FLOOD_WAIT_SECONDS`` abort instead of retrying before
   Telegram's required wait has elapsed.
"""

import importlib
import logging
import os
import sys
import tempfile
import types
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from telethon.errors import ChatIdInvalidError, FloodWaitError, PeerIdInvalidError


def _patch_db_module(monkeypatch):
    """Stub ``telegram_archive.db`` so we can import telegram_backup without a real adapter.

    Reloads ``telegram_archive.connection`` and ``telegram_archive.telegram_backup`` against the stub so
    they pick up the fake module. Tests that don't import telegram_backup
    don't need this — see ``test_config_kwargs_include_flood_sleep_threshold_zero``.
    """
    fake_db_module = types.ModuleType("telegram_archive.db")
    fake_db_module.DatabaseAdapter = object
    fake_db_module.create_adapter = AsyncMock()
    fake_db_module.get_db_manager = AsyncMock()
    monkeypatch.setitem(sys.modules, "telegram_archive.db", fake_db_module)

    import telegram_archive.connection
    import telegram_archive.telegram_backup

    importlib.reload(telegram_archive.connection)
    importlib.reload(telegram_archive.telegram_backup)


@pytest.fixture
def fake_db(monkeypatch):
    """Opt-in fixture for tests that import telegram_archive.telegram_backup."""
    _patch_db_module(monkeypatch)
    yield
    # Restore the REAL telegram_archive.db before reloading: fixture teardown runs before
    # monkeypatch's own undo, so without this the reload re-imports the modules
    # against the fake again and leaves every later test file a stale
    # create_adapter — an order-dependent poisoning, not a cleanup.
    monkeypatch.undo()
    if "telegram_archive.db" in sys.modules:
        import telegram_archive.connection
        import telegram_archive.telegram_backup

        importlib.reload(telegram_archive.connection)
        importlib.reload(telegram_archive.telegram_backup)


def test_config_kwargs_include_flood_sleep_threshold_zero():
    from telegram_archive.config import Config

    env = {
        "CHAT_TYPES": "private",
        "BACKUP_PATH": tempfile.mkdtemp(),
        "TELEGRAM_API_ID": "1",
        "TELEGRAM_API_HASH": "x",
        "TELEGRAM_PHONE": "+1",
    }
    with patch.dict(os.environ, env, clear=True):
        config = Config()

    kwargs = config.get_telegram_client_kwargs()
    assert kwargs.get("flood_sleep_threshold") == 0


def test_flood_env_int_parser_invalid_falls_back(fake_db, caplog):
    """Invalid retry/wait env values should fall back consistently."""
    from telegram_archive import telegram_backup

    with patch.dict(os.environ, {"MAX_FLOOD_WAIT_SECONDS": "not-an-int"}), caplog.at_level(logging.WARNING):
        value = telegram_backup._get_int_env("MAX_FLOOD_WAIT_SECONDS", 3600)

    assert value == 3600
    assert any("Invalid MAX_FLOOD_WAIT_SECONDS" in r.getMessage() for r in caplog.records)


@pytest.mark.asyncio
async def test_connection_passes_flood_sleep_threshold_to_client(fake_db):
    from telegram_archive.connection import TelegramConnection

    config = MagicMock()
    config.validate_credentials = MagicMock()
    config.session_path = "/tmp/test-session"
    config.api_id = 12345
    config.api_hash = "hash"
    config.get_telegram_client_kwargs.return_value = {"flood_sleep_threshold": 0}

    client = AsyncMock()
    client.session = SimpleNamespace(_conn=None)
    client.is_user_authorized.return_value = True
    client.get_me.return_value = SimpleNamespace(first_name="Test", phone="123")

    with (
        patch("telegram_archive.connection.TelegramClient", return_value=client) as client_cls,
        patch.object(TelegramConnection, "_session_has_auth", return_value=False),
        patch("telegram_archive.connection.shutil.copy2"),
        patch("telegram_archive.connection.copy_live_session"),
    ):
        connection = TelegramConnection(config)
        await connection.connect()

    _, kwargs = client_cls.call_args
    assert kwargs.get("flood_sleep_threshold") == 0


@pytest.mark.asyncio
async def test_iter_with_flood_retry_logs_and_resumes_after_partial_progress(caplog, fake_db):
    """First call yields id=1 then raises; second call resumes at min_id=1."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def seeded_iter(entity, min_id=0, reverse=True, **_):
        calls["n"] += 1
        if calls["n"] == 1:
            yield SimpleNamespace(id=1)
            raise FloodWaitError(request=None, capture=15)
        assert min_id == 1
        for i in (2, 3):
            yield SimpleNamespace(id=i)

    fake_client = SimpleNamespace(iter_messages=seeded_iter)
    collected: list[int] = []

    async def fast_sleep(_):
        return None

    with (
        caplog.at_level(logging.WARNING, logger="telegram_archive.telegram_backup"),
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
    ):
        async for msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            collected.append(msg.id)

    assert collected == [1, 2, 3]
    assert calls["n"] == 2
    assert any("FloodWait" in r.getMessage() and "15" in r.getMessage() for r in caplog.records)


@pytest.mark.asyncio
async def test_iter_with_flood_retry_handles_flood_before_any_yield(caplog, fake_db):
    """FloodWait on the very first call (no progress) — resume_from must stay
    at the original min_id and iteration must continue once the wait clears."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def first_call_floods(entity, min_id=0, **_):
        calls["n"] += 1
        if calls["n"] == 1:
            assert min_id == 100
            raise FloodWaitError(request=None, capture=15)
            yield  # unreachable; satisfies async-generator contract
        assert min_id == 100  # still the original min_id, not advanced
        for i in (101, 102):
            yield SimpleNamespace(id=i)

    fake_client = SimpleNamespace(iter_messages=first_call_floods)
    collected: list[int] = []

    async def fast_sleep(_):
        return None

    with (
        caplog.at_level(logging.WARNING, logger="telegram_archive.telegram_backup"),
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
    ):
        async for msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=100, reverse=True):
            collected.append(msg.id)

    assert collected == [101, 102]
    assert calls["n"] == 2


@pytest.mark.asyncio
async def test_iter_with_flood_retry_survives_consecutive_floods(caplog, fake_db):
    """Three consecutive FloodWaitErrors before success — common in production."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def thrice_floods(entity, min_id=0, **_):
        calls["n"] += 1
        if calls["n"] <= 3:
            raise FloodWaitError(request=None, capture=15)
            yield  # unreachable
        for i in (1, 2):
            yield SimpleNamespace(id=i)

    fake_client = SimpleNamespace(iter_messages=thrice_floods)
    collected: list[int] = []

    async def fast_sleep(_):
        return None

    with (
        caplog.at_level(logging.WARNING, logger="telegram_archive.telegram_backup"),
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
    ):
        async for msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            collected.append(msg.id)

    assert collected == [1, 2]
    assert calls["n"] == 4


@pytest.mark.asyncio
async def test_iter_with_flood_retry_resets_counter_on_progress(caplog, fake_db):
    """Each successful yield must reset the retry counter so a long backfill
    that hits one flood-wait per chunk doesn't trip the cap."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def alternating(entity, min_id=0, **_):
        calls["n"] += 1
        # Yield one message, then flood. Repeat enough times that without a
        # counter reset, MAX_FLOOD_RETRIES (5) would be exceeded.
        if calls["n"] <= 7:
            yield SimpleNamespace(id=calls["n"])
            raise FloodWaitError(request=None, capture=15)
        # Final call: drain to completion
        yield SimpleNamespace(id=99)

    fake_client = SimpleNamespace(iter_messages=alternating)
    collected: list[int] = []

    async def fast_sleep(_):
        return None

    with (
        caplog.at_level(logging.WARNING, logger="telegram_archive.telegram_backup"),
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
    ):
        async for msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            collected.append(msg.id)

    assert collected == [1, 2, 3, 4, 5, 6, 7, 99]


@pytest.mark.asyncio
async def test_iter_with_flood_retry_gives_up_after_max_retries(caplog, fake_db):
    """Flood-wait without progress past MAX_FLOOD_RETRIES must raise."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def always_floods(entity, min_id=0, **_):
        calls["n"] += 1
        raise FloodWaitError(request=None, capture=15)
        yield  # unreachable

    fake_client = SimpleNamespace(iter_messages=always_floods)

    async def fast_sleep(_):
        return None

    with (
        caplog.at_level(logging.ERROR, logger="telegram_archive.telegram_backup"),
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
        pytest.raises(FloodWaitError),
    ):
        async for _msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            pass

    assert calls["n"] == telegram_backup.MAX_FLOOD_RETRIES + 1
    assert any("exceeded" in r.getMessage().lower() for r in caplog.records)


@pytest.mark.asyncio
async def test_iter_with_flood_retry_aborts_waits_above_max(fake_db):
    """An e.seconds value above MAX_FLOOD_WAIT_SECONDS must not retry early."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def one_huge_flood(entity, min_id=0, **_):
        calls["n"] += 1
        if calls["n"] == 1:
            raise FloodWaitError(request=None, capture=86400)  # 1 day
            yield
        yield SimpleNamespace(id=1)

    fake_client = SimpleNamespace(iter_messages=one_huge_flood)
    sleeps: list[float] = []

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with patch.object(telegram_backup.asyncio, "sleep", record_sleep), pytest.raises(FloodWaitError):
        async for _msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            pass

    assert sleeps == []
    assert calls["n"] == 1


@pytest.mark.asyncio
async def test_iter_with_flood_retry_preserves_max_id_kwarg(fake_db):
    """Gap-fill call sites pass ``max_id`` via **kwargs; it must be forwarded
    on the post-flood retry too, otherwise the gap fetch turns into a full scan."""
    from telegram_archive import telegram_backup

    seen_kwargs: list[dict] = []
    calls = {"n": 0}

    async def capture_kwargs(entity, min_id=0, **kwargs):
        calls["n"] += 1
        seen_kwargs.append({"min_id": min_id, **kwargs})
        if calls["n"] == 1:
            raise FloodWaitError(request=None, capture=15)
            yield
        yield SimpleNamespace(id=42)

    fake_client = SimpleNamespace(iter_messages=capture_kwargs)

    async def fast_sleep(_):
        return None

    with patch.object(telegram_backup.asyncio, "sleep", fast_sleep):
        async for _msg in telegram_backup.iter_messages_with_flood_retry(
            fake_client, "chat", min_id=10, max_id=100, reverse=True
        ):
            pass

    assert len(seen_kwargs) == 2
    for kw in seen_kwargs:
        assert kw["max_id"] == 100
        assert kw["reverse"] is True


@pytest.mark.asyncio
async def test_iter_with_flood_retry_suppresses_short_wait_logs(caplog, fake_db):
    """FLOOD_WAIT_LOG_THRESHOLD must silence routine short waits."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def short_then_done(entity, min_id=0, **_):
        calls["n"] += 1
        if calls["n"] == 1:
            raise FloodWaitError(request=None, capture=3)
            yield
        yield SimpleNamespace(id=1)

    fake_client = SimpleNamespace(iter_messages=short_then_done)

    async def fast_sleep(_):
        return None

    with (
        caplog.at_level(logging.WARNING, logger="telegram_archive.telegram_backup"),
        patch.dict(os.environ, {"FLOOD_WAIT_LOG_THRESHOLD": "10"}),
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
    ):
        async for _msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            pass

    flood_logs = [r for r in caplog.records if "FloodWait" in r.getMessage()]
    assert flood_logs == [], f"Short wait should be silent, got {[r.getMessage() for r in flood_logs]}"


@pytest.mark.asyncio
async def test_iter_with_flood_retry_rejects_non_reverse(fake_db):
    """Wrapper must reject calls without reverse=True to prevent silent data corruption."""
    from telegram_archive import telegram_backup

    with pytest.raises(ValueError, match="reverse=True"):
        async for _ in telegram_backup.iter_messages_with_flood_retry(None, "chat", min_id=0):
            pass


@pytest.mark.asyncio
async def test_iter_with_flood_retry_clamps_negative_sleep(fake_db):
    """Negative e.seconds must be clamped to 0 — never pass a negative to asyncio.sleep."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def negative_flood(entity, min_id=0, **_):
        calls["n"] += 1
        if calls["n"] == 1:
            raise FloodWaitError(request=None, capture=-5)
            yield
        yield SimpleNamespace(id=1)

    fake_client = SimpleNamespace(iter_messages=negative_flood)
    sleeps: list[float] = []

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with (
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        patch("telegram_archive.telegram_backup.random.uniform", return_value=1.0),
    ):
        async for _msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            pass

    # Backoff for retry 1: min(300, 2*2^0)=2; max(0, 2)=2 + jitter 1.0 = 3.0
    assert sleeps == [3.0], f"Expected sleep(max(0,2)+1=3) for negative e.seconds, got {sleeps}"


@pytest.mark.asyncio
async def test_iter_with_flood_retry_tolerates_bad_log_threshold_env(fake_db):
    """Invalid FLOOD_WAIT_LOG_THRESHOLD must fall back to default 10, not crash."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def one_flood(entity, min_id=0, **_):
        calls["n"] += 1
        if calls["n"] == 1:
            raise FloodWaitError(request=None, capture=15)
            yield
        yield SimpleNamespace(id=1)

    fake_client = SimpleNamespace(iter_messages=one_flood)

    async def fast_sleep(_):
        return None

    with (
        patch.dict(os.environ, {"FLOOD_WAIT_LOG_THRESHOLD": "not_a_number"}),
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
    ):
        collected = []
        async for msg in telegram_backup.iter_messages_with_flood_retry(fake_client, "chat", min_id=0, reverse=True):
            collected.append(msg.id)

    assert collected == [1]


@pytest.mark.asyncio
async def test_call_with_flood_retry_retries_and_succeeds(fake_db):
    """call_with_flood_retry must retry on FloodWaitError then return the result."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}

    async def flaky_get_me():
        calls["n"] += 1
        if calls["n"] <= 2:
            raise FloodWaitError(request=None, capture=5)
        return SimpleNamespace(first_name="Test", phone="123")

    async def fast_sleep(_):
        return None

    with patch.object(telegram_backup.asyncio, "sleep", fast_sleep):
        result = await telegram_backup.call_with_flood_retry(flaky_get_me)

    assert result.first_name == "Test"
    assert calls["n"] == 3


@pytest.mark.asyncio
async def test_call_with_flood_retry_gives_up(fake_db):
    """call_with_flood_retry must raise after exceeding max retries."""
    from telegram_archive import telegram_backup

    async def always_floods():
        raise FloodWaitError(request=None, capture=5)

    async def fast_sleep(_):
        return None

    with (
        patch.object(telegram_backup.asyncio, "sleep", fast_sleep),
        pytest.raises(FloodWaitError),
    ):
        await telegram_backup.call_with_flood_retry(always_floods)


@pytest.mark.asyncio
async def test_call_with_flood_retry_aborts_excessive_wait(fake_db):
    """call_with_flood_retry must not sleep when Telegram asks for an excessive wait."""
    from telegram_archive import telegram_backup

    sleeps: list[float] = []

    async def huge_wait():
        raise FloodWaitError(request=None, capture=86400)

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with (
        patch.object(telegram_backup, "MAX_FLOOD_WAIT_SECONDS", 30),
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        pytest.raises(FloodWaitError),
    ):
        await telegram_backup.call_with_flood_retry(huge_wait)

    assert sleeps == []


@pytest.mark.asyncio
async def test_call_with_flood_retry_clamps_negative_sleep(fake_db):
    """Negative e.seconds in call_with_flood_retry must be clamped to 0."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}
    sleeps: list[float] = []

    async def negative_then_ok():
        calls["n"] += 1
        if calls["n"] == 1:
            raise FloodWaitError(request=None, capture=-10)
        return "ok"

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with (
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        patch("telegram_archive.telegram_backup.random.uniform", return_value=1.0),
    ):
        result = await telegram_backup.call_with_flood_retry(negative_then_ok)

    assert result == "ok"
    # Backoff for retry 1: min(300, 2*2^0)=2; max(0, 2)=2 + jitter 1.0 = 3.0
    assert sleeps == [3.0], f"Expected sleep(max(0,2)+1=3) for negative e.seconds, got {sleeps}"


@pytest.mark.asyncio
async def test_call_with_flood_retry_flood_wait_exponential_backoff(fake_db):
    """FloodWaitError retries must escalate sleep via exponential backoff,
    not just use the raw e.seconds from Telegram."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}
    sleeps = []

    async def always_small_flood():
        calls["n"] += 1
        if calls["n"] <= 4:
            raise FloodWaitError(request=None, capture=1)  # Telegram says "wait 1s"
        return "success"

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with (
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        patch("telegram_archive.telegram_backup.random.uniform", return_value=1.0),
    ):
        result = await telegram_backup.call_with_flood_retry(always_small_flood, max_retries=5)

    assert result == "success"
    assert calls["n"] == 5
    # Expected: backoff = min(300, 2 * 2^(retry-1)), effective = max(e.seconds, backoff) + jitter
    # retry 1: max(1, 2) + 1.0 = 3.0
    # retry 2: max(1, 4) + 1.0 = 5.0
    # retry 3: max(1, 8) + 1.0 = 9.0
    # retry 4: max(1, 16) + 1.0 = 17.0
    assert sleeps == [3.0, 5.0, 9.0, 17.0]


@pytest.mark.asyncio
async def test_call_with_flood_retry_flood_wait_exponential_backoff_respects_env(fake_db):
    """FloodWaitError retries must respect BACKOFF_MIN_SECONDS and BACKOFF_MAX_SECONDS env vars."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}
    sleeps = []

    async def always_small_flood():
        calls["n"] += 1
        if calls["n"] <= 4:
            raise FloodWaitError(request=None, capture=1)  # Telegram says "wait 1s"
        return "success"

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with (
        patch.object(telegram_backup, "BACKOFF_MIN_SECONDS", 10.0),
        patch.object(telegram_backup, "BACKOFF_MAX_SECONDS", 25.0),
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        patch("telegram_archive.telegram_backup.random.uniform", return_value=1.0),
    ):
        result = await telegram_backup.call_with_flood_retry(always_small_flood, max_retries=5)

    assert result == "success"
    assert calls["n"] == 5
    # Expected: backoff = min(25.0, 10.0 * 2^(retry-1)), effective = max(e.seconds, backoff) + jitter
    # retry 1: max(1, 10.0) + 1.0 = 11.0
    # retry 2: max(1, 20.0) + 1.0 = 21.0
    # retry 3: max(1, 25.0) + 1.0 = 26.0
    # retry 4: max(1, 25.0) + 1.0 = 26.0
    assert sleeps == [11.0, 21.0, 26.0, 26.0]


@pytest.mark.asyncio
async def test_call_with_flood_retry_transient_error_backoff(fake_db):
    """Verify call_with_flood_retry retries transient errors with exponential backoff."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}
    sleeps = []

    async def flaky_api():
        calls["n"] += 1
        if calls["n"] <= 3:
            raise ConnectionError("connection lost")
        return "success"

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with (
        patch.object(telegram_backup, "BACKOFF_MIN_SECONDS", 2.0),
        patch.object(telegram_backup, "BACKOFF_MAX_SECONDS", 300.0),
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        patch("telegram_archive.telegram_backup.random.uniform", return_value=1.0),
    ):
        result = await telegram_backup.call_with_flood_retry(flaky_api, max_retries=5)

    assert result == "success"
    assert calls["n"] == 4
    # Expected sleeps:
    # 1st retry: min(300.0, 2.0 * (2 ** 0)) + 1.0 = 2.0 + 1.0 = 3.0
    # 2nd retry: min(300.0, 2.0 * (2 ** 1)) + 1.0 = 4.0 + 1.0 = 5.0
    # 3rd retry: min(300.0, 2.0 * (2 ** 2)) + 1.0 = 8.0 + 1.0 = 9.0
    assert sleeps == [3.0, 5.0, 9.0]


@pytest.mark.asyncio
async def test_call_with_flood_retry_transient_error_respects_max_cap(fake_db):
    """Verify call_with_flood_retry respects BACKOFF_MAX_SECONDS."""
    from telegram_archive import telegram_backup

    calls = {"n": 0}
    sleeps = []

    async def flaky_api():
        calls["n"] += 1
        if calls["n"] <= 4:
            raise TimeoutError("timeout")
        return "success"

    async def record_sleep(seconds):
        sleeps.append(seconds)

    with (
        patch.object(telegram_backup, "BACKOFF_MIN_SECONDS", 200.0),
        patch.object(telegram_backup, "BACKOFF_MAX_SECONDS", 250.0),
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        patch("telegram_archive.telegram_backup.random.uniform", return_value=1.0),
    ):
        result = await telegram_backup.call_with_flood_retry(flaky_api, max_retries=5)

    assert result == "success"
    assert calls["n"] == 5
    # Expected sleeps:
    # 1st retry: min(250.0, 200.0 * 1) + 1.0 = 201.0
    # 2nd retry: min(250.0, 200.0 * 2) + 1.0 = 250.0 + 1.0 = 251.0
    # 3rd retry: min(250.0, 200.0 * 4) + 1.0 = 251.0
    # 4th retry: min(250.0, 200.0 * 8) + 1.0 = 251.0
    assert sleeps == [201.0, 251.0, 251.0, 251.0]


@pytest.mark.asyncio
async def test_call_with_flood_retry_gives_up_on_transient_error(fake_db):
    """Verify call_with_flood_retry raises after exceeding max retries on transient errors."""
    from telegram_archive import telegram_backup

    async def broken_api():
        raise OSError("disk failure")

    async def record_sleep(seconds):
        pass

    with (
        patch.object(telegram_backup.asyncio, "sleep", record_sleep),
        pytest.raises(OSError, match="disk failure"),
    ):
        await telegram_backup.call_with_flood_retry(broken_api, max_retries=3)


@pytest.mark.parametrize("error_type", [ChatIdInvalidError, PeerIdInvalidError])
@pytest.mark.asyncio
async def test_call_with_flood_retry_rejects_terminal_peer_errors_immediately(fake_db, error_type):
    """Permanent peer identifiers must not consume transient retry delays."""
    from telegram_archive import telegram_backup

    attempts = 0

    async def invalid_peer():
        nonlocal attempts
        attempts += 1
        raise error_type(request=MagicMock())

    sleep = AsyncMock()
    with (
        patch.object(telegram_backup.asyncio, "sleep", sleep),
        pytest.raises(error_type),
    ):
        await telegram_backup.call_with_flood_retry(invalid_peer, max_retries=5)

    assert attempts == 1
    sleep.assert_not_awaited()


# ---------------------------------------------------------------------------
# Media flood absorption (#232): absorb_media_floods
#
# These pin OUR contract at the seam: the client-wide threshold is raised for
# the duration of a media transfer and restored afterwards, while the global
# client kwargs stay 0 (#124). The absorbed sleep itself happens inside
# vendored Telethon and is not re-tested here.
# ---------------------------------------------------------------------------


@pytest.mark.asyncio
async def test_absorb_media_floods_sets_threshold_and_restores(fake_db):
    from telegram_archive.telegram_backup import absorb_media_floods

    client = SimpleNamespace(flood_sleep_threshold=0)
    async with absorb_media_floods(client, 60):
        assert client.flood_sleep_threshold == 60
    assert client.flood_sleep_threshold == 0


@pytest.mark.asyncio
async def test_absorb_media_floods_restores_on_exception(fake_db):
    from telegram_archive.telegram_backup import absorb_media_floods

    client = SimpleNamespace(flood_sleep_threshold=0)
    with pytest.raises(RuntimeError, match="boom"):
        async with absorb_media_floods(client, 60):
            raise RuntimeError("boom")
    assert client.flood_sleep_threshold == 0


@pytest.mark.asyncio
async def test_absorb_media_floods_refcount_overlap(fake_db):
    """Models a sweep download and a listener download overlapping on the
    shared client: the threshold is only restored when the LAST one exits."""
    from telegram_archive.telegram_backup import absorb_media_floods

    client = SimpleNamespace(flood_sleep_threshold=0)
    cm_a = absorb_media_floods(client, 60)
    cm_b = absorb_media_floods(client, 60)
    await cm_a.__aenter__()
    assert client.flood_sleep_threshold == 60
    await cm_b.__aenter__()
    assert client.flood_sleep_threshold == 60
    await cm_a.__aexit__(None, None, None)
    # B still holds the context — the threshold must NOT be restored yet.
    assert client.flood_sleep_threshold == 60
    await cm_b.__aexit__(None, None, None)
    assert client.flood_sleep_threshold == 0


@pytest.mark.asyncio
async def test_absorb_media_floods_zero_threshold_noop(fake_db):
    """Threshold 0 keeps the pre-#232 raise-immediately behavior untouched."""
    from telegram_archive.telegram_backup import absorb_media_floods

    client = SimpleNamespace(flood_sleep_threshold=0)
    async with absorb_media_floods(client, 0):
        assert client.flood_sleep_threshold == 0
    assert client.flood_sleep_threshold == 0
    assert not hasattr(client, "_ta_media_flood_depth")
    assert not hasattr(client, "_ta_media_flood_base")


@pytest.mark.asyncio
async def test_absorb_media_floods_non_int_threshold_noop(fake_db):
    """A MagicMock threshold (auto-created config attr) must be inert."""
    from telegram_archive.telegram_backup import absorb_media_floods

    client = SimpleNamespace(flood_sleep_threshold=0)
    async with absorb_media_floods(client, MagicMock()):
        assert client.flood_sleep_threshold == 0
    assert client.flood_sleep_threshold == 0
    assert not hasattr(client, "_ta_media_flood_depth")


@pytest.mark.asyncio
async def test_fetch_media_bytes_sets_flood_threshold_during_download(fake_db):
    """_fetch_media_bytes raises the threshold for the download window only."""
    from telegram_archive.telegram_backup import TelegramBackup

    backup = TelegramBackup.__new__(TelegramBackup)
    backup.account_id = 1
    config = MagicMock()
    config.media_flood_sleep_threshold = 60
    backup.config = config  # `is True` gate keeps MagicMock configs single-stream
    backup.db = AsyncMock()

    observed = []
    client = SimpleNamespace(flood_sleep_threshold=0)

    async def _download_media(message, tmp_path):
        observed.append(client.flood_sleep_threshold)
        return tmp_path

    client.download_media = _download_media
    backup.client = client

    result = await backup._fetch_media_bytes(MagicMock(), "/tmp/media.part", 123)

    assert result == "/tmp/media.part"
    assert observed == [60]
    assert client.flood_sleep_threshold == 0


@pytest.mark.asyncio
async def test_absorb_media_floods_restores_on_external_cancellation(fake_db):
    """Cancellation mid-transfer (e.g. a wait_for timeout) still restores the threshold."""
    import asyncio

    from telegram_archive.telegram_backup import absorb_media_floods

    client = SimpleNamespace(flood_sleep_threshold=0)
    entered = asyncio.Event()

    async def _hold():
        async with absorb_media_floods(client, 60):
            entered.set()
            await asyncio.sleep(30)

    task = asyncio.create_task(_hold())
    await entered.wait()
    assert client.flood_sleep_threshold == 60
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert client.flood_sleep_threshold == 0
    assert client._ta_media_flood_depth == 0


def _make_media_backup():
    """Minimal TelegramBackup for exercising _download_media_to_path directly."""
    from telegram_archive.telegram_backup import TelegramBackup

    backup = TelegramBackup.__new__(TelegramBackup)
    backup.account_id = 1
    backup.config = MagicMock()  # non-int download_timeout_seconds → no wait_for bound
    backup.db = AsyncMock()
    backup.client = AsyncMock()
    return backup


@pytest.mark.asyncio
async def test_download_media_valueerror_flood_exhaustion_logged(fake_db, caplog, tmp_path):
    """Telethon's request-retries ValueError is surfaced as likely flood exhaustion (#232)."""
    backup = _make_media_backup()
    backup._fetch_media_bytes_bounded = AsyncMock(side_effect=ValueError("Request was unsuccessful 5 time(s)"))

    with caplog.at_level(logging.WARNING, logger="telegram_archive.telegram_backup"), pytest.raises(ValueError):
        await backup._download_media_to_path(MagicMock(), str(tmp_path / "m.part"), 123, 42)

    assert any("repeated in-request retries" in r.getMessage() for r in caplog.records)


@pytest.mark.asyncio
async def test_download_media_foreign_valueerror_not_mislabeled(fake_db, caplog, tmp_path):
    """A ValueError from anywhere else must not be labeled as flood exhaustion."""
    backup = _make_media_backup()
    backup._fetch_media_bytes_bounded = AsyncMock(side_effect=ValueError("unrelated parsing problem"))

    with caplog.at_level(logging.WARNING, logger="telegram_archive.telegram_backup"), pytest.raises(ValueError):
        await backup._download_media_to_path(MagicMock(), str(tmp_path / "m.part"), 123, 42)

    assert not any("repeated in-request retries" in r.getMessage() for r in caplog.records)
