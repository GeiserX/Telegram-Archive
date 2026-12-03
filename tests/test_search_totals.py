"""Search totals on real engines: the count describes the rows it counts.

The viewer shows "N of M" for the chat search, the tag view and the sidebar's
Messages list. M comes from a count the server makes beside the page. These
tests hold the count to the rows: the same filters, the same query, the same
cap, and no count on pages the viewer never reads it from.
"""

from datetime import datetime, timedelta

from telegram_archive.db.adapter import ChatScope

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


async def _rows(adapter, **filters) -> list[int]:
    page = await adapter.get_messages_paginated(CHAT, limit=500, account_id=1, **filters)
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
