# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the installed Python rollback package with an offline adapter and a synthetic client."""

import asyncio
import json
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from telegram_archive import Config, TelegramBackup, run_backup


async def probe():
    events = []
    config = Config()
    db = AsyncMock()
    db.get_all_chats.return_value = []
    db.delete_voice_note_audio_twins.return_value = 0
    db.get_metadata.return_value = None
    client = SimpleNamespace(
        is_connected=Mock(return_value=True),
        is_user_authorized=AsyncMock(return_value=True),
        get_me=AsyncMock(return_value=SimpleNamespace(id=99)),
        start=AsyncMock(),
        get_dialogs=AsyncMock(return_value=[]),
        disconnect=AsyncMock(),
        flood_sleep_threshold=0,
    )

    async def resolve(c, adapter):
        assert c is client and adapter is db
        events.append("resolve")
        return 42

    try:
        TelegramBackup(config, db)
    except ValueError:
        events.append("missing row")
    else:
        raise AssertionError("accepted a missing resolver")

    backup = TelegramBackup(config, db, client, account_resolver=resolve)
    assert backup.account is config.accounts[0]
    client.is_connected.return_value = False
    for authorized in (False, True):
        try:
            await backup.connect()
        except RuntimeError:
            events.append("rejected")
        else:
            raise AssertionError("accepted a disconnected or unauthorized client")
        assert backup.account_id is None
        client.is_connected.return_value = True
        client.is_user_authorized.return_value = authorized
    await backup.connect()
    assert backup.account_id == 42
    await backup.disconnect()
    db.close.assert_not_awaited()

    async def ensure(*, telegram_user_id, env_index, label):
        assert (telegram_user_id, env_index, label) == (99, 1, "default")
        events.append("ensure")
        return 43

    async def metadata(key, value):
        events.append([key, value if key == "backup_in_progress" else "set"])

    db.set_metadata.side_effect = metadata
    db.ensure_account.side_effect = ensure
    db.close.side_effect = lambda: events.append("close")
    client.is_user_authorized.side_effect = lambda: events.append("authorized") or True
    client.start.side_effect = lambda **kwargs: events.append("start")
    client.get_dialogs.side_effect = lambda folder: events.append(["dialogs", folder]) or []
    with (
        patch("telegram_archive.telegram_backup.create_adapter", AsyncMock(return_value=db)),
        patch("telegram_archive.repair_media_extensions.repair_media_extensions", new_callable=AsyncMock) as repair,
    ):
        repair.side_effect = lambda root, adapter: events.append("repair")
        assert await run_backup(config, client) is None
        db.backfill_is_outgoing.assert_awaited_once_with(99, account_id=43)
        assert events[-4:] == [["dialogs", 0], ["dialogs", 1], ["backup_in_progress", "0"], "close"]
        repair.side_effect = LookupError
        try:
            await run_backup(config, client, account_id=44)
        except LookupError:
            events.append("propagated")
        else:
            raise AssertionError("repair error lost")
        assert events[-3:] == ["authorized", "close", "propagated"]
        db.ensure_account.assert_awaited_once()
        assert db.close.await_count == 2
    client.disconnect.assert_not_awaited()
    assert events[:8] == ["missing row", "rejected", "rejected", "resolve", "authorized", "ensure", "repair", "start"]
    print(json.dumps(events))


asyncio.run(probe())
