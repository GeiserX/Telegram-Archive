"""Every observed state of a message's reactions is kept in ``reaction_history``.

``reconcile_reactions`` keeps one ``reactions`` row per emoji with the current
count. Before 037 a count that dropped without reaching zero overwrote the
earlier count, and an emoji that came back cleared its tombstone. Now each
reconcile that moves an emoji's count adds a history row (count, the count
before it, when, and which path saw it), and nothing in the history is ever
updated or removed by a reconcile.

These run on a real engine, SQLite and PostgreSQL (``real_adapter``), through
the same writer the backup and the listener use.
"""

import json
from datetime import datetime, timedelta
from unittest.mock import patch

import pytest
from sqlalchemy import select

from telegram_archive.db.adapter import SenderSource
from telegram_archive.db.models import Account, Reaction, ReactionHistory
from telegram_archive.export_backup import BackupExporter

CHAT_ID = -100910
BASE_DATE = datetime(2026, 9, 1, 12, 0, 0)


async def _seed(adapter, *accounts: int, messages: tuple[int, ...] = (1, 2)) -> None:
    async with adapter.db_manager.async_session_factory() as session:
        for account_id in accounts:
            await session.merge(Account(id=account_id, label=f"Account {account_id}"))
        await session.commit()
    for account_id in accounts:
        await adapter.upsert_chat({"id": CHAT_ID, "type": "supergroup", "title": "fixture"}, account_id=account_id)
        for message_id in messages:
            await adapter.insert_message(
                {
                    "id": message_id,
                    "chat_id": CHAT_ID,
                    "sender_id": 4242,
                    "date": BASE_DATE + timedelta(minutes=message_id),
                    "text": f"message {message_id}",
                    "raw_data": {},
                },
                account_id=account_id,
            )


_CLOCK = {"minute": 0}


@pytest.fixture
def clock():
    """Each reconcile sees the next minute, so the order of states is plain."""
    _CLOCK["minute"] = 0
    yield


def _at(minute: int) -> datetime:
    return BASE_DATE + timedelta(hours=1, minutes=minute)


async def _history(adapter, message_id: int = 1, account_id: int = 1) -> list[tuple]:
    async with adapter.db_manager.async_session_factory() as session:
        rows = (
            await session.execute(
                select(ReactionHistory)
                .where(
                    ReactionHistory.account_id == account_id,
                    ReactionHistory.chat_id == CHAT_ID,
                    ReactionHistory.message_id == message_id,
                )
                .order_by(ReactionHistory.observed_at, ReactionHistory.id)
            )
        ).scalars()
        return [(r.emoji, r.count, r.previous_count, r.observed_at, r.source) for r in rows]


async def _reconcile(adapter, observed: list[tuple[str, int]], message_id: int = 1, account_id: int = 1, **kwargs):
    _CLOCK["minute"] += 1
    with patch("telegram_archive.db.adapter.utcnow_naive", return_value=_at(_CLOCK["minute"])):
        return await adapter.reconcile_reactions(
            message_id,
            CHAT_ID,
            [{"emoji": emoji, "count": n} for emoji, n in observed],
            account_id=account_id,
            **kwargs,
        )


