"""The viewer's two opt-in display filters, on real engines.

``hide_pending_media`` drops the messages whose media the backup will still
try to download; ``hide_service`` drops the service messages. Both are off by
default, both narrow the page, every cursor and the search count alike, and
neither may turn a row the archive holds into a 500, whatever its
``raw_data`` says. Each case below seeds a row the filter must keep beside one
it must drop, so a filter that drops nothing or everything fails.
"""

from contextlib import contextmanager
from datetime import datetime, timedelta

import pytest
from sqlalchemy import update

from telegram_archive.db.adapter import ChatScope, SenderSource
from telegram_archive.db.models import Media, Message

BASE = datetime(2026, 1, 1, 12, 0, 0)
CHAT = 940001
CAP = 3


async def _seed_chat(adapter, *, account_id: int = 1) -> None:
    await adapter.upsert_chat({"id": CHAT, "type": "group", "title": "fixture chat"}, account_id=account_id)


async def _seed_message(adapter, message_id: int, text: str = "", *, account_id: int = 1, **fields) -> None:
    await adapter.insert_message(
        {
            "id": message_id,
            "chat_id": CHAT,
            "sender_id": 4242,
            "date": BASE + timedelta(minutes=message_id),
            "text": text or f"message {message_id}",
            "sender_name": "Fixture Sender",
            "raw_data": {},
            **fields,
        },
        account_id=account_id,
    )


async def _seed_media(
    adapter,
    message_id: int,
    media_type: str | None,
    *,
    downloaded: bool,
    account_id: int = 1,
    suffix: str = "",
    **columns,
) -> None:
    media_id = f"{CHAT}_{message_id}_{media_type or 'none'}{suffix}"
    await adapter.insert_media(
        {"id": media_id, "message_id": message_id, "chat_id": CHAT, "type": media_type, "downloaded": downloaded},
        account_id=account_id,
    )
    if columns:
        async with adapter.db_manager.async_session_factory() as session:
            await session.execute(
                update(Media).where(Media.account_id == account_id, Media.id == media_id).values(**columns)
            )
            await session.commit()


async def _set_raw_data(adapter, message_id: int, raw: str | None) -> None:
    """Write ``raw_data`` as stored text, past the writer's own serialisation."""
    async with adapter.db_manager.async_session_factory() as session:
        await session.execute(
            update(Message)
            .where(Message.account_id == 1, Message.chat_id == CHAT, Message.id == message_id)
            .values(raw_data=raw)
        )
        await session.commit()


async def _rows(adapter, **filters) -> list[int]:
    page = await adapter.get_messages_paginated(
        CHAT, limit=500, account_id=1, pending_media_max_attempts=CAP, **filters, senders=SenderSource.ARCHIVE
    )
    return sorted(row["id"] for row in page)


async def _count(adapter, **filters) -> int:
    return await adapter.count_messages_for_search(CHAT, account_id=1, pending_media_max_attempts=CAP, **filters)


async def _seed_pending_cases(adapter) -> None:
    """One message per pending-media case; the comment says whether it is hidden."""
    await _seed_chat(adapter)
    await _seed_message(adapter, 1)  # no media: kept
    await _seed_message(adapter, 2)
    await _seed_media(adapter, 2, "photo", downloaded=True)  # downloaded: kept
    await _seed_message(adapter, 3)
    await _seed_media(adapter, 3, "photo", downloaded=False)  # actionable: hidden
    await _seed_message(adapter, 4)
    await _seed_media(adapter, 4, "video", downloaded=False, skip_reason="size")  # declined: kept
    await _seed_message(adapter, 5)
    await _seed_media(adapter, 5, "document", downloaded=False, download_attempts=CAP)  # at the cap: kept
    await _seed_message(adapter, 6)
    await _seed_media(adapter, 6, "document", downloaded=False, download_attempts=CAP - 1)  # under it: hidden
    await _seed_message(adapter, 7)
    await _seed_media(adapter, 7, "poll", downloaded=False)  # metadata-only: kept
    await _seed_message(adapter, 8)
    await _seed_media(adapter, 8, None, downloaded=False)  # no type, never retried: kept
    await _seed_message(adapter, 9)
    await _seed_media(adapter, 9, "photo", downloaded=True)
    await _seed_media(adapter, 9, "photo", downloaded=False, suffix="_import")  # one of two pending: hidden


