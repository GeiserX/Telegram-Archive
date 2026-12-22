"""Where a read takes sender details from is decided once, from the grant, and must be named."""

# ruff: noqa: F401, F811  (the imported ``archive`` is a fixture)

from unittest.mock import AsyncMock, MagicMock

import pytest
from test_sender_details import GROUP, WHEN, archive, seed

from telegram_archive.db.adapter import SenderSource, sender_source_for
from telegram_archive.web import main as web_main


@pytest.mark.parametrize("raw", ["", "{", "null", '"2"', '[2, "x"]', "[true]", "{}"])
async def test_a_grant_that_cannot_be_read_is_a_grant(archive, raw):
    await seed(archive)
    for column in ("allowed_accounts", "allowed_chat_refs"):
        accounts, refs = web_main._grants_from_row({column: raw})
        assert await sender_source_for(archive, accounts, refs) is SenderSource.ACCOUNT
    accounts, refs = web_main._grants_from_row({"allowed_chat_ids": "[]"})
    assert await sender_source_for(archive, accounts, refs) is SenderSource.ACCOUNT


@pytest.mark.parametrize("answer", [[], [1, 2], None, RuntimeError("down")])
async def test_an_account_count_that_is_not_one_reads_the_account(answer):
    db = MagicMock()
    db.get_account_ids = AsyncMock(side_effect=[answer] if isinstance(answer, Exception) else None, return_value=answer)
    assert await sender_source_for(db, {1}, None) is SenderSource.ACCOUNT
    assert await sender_source_for(None, None, {"r"}) is SenderSource.ACCOUNT


async def test_the_source_is_a_required_argument(real_adapter):
    with pytest.raises(TypeError):
        await real_adapter.get_messages_paginated(1)
    with pytest.raises(TypeError):
        await real_adapter.get_pinned_messages(1)
    with pytest.raises(TypeError):
        await real_adapter.get_media_paginated(1)
    with pytest.raises(TypeError):
        await real_adapter.find_message_by_date_with_joins(1, WHEN)
    with pytest.raises(TypeError):
        real_adapter.get_messages_for_export(1)
    with pytest.raises(TypeError):
        await real_adapter.get_all_chats(with_preview=True)


@pytest.mark.parametrize("value", [None, "archive", True, False])
async def test_only_the_exact_member_reads_the_archive_row(archive, value):
    await seed(archive)
    rows = await archive.get_messages_paginated(GROUP[2], account_id=2, senders=value)
    assert {row["first_name"] for row in rows} == {None}