class TestTheHistoryKeepsEveryState:
    async def test_debounced_receipt_never_advances_to_flush_time(self, real_adapter):
        await _seed(real_adapter, 1)
        key = f"reaction_observed_us:1:{CHAT_ID}:1"

        async def flush(minute, count):
            return await real_adapter.reconcile_reactions(
                1, CHAT_ID, [{"emoji": "👍", "count": count}], account_id=1, source="listener", observed_at=_at(minute)
            )

        with patch("telegram_archive.db.adapter.utcnow_naive", return_value=_at(9)):
            assert await flush(1, 3) == "reconciled"
            assert await flush(2, 3) == "noop"
            micros = (_at(2) - datetime(1970, 1, 1)) // timedelta(microseconds=1)
            assert await real_adapter.get_metadata(key) == str(micros)
            assert await flush(1, 1) == "noop"
            assert await flush(3, 2) == "reconciled"
            assert await flush(2, 3) == "noop"
        assert await real_adapter.get_metadata(key) is None
        assert [(row[1], row[3]) for row in await _history(real_adapter)] == [(3, _at(1)), (2, _at(3))]

    async def test_backup_receipt_written_late_yields_to_a_newer_listener_receipt(self, real_adapter):
        """The backup receives 3 at minute 1 and persists after the media of
        its batch, at minute 9. The listener received 2 at minute 2. Either
        write order ends at 2, and history keeps 3 as the earlier state."""
        await _seed(real_adapter, 1, messages=(1, 2))

        async def write(message_id, minute, count, source):
            return await real_adapter.reconcile_reactions(
                message_id,
                CHAT_ID,
                [{"emoji": "👍", "count": count}],
                account_id=1,
                source=source,
                observed_at=_at(minute),
            )

        with patch("telegram_archive.db.adapter.utcnow_naive", return_value=_at(9)):
            # Backup first: the later listener flush still applies.
            assert await write(1, 1, 3, "backup") == "reconciled"
            assert await write(1, 2, 2, "listener") == "reconciled"
            # Listener first: the late backup write is older and is ignored.
            assert await write(2, 2, 2, "listener") == "reconciled"
            assert await write(2, 1, 3, "backup") == "noop"
            # A listener receipt older than the backup's is still rejected.
            assert await write(1, 0, 5, "listener") == "noop"

        for message_id in (1, 2):
            assert await real_adapter.get_reactions(message_id, CHAT_ID, account_id=1) == [
                {"emoji": "👍", "user_id": None, "count": 2}
            ]
        assert [(r[1], r[3], r[4]) for r in await _history(real_adapter, 1)] == [
            (3, _at(1), "backup"),
            (2, _at(2), "listener"),
        ]
        assert [(r[1], r[3], r[4]) for r in await _history(real_adapter, 2)] == [(2, _at(2), "listener")]

    async def test_unchanged_backup_receipt_orders_later_flushes_without_stamping_empty_messages(self, real_adapter):
        await _seed(real_adapter, 1, messages=(1, 2))
        key = f"reaction_observed_us:1:{CHAT_ID}:1"

        async def write(message_id, minute, observed, source):
            return await real_adapter.reconcile_reactions(
                message_id, CHAT_ID, observed, account_id=1, source=source, observed_at=_at(minute)
            )

        with patch("telegram_archive.db.adapter.utcnow_naive", return_value=_at(9)):
            assert await write(1, 1, [{"emoji": "👍", "count": 3}], "backup") == "reconciled"
            assert await real_adapter.get_metadata(key) is None
            # The same count seen again changes nothing but is newer evidence.
            assert await write(1, 4, [{"emoji": "👍", "count": 3}], "backup") == "noop"
            micros = (_at(4) - datetime(1970, 1, 1)) // timedelta(microseconds=1)
            assert await real_adapter.get_metadata(key) == str(micros)
            assert await write(1, 3, [{"emoji": "👍", "count": 1}], "listener") == "noop"
            # An empty snapshot of a message without reactions adds no key.
            assert await write(2, 4, [], "backup") == "noop"
            assert await real_adapter.get_metadata(f"reaction_observed_us:1:{CHAT_ID}:2") is None
            # A newer change supersedes the stamp with a history row.
            assert await write(1, 5, [{"emoji": "👍", "count": 1}], "listener") == "reconciled"
        assert await real_adapter.get_metadata(key) is None
        assert [(r[1], r[3]) for r in await _history(real_adapter, 1)] == [(3, _at(1)), (1, _at(5))]

    async def test_listener_confirmation_orders_native_pages_without_inventing_history(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        key = f"reaction_observed_us:1:{CHAT_ID}:1"
        snapshot = [("👍", 3)]
        await _reconcile(real_adapter, snapshot, source="listener")
        assert await real_adapter.get_metadata(key) is None
        assert await _reconcile(real_adapter, snapshot, source="listener") == "noop"
        micros = (_at(2) - datetime(1970, 1, 1)) // timedelta(microseconds=1)
        assert await real_adapter.get_metadata(key) == str(micros)
        assert len(await _history(real_adapter)) == 1
        # Preserve a more precise confirmation written by the native listener.
        later = (_at(3) - datetime(1970, 1, 1)) // timedelta(microseconds=1)
        await real_adapter.set_metadata(key, f"{later}.900")
        assert await _reconcile(real_adapter, snapshot, source="listener") == "noop"
        assert await real_adapter.get_metadata(key) == f"{later}.900"
        with patch("telegram_archive.db.adapter.utcnow_naive", return_value=_at(3)):
            assert await real_adapter.reconcile_reactions(1, CHAT_ID, [], account_id=1, source="listener") == "noop"
        assert len(await _history(real_adapter)) == 1
        await _reconcile(real_adapter, [], source="listener")
        assert await real_adapter.get_metadata(key) is None
        assert len(await _history(real_adapter)) == 2

    async def test_a_count_that_drops_without_reaching_zero_keeps_the_earlier_count(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await _reconcile(real_adapter, [("❤️", 7)], source="backup")
        await _reconcile(real_adapter, [("❤️", 5)], source="listener")

        assert await _history(real_adapter) == [
            ("❤️", 7, None, _at(1), "backup"),
            ("❤️", 5, 7, _at(2), "listener"),
        ]

    async def test_an_emoji_that_comes_back_keeps_its_removal(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await _reconcile(real_adapter, [("😮", 1)], source="listener")
        await _reconcile(real_adapter, [], source="listener")
        await _reconcile(real_adapter, [("😮", 1)], source="listener")

        assert [(e, n, p, t) for e, n, p, t, _s in await _history(real_adapter)] == [
            ("😮", 1, None, _at(1)),
            ("😮", 0, 1, _at(2)),
            ("😮", 1, 0, _at(3)),
        ]

    async def test_an_unchanged_snapshot_adds_nothing(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        assert await _reconcile(real_adapter, [("👍", 2), ("🔥", 1)]) == "reconciled"
        assert await _reconcile(real_adapter, [("🔥", 1), ("👍", 2)]) == "noop"
        await _reconcile(real_adapter, [])
        assert await _reconcile(real_adapter, []) == "noop"

        assert [(e, n) for e, n, *_ in await _history(real_adapter)] == [("👍", 2), ("🔥", 1), ("👍", 0), ("🔥", 0)]

    async def test_only_the_emoji_that_moved_gets_a_row(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await _reconcile(real_adapter, [("👍", 2), ("🔥", 1)])
        await _reconcile(real_adapter, [("👍", 3), ("🔥", 1)])

        assert [(e, n, p) for e, n, p, *_ in await _history(real_adapter)] == [
            ("👍", 2, None),
            ("🔥", 1, None),
            ("👍", 3, 2),
        ]

    async def test_a_reconcile_never_changes_or_removes_a_kept_row(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        snapshots = [[("👍", 1)], [("👍", 4)], [("👍", 2)], [], [("👍", 2)], [("👍", 9), ("🎉", 1)], []]
        seen: list[tuple] = []
        for snapshot in snapshots:
            await _reconcile(real_adapter, snapshot)
            now = await _history(real_adapter)
            assert now[: len(seen)] == seen
            seen = now
        assert len(seen) == 9

    async def test_each_account_keeps_its_own_history(self, real_adapter, clock):
        await _seed(real_adapter, 1, 2)
        await _reconcile(real_adapter, [("👍", 3)], account_id=1)
        await _reconcile(real_adapter, [("👍", 1)], account_id=2)
        await _reconcile(real_adapter, [("👍", 2)], account_id=1)

        assert [(e, n, p) for e, n, p, *_ in await _history(real_adapter, account_id=1)] == [
            ("👍", 3, None),
            ("👍", 2, 3),
        ]
        assert [(e, n, p) for e, n, p, *_ in await _history(real_adapter, account_id=2)] == [("👍", 1, None)]

    async def test_a_message_the_archive_does_not_hold_writes_no_history(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        assert await _reconcile(real_adapter, [("👍", 1)], message_id=99) == "no_message"
        assert await _history(real_adapter, message_id=99) == []


class TestTheBaseline:
    """A ``reactions`` row with no history (written before 037, or by a path
    that wrote the row directly) gets the baseline it stands for before the
    first change, so the earlier count is kept too."""

    async def _add_rows(self, adapter, rows: list[tuple[str, int | None, datetime | None]]) -> None:
        async with adapter.db_manager.async_session_factory() as session:
            for emoji, n, removed_at in rows:
                session.add(
                    Reaction(
                        account_id=1,
                        message_id=1,
                        chat_id=CHAT_ID,
                        emoji=emoji,
                        user_id=None,
                        count=n,
                        created_at=BASE_DATE,
                        removed_at=removed_at,
                    )
                )
            await session.commit()

    async def test_a_live_row_is_kept_before_its_count_drops(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await self._add_rows(real_adapter, [("❤️", 7, None)])
        await _reconcile(real_adapter, [("❤️", 5)], source="listener")

        assert await _history(real_adapter) == [
            ("❤️", 7, None, BASE_DATE, "baseline"),
            ("❤️", 5, 7, _at(1), "listener"),
        ]

    async def test_a_tombstone_is_kept_before_the_emoji_comes_back(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        gone = BASE_DATE + timedelta(minutes=30)
        await self._add_rows(real_adapter, [("😮", 2, gone)])
        await _reconcile(real_adapter, [("😮", 1)], source="backup")

        assert await _history(real_adapter) == [
            ("😮", 2, None, BASE_DATE, "baseline"),
            ("😮", 0, 2, gone, "baseline"),
            ("😮", 1, 0, _at(1), "backup"),
        ]

    async def test_an_unchanged_row_gets_its_baseline_once(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await self._add_rows(real_adapter, [("👍", 3, None)])
        assert await _reconcile(real_adapter, [("👍", 3)]) == "noop"
        assert await _reconcile(real_adapter, [("👍", 3)]) == "noop"

        assert await _history(real_adapter) == [("👍", 3, None, BASE_DATE, "baseline")]

    async def test_legacy_live_rows_of_one_emoji_add_up(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await self._add_rows(real_adapter, [("👍", 1, None), ("👍", 2, None), ("👍", 4, BASE_DATE)])
        await _reconcile(real_adapter, [("👍", 1)])

        assert [(e, n, p) for e, n, p, *_ in await _history(real_adapter)] == [("👍", 3, None), ("👍", 1, 3)]

    async def test_legacy_tombstones_add_up_and_a_zero_count_reads_as_one(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await self._add_rows(real_adapter, [("👍", 0, BASE_DATE), ("👍", 2, BASE_DATE + timedelta(minutes=5))])
        await _reconcile(real_adapter, [("👍", 1)])

        assert [(e, n, p) for e, n, p, *_ in await _history(real_adapter)] == [
            ("👍", 3, None),
            ("👍", 0, 3),
            ("👍", 1, 0),
        ]


class TestRemovalsTheOperatorAskedFor:
    """Hard deletion and an excluded chat remove a message's reactions; its
    history goes with them, on SQLite too, where foreign keys do not cascade."""

    async def test_deleting_a_message_removes_its_history(self, real_adapter, clock):
        await _seed(real_adapter, 1)
        await _reconcile(real_adapter, [("👍", 2)], message_id=1)
        await _reconcile(real_adapter, [("👍", 2)], message_id=2)
        removed = f"reaction_observed_us:1:{CHAT_ID}:1"
        retained = [
            f"reaction_observed_us:1:{CHAT_ID}:10",
            f"reaction_observed_us:2:{CHAT_ID}:1",
            f"reaction_observed_us:1:{CHAT_ID}0:1",
        ]
        for key in [removed, *retained]:
            await real_adapter.set_metadata(key, "stamp")
        await real_adapter.delete_message(CHAT_ID, 1, account_id=1)
        assert await real_adapter.get_metadata(removed) is None
        for key in retained:
            assert await real_adapter.get_metadata(key) == "stamp"

        # The same operation also removes a stale marker after an interrupted import.
        await real_adapter.set_metadata(removed, "orphan")
        assert await real_adapter.delete_message(CHAT_ID, 1, account_id=1) is None
        assert await real_adapter.get_metadata(removed) is None

        assert await _history(real_adapter, message_id=1) == []
        assert [(e, n) for e, n, *_ in await _history(real_adapter, message_id=2)] == [("👍", 2)]

    async def test_deleting_a_chat_removes_its_history_and_leaves_other_accounts(self, real_adapter, clock):
        await _seed(real_adapter, 1, 2)
        await _reconcile(real_adapter, [("👍", 2)], account_id=1)
        await _reconcile(real_adapter, [("👍", 5)], account_id=2)
        removed = f"reaction_observed_us:1:{CHAT_ID}:1"
        retained = [
            f"reaction_observed_us:2:{CHAT_ID}:1",
            f"reaction_observed_us:1:{CHAT_ID}0:1",
            f"reactionXobservedYus:1:{CHAT_ID}:1",
        ]
        for key in [removed, *retained]:
            await real_adapter.set_metadata(key, "stamp")
        largest = f"reaction_observed_us:1:{CHAT_ID}:9223372036854775807"
        await real_adapter.set_metadata(largest, "stamp")
        await real_adapter.delete_chat_and_related_data(CHAT_ID, account_id=1)
        assert await real_adapter.get_metadata(largest) is None
        assert await real_adapter.get_metadata(removed) is None
        for key in retained:
            assert await real_adapter.get_metadata(key) == "stamp"

        assert await _history(real_adapter, account_id=1) == []
        assert [(e, n) for e, n, *_ in await _history(real_adapter, account_id=2)] == [("👍", 5)]


class TestBothExportsCarryTheHistory:
    """Each exported message carries ``reaction_history``: every kept state of
    its reactions, oldest first, whatever the date of the state."""

    async def _seed_history(self, adapter) -> None:
        await _seed(adapter, 1, 2)
        await _reconcile(adapter, [("❤️", 7)], source="backup")
        await _reconcile(adapter, [("❤️", 5)], source="listener")
        await _reconcile(adapter, [("🎉", 9)], account_id=2)

    async def test_the_viewer_export_lists_each_state_in_iso_8601(self, real_adapter, clock):
        await self._seed_history(real_adapter)
        exported = {
            m["id"]: m
            async for m in real_adapter.get_messages_for_export(CHAT_ID, account_id=1, senders=SenderSource.ARCHIVE)
        }

        assert exported[1]["reaction_history"] == [
            {"emoji": "❤️", "count": 7, "previous_count": None, "observed_at": _at(1).isoformat(), "source": "backup"},
            {"emoji": "❤️", "count": 5, "previous_count": 7, "observed_at": _at(2).isoformat(), "source": "listener"},
        ]
        assert exported[2]["reaction_history"] == []

    async def test_the_viewer_export_keeps_a_messages_states_dated_after_the_window(self, real_adapter, clock):
        await self._seed_history(real_adapter)
        window = {"from_date": BASE_DATE, "to_date": BASE_DATE + timedelta(minutes=1, seconds=30)}
        exported = [
            m
            async for m in real_adapter.get_messages_for_export(
                CHAT_ID, account_id=1, **window, senders=SenderSource.ARCHIVE
            )
        ]
        assert [(m["id"], [h["count"] for h in m["reaction_history"]]) for m in exported] == [(1, [7, 5])]

    async def test_a_message_with_two_media_is_listed_once_with_its_history(self, real_adapter, clock):
        await self._seed_history(real_adapter)
        for media_id in ("fixture-a", "fixture-b"):
            await real_adapter.insert_media(
                {"id": media_id, "message_id": 1, "chat_id": CHAT_ID, "type": "photo"}, account_id=1
            )
        exported = [
            m async for m in real_adapter.get_messages_for_export(CHAT_ID, account_id=1, senders=SenderSource.ARCHIVE)
        ]
        assert [(m["id"], len(m["media"]), [h["count"] for h in m["reaction_history"]]) for m in exported] == [
            (1, 2, [7, 5]),
            (2, 0, []),
        ]

    async def test_an_unscoped_export_gives_each_account_its_own_history(self, real_adapter, clock):
        await self._seed_history(real_adapter)
        exported = [m async for m in real_adapter.get_messages_for_export(CHAT_ID, senders=SenderSource.ARCHIVE)]
        histories = {
            (m["id"], tuple(h["emoji"] for h in m["reaction_history"])) for m in exported if m["reaction_history"]
        }
        assert histories == {(1, ("❤️", "❤️")), (1, ("🎉",))}

    async def test_states_out_of_step_with_the_messages_fail_the_export(self, real_adapter, clock):
        await self._seed_history(real_adapter)
        await _reconcile(real_adapter, [("👍", 1)], message_id=2)
        original = real_adapter._reaction_history_of_messages_query

        def newest_message_first(conditions):
            return original(conditions).order_by(None).order_by(ReactionHistory.message_id.desc())

        with (
            patch.object(real_adapter, "_reaction_history_of_messages_query", newest_message_first),
            pytest.raises(RuntimeError, match="out of step"),
        ):
            _ = [
                m
                async for m in real_adapter.get_messages_for_export(CHAT_ID, account_id=1, senders=SenderSource.ARCHIVE)
            ]

    async def test_the_command_export_lists_each_state_on_its_message(self, real_adapter, clock, tmp_path):
        await self._seed_history(real_adapter)
        output = tmp_path / "export.json"
        await BackupExporter(real_adapter).export_to_json(str(output), chat_id=CHAT_ID)
        data = json.loads(output.read_text(encoding="utf-8"))
        by_key = {(m["account_id"], m["id"]): m for m in data["messages"]}

        assert [
            (h["emoji"], h["count"], h["previous_count"], h["source"]) for h in by_key[(1, 1)]["reaction_history"]
        ] == [
            ("❤️", 7, None, "backup"),
            ("❤️", 5, 7, "listener"),
        ]
        # Dates are written like every other date of that file.
        assert by_key[(1, 1)]["reaction_history"][0]["observed_at"] == str(_at(1))
        assert [h["emoji"] for h in by_key[(2, 1)]["reaction_history"]] == ["🎉"]
        assert by_key[(1, 2)]["reaction_history"] == []