PENDING_HIDDEN = [3, 6, 9]
PENDING_KEPT = [1, 2, 4, 5, 7, 8]

# raw_data as stored text -> whether the row is a service message.
SERVICE_CASES = {
    20: (None, False),
    21: ("{}", False),
    22: ("[]", False),
    23: ("{not json", False),
    24: ('{"action_type": null}', False),
    25: ('{"action_type": 5}', False),
    26: ('{"action_type": ""}', False),
    27: ('{"action_type": "chat_add_user"}', True),
    28: ('"chat_add_user"', False),
    29: ('{"service_type": "service", "action_type": "pin_message", "pinned_id": 3}', True),
    30: ('{"action_type": {"nested": "x"}}', False),
}
SERVICE_HIDDEN = sorted(mid for mid, (_, hidden) in SERVICE_CASES.items() if hidden)
SERVICE_KEPT = sorted(mid for mid, (_, hidden) in SERVICE_CASES.items() if not hidden)


async def _seed_service_cases(adapter) -> None:
    await _seed_chat(adapter)
    for message_id, (raw, _) in SERVICE_CASES.items():
        await _seed_message(adapter, message_id, f"service case {message_id}")
        await _set_raw_data(adapter, message_id, raw)


def _supports_service(adapter):
    return adapter._is_sqlite or adapter.db_manager.engine.dialect.server_version_info >= (16,)


def _service_kept(adapter):
    return SERVICE_KEPT if _supports_service(adapter) else sorted(SERVICE_CASES)


@contextmanager
def _server_version(adapter, version: tuple[int, ...]):
    """Make the PostgreSQL dialect report ``version``, to run the pre-16 branch on a newer server."""
    dialect = adapter.db_manager.engine.dialect
    saved = dialect.server_version_info
    dialect.server_version_info = version
    try:
        yield
    finally:
        dialect.server_version_info = saved


class TestFiltersAreOptIn:
    async def test_defaults_return_every_row(self, real_adapter):
        await _seed_pending_cases(real_adapter)
        for message_id, (raw, _) in SERVICE_CASES.items():
            await _seed_message(real_adapter, message_id)
            await _set_raw_data(real_adapter, message_id, raw)

        everything = sorted(PENDING_HIDDEN + PENDING_KEPT + list(SERVICE_CASES))
        assert await _rows(real_adapter) == everything
        assert await _count(real_adapter) == len(everything)


class TestHidePendingMedia:
    async def test_hides_only_actionable_pending_media(self, real_adapter):
        await _seed_pending_cases(real_adapter)

        assert await _rows(real_adapter, hide_pending_media=True) == PENDING_KEPT
        assert await _count(real_adapter, hide_pending_media=True) == len(PENDING_KEPT)

    async def test_without_a_cap_every_attempt_count_is_pending(self, real_adapter):
        await _seed_pending_cases(real_adapter)

        page = await real_adapter.get_messages_paginated(
            CHAT, limit=500, account_id=1, hide_pending_media=True, senders=SenderSource.ARCHIVE
        )
        assert sorted(row["id"] for row in page) == [1, 2, 4, 7, 8]

    async def test_another_accounts_pending_copy_hides_nothing_here(self, real_adapter):
        """The media row must sit on the message's own account."""
        await _seed_chat(real_adapter)
        await _seed_chat(real_adapter, account_id=2)
        await _seed_message(real_adapter, 10)
        await _seed_message(real_adapter, 10, account_id=2)
        await _seed_media(real_adapter, 10, "photo", downloaded=False, account_id=2)

        assert await _rows(real_adapter, hide_pending_media=True) == [10]
        other = await real_adapter.get_messages_paginated(
            CHAT,
            limit=50,
            account_id=2,
            hide_pending_media=True,
            pending_media_max_attempts=CAP,
            senders=SenderSource.ARCHIVE,
        )
        assert other == []


