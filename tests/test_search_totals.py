"""Search totals on real engines: the count describes the rows it counts.

The viewer shows "N of M" for the chat search, the tag view and the sidebar's
Messages list. M comes from a count the server makes beside the page. These
tests hold the count to the rows: the same filters, the same query, the same
cap, and no count on pages the viewer never reads it from.
"""

from contextlib import contextmanager
from datetime import datetime, timedelta

from sqlalchemy import event

from telegram_archive.db.adapter import ChatScope, SenderSource

BASE = datetime(2026, 1, 1, 12, 0, 0)
UNRESTRICTED = ChatScope(ids=None, accounts=None, refs=None)
CHAT = 930001


async def _seed_chat(adapter, chat_id: int = CHAT) -> None:
    await adapter.upsert_chat({"id": chat_id, "type": "group", "title": f"fixture chat {chat_id}"}, account_id=1)


async def _seed_message(adapter, message_id: int, text: str, *, chat_id: int = CHAT, **fields) -> None:
    await adapter.insert_message(
        {
            "id": message_id,
            "chat_id": chat_id,
            "sender_id": 4242,
            "date": BASE + timedelta(minutes=message_id),
            "text": text,
            "sender_name": "Fixture Sender",
            "raw_data": {},
            **fields,
        },
        account_id=1,
    )


@contextmanager
def _tag_scans(adapter):
    """Collect the tag scan's prefilter SELECTs (the ILIKE chunks), one entry each."""
    scans: list[str] = []

    def capture(conn, cursor, statement, parameters, context, executemany):
        if statement.lstrip().upper().startswith("SELECT") and "LIKE" in statement.upper():
            scans.append(statement)

    engine = adapter.db_manager.engine.sync_engine
    event.listen(engine, "before_cursor_execute", capture)
    try:
        yield scans
    finally:
        event.remove(engine, "before_cursor_execute", capture)


async def _rows(adapter, **filters) -> list[int]:
    page = await adapter.get_messages_paginated(CHAT, limit=500, account_id=1, **filters, senders=SenderSource.ARCHIVE)
    return sorted(row["id"] for row in page)


class TestChatSearchCount:
    async def test_count_equals_the_rows_for_every_filter(self, real_adapter):
        """Topic, deleted, edited, text-only and the ILIKE fallback: one WHERE clause for both."""
        await _seed_chat(real_adapter)
        await _seed_message(real_adapter, 1, "ember lantern on the ridge")
        await _seed_message(real_adapter, 2, "ember lantern in topic seven", reply_to_top_id=7)
        await _seed_message(real_adapter, 3, "ember lantern, deleted later", is_deleted=1)
        await _seed_message(real_adapter, 4, "ember lantern, edited once", edit_date=BASE + timedelta(days=1))
        await _seed_message(real_adapter, 5, "no match here")
        await _seed_message(real_adapter, 6, "ratio 3:4 on the map")

        cases = [
            {"search": "lantern"},
            {"search": "lantern", "topic_id": 7},
            {"search": "lantern", "topic_id": 1},
            {"search": "lantern", "deleted_only": True},
            {"search": "lantern", "edited_only": True},
            {"search": "lantern", "with_transcripts": False},
            {"deleted_only": True},
            {"edited_only": True},
            # Punctuation only: no full-text word, so both take the ILIKE fallback.
            {"search": ":"},
        ]
        for filters in cases:
            count = await real_adapter.count_messages_for_search(CHAT, account_id=1, **filters)
            rows = await _rows(real_adapter, **filters)
            assert count == len(rows), filters
        assert await _rows(real_adapter, search="lantern", topic_id=7) == [2]
        assert await _rows(real_adapter, search=":") == [6]

    async def test_padding_is_not_part_of_the_query(self, real_adapter):
        """' : ' finds what ':' finds, in the rows and in the count, on the ILIKE fallback too."""
        await _seed_chat(real_adapter)
        await _seed_message(real_adapter, 1, "ratio 3:4 on the map")
        await _seed_message(real_adapter, 2, "left : right")

        assert await _rows(real_adapter, search=" : ") == await _rows(real_adapter, search=":") == [1, 2]
        assert await real_adapter.count_messages_for_search(CHAT, account_id=1, search=" : ") == 2


class TestTagSearchTotal:
    async def test_exact_total_with_a_page_smaller_than_the_matches(self, real_adapter):
        await _seed_chat(real_adapter)
        for message_id in range(1, 4):
            await _seed_message(real_adapter, message_id, f"note {message_id} #fixture")
        await _seed_message(real_adapter, 4, "not #fixtures")

        payload = await real_adapter.search_messages_by_tag(
            "#fixture", scope=UNRESTRICTED, chat_id=CHAT, account_id=1, limit=1
        )
        assert [row["id"] for row in payload["results"]] == [3]
        assert payload["has_more"] is True
        assert payload["total"] == 3
        assert payload["total_capped"] is False

    async def test_a_short_last_chunk_cut_at_the_cap_is_not_the_end(self, real_adapter):
        """110 matches, cap 100: the scan stops at the cap, so the total is 100 and capped, not the end."""
        await _seed_chat(real_adapter)
        for message_id in range(1, 111):
            await _seed_message(real_adapter, message_id, f"log {message_id} #fixture")

        payload = await real_adapter.search_messages_by_tag(
            "#fixture", scope=UNRESTRICTED, chat_id=CHAT, account_id=1, limit=20, scan_cap=100
        )
        assert payload["total"] == 100
        assert payload["total_capped"] is True
        assert payload["has_more"] is True

    async def test_a_first_page_cut_at_the_cap_is_not_truncated_while_pages_remain(self, real_adapter):
        """``truncated`` means the next page is out of reach, not that the count stopped early."""
        await _seed_chat(real_adapter)
        for message_id in range(1, 151):
            # Every fifth row passes the ILIKE prefilter but not the token check.
            tag = "#fixtures" if message_id % 5 == 0 else "#fixture"
            await _seed_message(real_adapter, message_id, f"log {message_id} {tag}")

        first = await real_adapter.search_messages_by_tag(
            "#fixture", scope=UNRESTRICTED, chat_id=CHAT, account_id=1, limit=20, scan_cap=100
        )
        # The scan stops at the cap of 100 rows: 80 matches, more unread.
        assert (first["total"], first["total_capped"]) == (80, True)
        assert first["has_more"] is True
        assert first["truncated"] is False

        # The last reachable page is the one that says the scan was cut short.
        last = await real_adapter.search_messages_by_tag(
            "#fixture", scope=UNRESTRICTED, chat_id=CHAT, account_id=1, limit=20, offset=60, scan_cap=100
        )
        assert len(last["results"]) == 20
        assert last["has_more"] is False
        assert last["truncated"] is True

    async def test_the_total_does_not_depend_on_the_page_size(self, real_adapter):
        """The scan reads at most ``scan_cap`` rows, whatever chunk the page size gives it."""
        await _seed_chat(real_adapter)
        for message_id in range(1, 151):
            # Every fifth row passes the ILIKE prefilter but not the token check.
            tag = "#fixtures" if message_id % 5 == 0 else "#fixture"
            await _seed_message(real_adapter, message_id, f"log {message_id} {tag}")

        totals = set()
        for limit in (20, 33):  # chunks of 60 and of 99 rows
            payload = await real_adapter.search_messages_by_tag(
                "#fixture", scope=UNRESTRICTED, chat_id=CHAT, account_id=1, limit=limit, scan_cap=100
            )
            totals.add((payload["total"], payload["total_capped"]))
        assert totals == {(80, True)}

    async def test_later_pages_neither_count_nor_scan_to_the_cap(self, real_adapter):
        """Offset paging re-scans from the top; only the first page pays for the total."""
        await _seed_chat(real_adapter)
        for message_id in range(1, 201):
            await _seed_message(real_adapter, message_id, f"log {message_id} #fixture")

        with _tag_scans(real_adapter) as first_scans:
            first = await real_adapter.search_messages_by_tag(
                "#fixture", scope=UNRESTRICTED, chat_id=CHAT, account_id=1, limit=20
            )
        assert (first["total"], first["total_capped"]) == (200, False)
        # Control: the first page reads the whole table, 60 rows a chunk.
        assert len(first_scans) == 4

        with _tag_scans(real_adapter) as later_scans:
            later = await real_adapter.search_messages_by_tag(
                "#fixture", scope=UNRESTRICTED, chat_id=CHAT, account_id=1, limit=20, offset=20
            )
        # Rows 1-41 prove the page and has_more; they sit in the first chunk.
        assert len(later_scans) == 1, later_scans
        assert [row["id"] for row in later["results"]] == list(range(180, 160, -1))
        assert later["has_more"] is True
        assert later["truncated"] is False
        assert later["total"] is None
        assert later["total_capped"] is None


class TestGlobalSearchTotal:
    async def test_exact_total_with_a_page_smaller_than_the_matches(self, real_adapter):
        await _seed_chat(real_adapter)
        for message_id in range(1, 4):
            await _seed_message(real_adapter, message_id, f"summit lantern {message_id}")

        payload = await real_adapter.search_messages_global("lantern", scope=UNRESTRICTED, limit=1)
        assert len(payload["results"]) == 1
        assert payload["has_more"] is True
        assert payload["total"] == 3
        assert payload["total_capped"] is False

    async def test_later_pages_skip_the_count_on_sqlite(self, real_adapter, monkeypatch):
        """SQLite has one plan, so a later page has no reason to count up to 10,000 hits."""
        await _seed_chat(real_adapter)
        for message_id in range(1, 4):
            await _seed_message(real_adapter, message_id, f"summit lantern {message_id}")

        counted = []
        original = real_adapter._global_search_hit_count

        async def spy(*args, **kwargs):
            counted.append(True)
            return await original(*args, **kwargs)

        monkeypatch.setattr(real_adapter, "_global_search_hit_count", spy)
        later = await real_adapter.search_messages_global("lantern", scope=UNRESTRICTED, limit=1, offset=1)
        assert len(later["results"]) == 1
        assert later["total"] is None
        assert later["total_capped"] is None
        if real_adapter._is_sqlite:
            assert counted == []