class TestHideService:
    async def test_hides_only_string_action_types_and_never_raises(self, real_adapter):
        await _seed_service_cases(real_adapter)

        assert await _rows(real_adapter, hide_service=True) == _service_kept(real_adapter)
        assert await _count(real_adapter, hide_service=True) == len(_service_kept(real_adapter))
        # The malformed row still reads through the page with the filter off.
        assert 23 in await _rows(real_adapter)

    async def test_postgresql_before_16_never_raises_either(self, real_adapter):
        """On old servers an unparseable row must never break or hide the page."""
        if real_adapter._is_sqlite:
            pytest.skip("PostgreSQL branch")
        await _seed_service_cases(real_adapter)

        with _server_version(real_adapter, (15, 6)):
            assert await _rows(real_adapter, hide_service=True) == sorted(SERVICE_CASES)
            assert await _count(real_adapter, hide_service=True) == len(SERVICE_CASES)


class TestFiltersTogether:
    async def test_both_filters_combine_with_search_and_topic(self, real_adapter):
        await _seed_pending_cases(real_adapter)
        for message_id, (raw, _) in SERVICE_CASES.items():
            await _seed_message(real_adapter, message_id, f"lantern {message_id}")
            await _set_raw_data(real_adapter, message_id, raw)
        await _seed_message(real_adapter, 40, "lantern in topic seven", reply_to_top_id=7)
        await _seed_message(real_adapter, 41, "lantern pending in topic seven", reply_to_top_id=7)
        await _seed_media(real_adapter, 41, "photo", downloaded=False)

        both = {"hide_pending_media": True, "hide_service": True}
        assert await _rows(real_adapter, **both) == sorted(PENDING_KEPT + _service_kept(real_adapter) + [40])
        cases = [
            both,
            {**both, "search": "lantern"},
            {**both, "search": "lantern", "topic_id": 7},
            {"hide_service": True, "search": "lantern"},
            {"hide_pending_media": True, "search": "lantern", "topic_id": 7},
            {**both, "search": ":"},
        ]
        for filters in cases:
            assert await _count(real_adapter, **filters) == len(await _rows(real_adapter, **filters)), filters
        assert await _rows(real_adapter, **both, search="lantern", topic_id=7) == [40]


class TestPaginationStaysAligned:
    async def _seed_mixed(self, adapter) -> list[int]:
        """30 messages: every third pending, every fifth a service row; the kept ids, newest first."""
        await _seed_chat(adapter)
        kept = []
        for message_id in range(1, 31):
            await _seed_message(adapter, message_id)
            pending = message_id % 3 == 0
            service = message_id % 5 == 0
            if pending:
                await _seed_media(adapter, message_id, "photo", downloaded=False)
            if service:
                await _set_raw_data(adapter, message_id, '{"action_type": "chat_edit_title"}')
            if message_id == 7:
                await _set_raw_data(adapter, message_id, "{broken")
            if not pending and not (service and _supports_service(adapter)):
                kept.append(message_id)
        return sorted(kept, reverse=True)

    async def test_date_cursor_pages_walk_exactly_the_counted_rows(self, real_adapter):
        kept = await self._seed_mixed(real_adapter)
        filters = {"hide_pending_media": True, "hide_service": True, "pending_media_max_attempts": CAP}

        walked: list[int] = []
        before_date = before_id = None
        while True:
            page = await real_adapter.get_messages_paginated(
                CHAT,
                limit=4,
                account_id=1,
                before_date=before_date,
                before_id=before_id,
                **filters,
                senders=SenderSource.ARCHIVE,
            )
            if not page:
                break
            walked.extend(row["id"] for row in page)
            before_date, before_id = page[-1]["date"], page[-1]["id"]
            if isinstance(before_date, str):
                before_date = datetime.fromisoformat(before_date)
        assert walked == kept
        assert await real_adapter.count_messages_for_search(CHAT, account_id=1, **filters) == len(kept)

    async def test_offset_and_poll_cursors_return_only_kept_rows(self, real_adapter):
        kept = await self._seed_mixed(real_adapter)
        filters = {"hide_pending_media": True, "hide_service": True, "pending_media_max_attempts": CAP}

        offset_walk: list[int] = []
        for offset in range(0, 40, 6):
            page = await real_adapter.get_messages_paginated(
                CHAT, limit=6, offset=offset, account_id=1, **filters, senders=SenderSource.ARCHIVE
            )
            offset_walk.extend(row["id"] for row in page)
        assert offset_walk == kept

        newer = await real_adapter.get_messages_paginated(
            CHAT, limit=50, after_id=20, account_id=1, **filters, senders=SenderSource.ARCHIVE
        )
        assert [row["id"] for row in newer] == [mid for mid in kept if mid > 20]
        older = await real_adapter.get_messages_paginated(
            CHAT, limit=50, before_id=10, account_id=1, **filters, senders=SenderSource.ARCHIVE
        )
        assert [row["id"] for row in older] == [mid for mid in kept if mid < 10]


class TestPendingMediaNoticeLookup:
    async def test_false_until_an_actionable_row_exists(self, real_adapter):
        await _seed_chat(real_adapter)
        for message_id, media_type, columns in [
            (1, "photo", {"downloaded": 1}),
            (2, "video", {"skip_reason": "type"}),
            (3, "document", {"download_attempts": CAP}),
            (4, "poll", {}),
            (5, None, {}),
        ]:
            await _seed_message(real_adapter, message_id)
            downloaded = bool(columns.pop("downloaded", 0))
            await _seed_media(real_adapter, message_id, media_type, downloaded=downloaded, **columns)

        assert await real_adapter.chat_has_actionable_pending_media(CHAT, account_id=1, max_attempts=CAP) is False

        await _seed_message(real_adapter, 6)
        await _seed_media(real_adapter, 6, "photo", downloaded=False, download_attempts=CAP - 1)
        assert await real_adapter.chat_has_actionable_pending_media(CHAT, account_id=1, max_attempts=CAP) is True
        assert await real_adapter.chat_has_actionable_pending_media(CHAT, account_id=1, max_attempts=CAP - 1) is False

    async def test_scoped_to_the_account(self, real_adapter):
        await _seed_chat(real_adapter)
        await _seed_chat(real_adapter, account_id=2)
        await _seed_message(real_adapter, 1)
        await _seed_message(real_adapter, 1, account_id=2)
        await _seed_media(real_adapter, 1, "photo", downloaded=False, account_id=2)

        assert await real_adapter.chat_has_actionable_pending_media(CHAT, account_id=1, max_attempts=CAP) is False
        assert await real_adapter.chat_has_actionable_pending_media(CHAT, account_id=2, max_attempts=CAP) is True


async def test_this_chat_tag_filters_narrow_hits_and_counts_only_in_that_chat(real_adapter):
    await _seed_chat(real_adapter)
    for mid in range(1, 5):
        await _seed_message(real_adapter, mid, f"#orchard item {mid}")
    await _seed_media(real_adapter, 3, "photo", downloaded=False)
    await _set_raw_data(real_adapter, 4, '{"action_type":"joined"}')
    flags = dict(scope=ChatScope(ids=None, accounts=None, refs=None), hide_pending_media=True, hide_service=True)
    query = real_adapter.search_messages_by_tag
    assert (await query("#orchard", **flags))["total"] == 4
    expected = [2, 1] if _supports_service(real_adapter) else [4, 2, 1]
    for offset, mid in enumerate(expected):
        result = await query("#orchard", chat_id=CHAT, account_id=1, offset=offset, limit=1, **flags)
        assert result["total"] == (None if offset else len(expected))
        assert [hit["id"] for hit in result["results"]] == [mid]
