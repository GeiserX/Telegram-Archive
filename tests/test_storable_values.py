"""Values PostgreSQL refuses never stop a chat, on every path that writes messages.

One message of five carries the value. The archive must end with the other four
exactly as without it, the position must move, and a second run must add nothing.
Everything runs the real backup, listener and importer against real engines; only
the Telegram client is a stand-in. Every name, number and byte below is fake.
"""

import asyncio
import json
import logging
import sqlite3
from datetime import UTC, datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

import pytest
import sqlalchemy as sa
from sqlalchemy import BigInteger, Integer, String, Text
from sqlalchemy.exc import DBAPIError, IntegrityError, OperationalError
from telethon import events, types, utils

from telegram_archive import merge
from telegram_archive.config import Config
from telegram_archive.db import cleaning, fts
from telegram_archive.db.adapter import DatabaseAdapter
from telegram_archive.db.base import DatabaseManager
from telegram_archive.db.cleaning import SEARCHABLE_TEXT_LENGTH, clean_json, clean_json_text, clean_values
from telegram_archive.db.migrate import migrate_sqlite_to_postgres, verify_migration
from telegram_archive.db.models import Base
from telegram_archive.listener import TelegramListener
from telegram_archive.telegram_backup import TelegramBackup
from telegram_archive.telegram_import import TelegramImporter
from tests.test_merge_command import open_adapter, sqlite_url, upgrade_to_head

ZERO = "a\x00b"
LONG = "x" * 300
BASE = datetime(2026, 1, 1, tzinfo=UTC)
ROOM, OTHER = -1000000000077, -1000000000078
TOO_BIG = 2**63  # no database here has a column for it

SENDERS = {
    "name_zero": {"first_name": ZERO},
    "first_name_300": {"first_name": LONG},
    "last_name_300": {"first_name": "a", "last_name": LONG},
    "username_300": {"first_name": "a", "username": LONG},
    "phone_60": {"first_name": "a", "phone": "1" * 60},
}
TITLES = {"title_zero": ZERO, "title_300": LONG}
DOCUMENTS = {
    "mime_101": {"mime_type": "a/" + "b" * 99},
    "mime_zero": {"mime_type": "a/\x00b"},
    "duration": {"mime_type": "video/mp4", "duration": 1e12},
}
MESSAGES = ("text_zero", "caption_zero", "surrogate", "quote_zero", "poll_zero", "emoji_60", "emoji_zero")
CASES = (*MESSAGES, *DOCUMENTS, *TITLES, *SENDERS)
# What an export file can carry: it names senders with one string and has no reactions or quotes.
IMPORT_CASES = (
    *("text_zero", "caption_zero", "poll_zero", "name_zero", "first_name_300"),
    *("title_zero", "title_300", "mime_101", "mime_zero", "duration", "width"),
)


def document(number: int, mime_type: str = "a/b", duration: float | None = None) -> types.MessageMediaDocument:
    attributes = [types.DocumentAttributeFilename("f.bin")]
    if duration is not None:
        attributes.append(types.DocumentAttributeVideo(duration, 10, 10))
    return types.MessageMediaDocument(
        document=types.Document(
            id=900 + number,
            access_hash=0,
            file_reference=b"",
            date=BASE,
            dc_id=1,
            mime_type=mime_type,
            size=3,
            attributes=attributes,
        )
    )


def reaction(emoji: str, count: int = 1) -> types.MessageReactions:
    return types.MessageReactions(results=[types.ReactionCount(types.ReactionEmoji(emoji), count)])


class Client:
    """Two groups. Message 3 of the first carries ``case``; message 4 a good file and reaction."""

    flood_sleep_threshold = 0

    def __init__(self, case: str = "", *, through: int = 5, without: int = 0):
        self.case, self.through, self.without = case, through, without
        self.owner = types.User(1, first_name="Owner", is_self=True)
        self.room = self._group(77, TITLES.get(case, "Room"))
        self.other = self._group(78, "Other")
        self.good = types.User(20, first_name="Good")
        self.bad = types.User(id=21, **SENDERS.get(case, {"first_name": "Person"}))
        self.handlers: dict = {}

    @staticmethod
    def _group(number: int, title: str) -> types.Channel:
        return types.Channel(number, title, types.ChatPhotoEmpty(), date=None, access_hash=0, megagroup=True)

    def message(self, number: int, chat: types.Channel | None = None) -> types.Message:
        chat = chat or self.room
        room = chat is self.room
        values: dict = {"message": f"m{number}", "media": None}
        if room and number == 3:
            values |= self._bad_values()
        if room and number == 4:
            values |= {"media": document(4), "reactions": reaction("❤", 2)}
        sender = self.bad if room and number == 3 else self.good
        message = types.Message(
            id=number,
            peer_id=utils.get_peer(chat),
            from_id=utils.get_peer(sender),
            date=BASE + timedelta(minutes=number),
            entities=[],
            out=False,
            **values,
        )
        message._sender, message._chat = sender, chat
        return message

    def _bad_values(self) -> dict:
        case = self.case
        if case in DOCUMENTS:
            return {"media": document(3, **DOCUMENTS[case])}
        text = types.TextWithEntities(ZERO, [])
        return {
            "text_zero": lambda: {"message": ZERO},
            "caption_zero": lambda: {"message": ZERO, "media": document(3)},
            "surrogate": lambda: {"message": "a\ud800b"},
            "quote_zero": lambda: {
                "reply_to": types.MessageReplyHeader(reply_to_msg_id=1, quote=True, quote_text=ZERO)
            },
            "poll_zero": lambda: {
                "media": types.MessageMediaPoll(
                    types.Poll(id=5, question=text, answers=[types.PollAnswer(text, b"0")], hash=0),
                    types.PollResults(),
                )
            },
            "emoji_60": lambda: {"reactions": reaction("e" * 60)},
            "emoji_zero": lambda: {"reactions": reaction(ZERO)},
            # Refused by both databases, whatever the cleaning does: ids are never changed.
            "refused": lambda: {"reply_to": types.MessageReplyHeader(reply_to_msg_id=TOO_BIG), "media": document(3)},
        }.get(case, dict)()

    async def start(self, *, phone):
        pass

    async def get_me(self):
        return self.owner

    async def get_entity(self, peer):
        return self.room if str(peer).endswith("77") else self.other

    async def get_input_entity(self, entity):
        return utils.get_input_peer(entity)

    async def get_dialogs(self, *, folder):
        chats = () if folder else (self.room, self.other)
        return [SimpleNamespace(entity=chat, id=utils.get_peer_id(chat), date=BASE) for chat in chats]

    async def iter_messages(self, entity, *, min_id=0, max_id=0, reverse=True, **_):
        for number in range(1, min(self.through, max_id - 1 if max_id else self.through) + 1):
            if number > min_id and not (entity is self.room and number == self.without):
                yield self.message(number, entity)

    async def get_messages(self, entity, **_):
        return []

    async def download_media(self, message, file):
        Path(file).write_bytes(b"abc")
        return file

    async def __call__(self, request):
        if type(request).__name__ == "GetDialogFiltersRequest":
            return []
        raise ValueError(type(request).__name__)

    def on(self, builder):
        def register(handler):
            for event_type in builder.types if isinstance(builder, events.Raw) else (builder.Event,):
                self.handlers[event_type] = handler
            return handler

        return register

    def remove_event_handler(self, callback):
        self.handlers = {key: value for key, value in self.handlers.items() if value != callback}


@pytest.fixture
def settings(monkeypatch, tmp_path):
    monkeypatch.setenv("BACKUP_PATH", str(tmp_path / "backup"))
    monkeypatch.setenv("LISTEN_NEW_MESSAGES", "true")
    monkeypatch.setenv("LISTEN_NEW_MESSAGES_MEDIA", "true")
    monkeypatch.setenv("LISTEN_EDITS", "true")
    monkeypatch.setenv("LOG_CHAT_TITLES", "false")
    monkeypatch.setenv("GAP_THRESHOLD", "1")
    with patch.object(Config, "validate_credentials"):
        yield Config()


@pytest.fixture
async def archive(real_adapter):
    """The adapter with its account row, and on PostgreSQL the search column the migrations add."""
    if real_adapter._is_sqlite:
        assert await real_adapter.ensure_account(telegram_user_id=1, env_index=1, label="Account") == 1
        yield real_adapter
        return
    async with real_adapter.db_manager.engine.begin() as conn:
        await conn.exec_driver_sql(fts.PG_ADD_COLUMN)
    assert await real_adapter.ensure_account(telegram_user_id=1, env_index=1, label="Account") == 1
    yield real_adapter
    async with real_adapter.db_manager.engine.begin() as conn:
        await conn.exec_driver_sql("ALTER TABLE messages DROP COLUMN text_search")


VOLATILE = {"ref", "last_sync_date", "download_date"}


async def dump(adapter: DatabaseAdapter) -> dict[str, list]:
    """Every row of every table, without the times of the run itself."""
    tables = {}
    async with adapter.db_manager.engine.connect() as conn:
        for table in Base.metadata.sorted_tables:
            if table.name == "metadata":
                continue
            columns = [c for c in table.c if c.name not in VOLATILE and not c.name.endswith("_at")]
            rows = (await conn.execute(sa.select(*columns))).all()
            tables[table.name] = sorted((tuple(row) for row in rows), key=repr)
    return tables


async def column(adapter: DatabaseAdapter, query: str) -> list:
    async with adapter.db_manager.engine.connect() as conn:
        return list((await conn.execute(sa.text(query))).scalars())


async def stored_ids(adapter: DatabaseAdapter, chat: int = ROOM) -> list[int]:
    return await column(adapter, f"SELECT id FROM messages WHERE chat_id = {chat} ORDER BY id")


async def position(adapter: DatabaseAdapter, chat: int = ROOM) -> list[int]:
    return await column(adapter, f"SELECT last_message_id FROM sync_status WHERE chat_id = {chat}")


async def back_up(adapter: DatabaseAdapter, settings: Config, client: Client) -> None:
    await TelegramBackup(settings, adapter, client, account_id=1).backup_all()


async def listen(adapter: DatabaseAdapter, settings: Config, client: Client, numbers, event=events.NewMessage):
    """Hand messages to the real handler; returns the worker, whose notifier counts the calls."""
    worker = TelegramListener(settings, adapter, client, account_id=1)
    worker._notifier = AsyncMock()
    await worker.attach()
    try:
        for number in numbers:
            update = event.Event(client.message(number))
            update._chat = client.room
            await client.handlers[event.Event](update)
    finally:
        await worker.stop()
    return worker


def write_export(folder: Path, case: str, *, count: int = 5, extra: dict | None = None) -> str:
    folder.mkdir(exist_ok=True)
    (folder / "f.bin").write_bytes(b"abc")
    file = {"file": "f.bin", "file_name": "f.bin", "mime_type": "a/b"}

    def message(number: int, bad: bool) -> dict:
        values = {
            "id": number,
            "type": "message",
            "from_id": "user20",
            "from": "Good",
            "date_unixtime": str(1_700_000_000 + number),
            "text": f"m{number}",
        }
        if bad and number == 4:
            values |= file
        if bad and number == 3:
            values |= {"from_id": "user21", "from": {"name_zero": ZERO, "first_name_300": LONG}.get(case, "Person")}
            answers = [{"text": ZERO, "voters": 1, "chosen": False}]
            values |= {
                "text_zero": {"text": ZERO},
                "caption_zero": file | {"text": ZERO},
                "poll_zero": {"poll": {"question": ZERO, "closed": False, "total_voters": 1, "answers": answers}},
                "mime_101": file | {"mime_type": "a/" + "b" * 99},
                "mime_zero": file | {"mime_type": "a/\x00b"},
                "duration": file | {"media_type": "video_file", "duration_seconds": 10**12},
                "width": file | {"width": 10**12},
                "refused": file | {"from_id": f"user{TOO_BIG}"},
            }.get(case, {})
            values |= extra or {}
        return values

    chats = [
        {
            "id": number,
            "type": "private_supergroup",
            "name": name,
            "messages": [message(i, number == 77) for i in range(1, count + 1)],
        }
        for number, name in ((77, TITLES.get(case, "Room")), (78, "Other"))
    ]
    (folder / "result.json").write_text(
        json.dumps({"personal_information": {"user_id": 9}, "chats": {"list": chats}}), encoding="utf-8"
    )
    return str(folder)


async def import_export(adapter: DatabaseAdapter, tmp_path: Path, folder: str) -> dict:
    return await TelegramImporter(adapter, str(tmp_path / "media"), account_id=1).run(folder, merge=True)


async def assert_readable_as_json(adapter: DatabaseAdapter) -> None:
    """PostgreSQL reads every stored JSON text as jsonb, which refuses an escaped U+0000."""
    if not adapter._is_sqlite:
        for name in sorted(JSON_COLUMNS):
            table, json_column = name.split(".")
            await column(adapter, f"SELECT {json_column}::jsonb FROM {table}")


def assert_no_value_in(caplog, *values: str) -> None:
    for value in ("\x00", "\\x00", "\\u0000", "x" * 41, "b" * 41, "e" * 41, "1" * 41, *values):
        assert value not in caplog.text


# ---------------------------------------------------------------------------
# One bad value among good messages: every path, both databases
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("case", CASES)
async def test_backup_stores_the_whole_chat(archive, settings, caplog, case):
    client = Client(case)
    await back_up(archive, settings, client)

    assert await stored_ids(archive) == [1, 2, 3, 4, 5]
    assert await stored_ids(archive, OTHER) == [1, 2, 3, 4, 5]
    assert await position(archive) == [5]
    files = await column(archive, "SELECT message_id FROM media ORDER BY message_id")
    assert files == ([3, 4] if case in DOCUMENTS or case == "caption_zero" else [4])
    reactions = await column(archive, "SELECT message_id FROM reactions ORDER BY message_id")
    assert reactions == ([3, 4] if case.startswith("emoji") else [4])
    if case == "text_zero":
        kept = ZERO if archive._is_sqlite else "a\ufffdb"
        assert await column(archive, f"SELECT text FROM messages WHERE id = 3 AND chat_id = {ROOM}") == [kept]
    if case == "duration":
        kept = 10**12 if archive._is_sqlite else None
        assert await column(archive, "SELECT duration FROM media WHERE message_id = 3") == [kept]
    await assert_readable_as_json(archive)
    assert_no_value_in(caplog)

    # The same messages read again (a lost position): nothing is new, nothing was edited.
    before = await dump(archive)
    async with archive.db_manager.engine.begin() as conn:
        await conn.execute(sa.text("UPDATE sync_status SET last_message_id = 0, message_count = 0"))
    await back_up(archive, settings, client)
    assert await dump(archive) == before


@pytest.mark.parametrize("case", CASES)
async def test_listener_stores_every_message(archive, settings, caplog, case):
    client = Client(case, through=1)
    await back_up(archive, settings, client)
    worker = await listen(archive, settings, client, (2, 3, 4, 5))

    assert worker.stats["errors"] == 0
    assert await stored_ids(archive) == [1, 2, 3, 4, 5]
    files = await column(archive, "SELECT message_id FROM media ORDER BY message_id")
    assert files == ([3, 4] if case in DOCUMENTS or case == "caption_zero" else [4])
    assert worker._notifier.notify.await_count == 4
    await assert_readable_as_json(archive)
    assert_no_value_in(caplog)

    # The backup reads what the listener stored: no false edit.
    client.through = 5
    await back_up(archive, settings, client)
    assert await column(archive, "SELECT id FROM message_versions") == []


@pytest.mark.parametrize("case", CASES)
async def test_gap_fill_brings_every_message_back(archive, settings, caplog, case):
    client = Client(case)
    for chat in (ROOM, OTHER):
        await archive.upsert_chat({"id": chat, "type": "supergroup", "title": "Room"}, account_id=1)
        for number in (1, 6):
            row = {"id": number, "chat_id": chat, "date": datetime(2026, 1, 1), "text": "", "raw_data": {}}
            await archive.insert_message(row, account_id=1)
    client.through = 6
    result = await TelegramBackup(settings, archive, client, account_id=1)._fill_gaps()

    assert result["errors"] == 0
    assert await stored_ids(archive) == [1, 2, 3, 4, 5, 6]
    assert await stored_ids(archive, OTHER) == [1, 2, 3, 4, 5, 6]
    assert 4 in await column(archive, "SELECT message_id FROM media")
    await assert_readable_as_json(archive)
    assert_no_value_in(caplog)


@pytest.mark.parametrize("case", IMPORT_CASES)
async def test_import_stores_every_message(archive, tmp_path, caplog, case):
    folder = write_export(tmp_path / "export", case)
    summary = await import_export(archive, tmp_path, folder)

    assert summary["total_messages"] == 10
    assert await stored_ids(archive) == await stored_ids(archive, OTHER) == [1, 2, 3, 4, 5]
    files = await column(archive, "SELECT message_id FROM media ORDER BY message_id")
    assert files == ([3, 4] if case in (*DOCUMENTS, "caption_zero", "width") else [4])
    await assert_readable_as_json(archive)
    assert_no_value_in(caplog)

    before = await dump(archive)
    await import_export(archive, tmp_path, folder)
    assert await dump(archive) == before


# ---------------------------------------------------------------------------
# A message no cleaning can make storable
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("batch_size", [2, 3, 100])
@pytest.mark.parametrize("through", [3, 5])
async def test_backup_sets_one_message_aside_and_the_rest_is_complete(archive, settings, caplog, batch_size, through):
    """``through`` 3 with a batch of 2: the last batch holds only the refused message."""
    settings.batch_size = batch_size
    with caplog.at_level(logging.WARNING):
        await back_up(archive, settings, Client("refused", through=through))

    assert await position(archive) == [through]
    lines = [r.getMessage() for r in caplog.records if "set aside" in r.getMessage()]
    assert len(lines) == 1
    assert "message 3" in lines[0]
    assert str(ROOM) not in lines[0]
    assert str(TOO_BIG) not in caplog.text
    with_it = await dump(archive)

    # The next run starts behind it: nothing is read again and nothing logged again.
    caplog.clear()
    await back_up(archive, settings, Client("refused", through=through))
    assert "set aside" not in caplog.text
    assert await dump(archive) == with_it

    async with archive.db_manager.engine.begin() as conn:
        for table in reversed(Base.metadata.sorted_tables):
            if table.name != "accounts":
                await conn.execute(table.delete())
    await back_up(archive, settings, Client("refused", through=through, without=3))
    without_it = await dump(archive)
    for rows in (with_it, without_it):
        # Own row numbers and the sender of the message itself are the only trace.
        rows["users"] = [row for row in rows["users"] if 21 not in row]
        # The position is checked above; without message 3 a run to 3 ends at 2.
        rows["sync_status"] = [(row[1], row[3]) for row in rows["sync_status"]]
        for name in ("reactions", "reaction_history"):
            rows[name] = [row[1:] for row in rows[name]]
    assert with_it == without_it
    assert len(with_it["reactions"]) == (1 if through == 5 else 0)
    if archive._is_sqlite:
        return
    assert await column(
        archive, f"SELECT count(*) FROM messages WHERE chat_id = {ROOM} AND text_search @@ to_tsquery('simple', 'm2')"
    ) == [1]


async def test_listener_and_import_set_one_message_aside(archive, settings, tmp_path, caplog):
    client = Client("refused", through=1)
    await back_up(archive, settings, client)
    with caplog.at_level(logging.WARNING):
        worker = await listen(archive, settings, client, (2, 3, 4, 5))
    assert await stored_ids(archive) == [1, 2, 4, 5]
    assert worker._notifier.notify.await_count == 3
    assert [r.getMessage() for r in caplog.records if "set aside" in r.getMessage()][0].startswith(
        "The database refused a message, set aside: message 3"
    )

    caplog.clear()
    with caplog.at_level(logging.WARNING):
        summary = await import_export(archive, tmp_path, write_export(tmp_path / "export", "refused", count=6))
    assert summary["total_messages"] == 11
    assert await stored_ids(archive) == [1, 2, 4, 5, 6]
    lines = [r.getMessage() for r in caplog.records if "set aside" in r.getMessage()]
    assert [line.split(",")[0] for line in lines] == [
        "The database refused a sender",
        "The database refused a message",
    ]
    assert await position(archive) == [6]
    assert str(TOO_BIG) not in caplog.text


async def test_html_import_goes_on_after_an_id_out_of_range(archive, tmp_path, caplog):
    rows = "".join(
        f"""<div class="message default clearfix" id="message{number}"><div class="body">
        <div class="pull_right date details" title="15.01.2024 10:00:00 UTC+02:00">10:00</div>
        <div class="from_name">Person</div><div class="text">m</div></div></div>"""
        for number in (1, TOO_BIG, 3)
    )
    folder = tmp_path / "export"
    folder.mkdir()
    (folder / "messages.html").write_text(
        """<html><body><div class="page_wrap"><div class="page_header"><div class="content"><div class="text bold">Room
        </div></div></div><div class="page_body chat_page"><div class="history">"""
        + rows
        + "</div></div></div></body></html>",
        encoding="utf-8",
    )
    importer = TelegramImporter(archive, str(tmp_path / "media"), account_id=1)
    summary = await importer.run(str(folder), chat_id_override=ROOM, merge=True)
    assert summary["total_messages"] == 2
    assert await stored_ids(archive) == [1, 3]
    assert await position(archive) == [3]
    assert str(TOO_BIG) not in caplog.text


async def test_a_refused_chat_row_does_not_stop_its_messages(archive, settings, caplog, monkeypatch):
    """Even a chat detail the cleaning does not know leaves the messages alone."""
    real = TelegramBackup._extract_chat_data
    monkeypatch.setattr(
        TelegramBackup, "_extract_chat_data", lambda *a, **k: {**real(*a, **k), "avatar_photo_id": TOO_BIG}
    )
    await back_up(archive, settings, Client())
    assert await stored_ids(archive) == [1, 2, 3, 4, 5]
    assert str(TOO_BIG) not in caplog.text


async def test_gap_fill_with_threshold_one_reads_a_message_set_aside_again(archive, settings):
    await back_up(archive, settings, Client("refused"))
    assert await stored_ids(archive) == [1, 2, 4, 5]
    settings.gap_threshold = 50
    await TelegramBackup(settings, archive, Client(), account_id=1)._fill_gaps()
    assert await stored_ids(archive) == [1, 2, 4, 5]
    settings.gap_threshold = 1
    await TelegramBackup(settings, archive, Client(), account_id=1)._fill_gaps()
    assert await stored_ids(archive) == [1, 2, 3, 4, 5]


# ---------------------------------------------------------------------------
# Every other error fails as before
# ---------------------------------------------------------------------------


async def test_a_lost_connection_sets_nothing_aside(archive, settings, caplog, monkeypatch):
    real = DatabaseAdapter._insert_or_update_message

    async def cut(self, session, message_data, *, account_id):
        if message_data["id"] == 3:
            if self._is_sqlite:
                raise OperationalError("INSERT", {}, sqlite3.OperationalError("disk I/O error"))
            await session.execute(sa.text("SELECT pg_terminate_backend(pg_backend_pid())"))
        return await real(self, session, message_data, account_id=account_id)

    monkeypatch.setattr(DatabaseAdapter, "_insert_or_update_message", cut)
    monkeypatch.setattr("telegram_archive.db.adapter.asyncio.sleep", AsyncMock())
    batch = [
        {"id": number, "chat_id": ROOM, "date": datetime(2026, 1, 1), "text": "m", "raw_data": {}}
        for number in range(1, 6)
    ]
    await archive.upsert_chat({"id": ROOM, "type": "supergroup", "title": "Room"}, account_id=1)
    with pytest.raises(DBAPIError):
        await archive.insert_messages_batch(batch, account_id=1)
    assert await stored_ids(archive) == []

    await back_up(archive, settings, Client())
    assert await stored_ids(archive) == []
    assert await position(archive) == []
    assert "set aside" not in caplog.text


async def test_a_missing_required_value_still_fails_the_batch(archive):
    await archive.upsert_chat({"id": ROOM, "type": "supergroup", "title": "Room"}, account_id=1)
    good = {"id": 1, "chat_id": ROOM, "date": datetime(2026, 1, 1), "text": "m", "raw_data": {}}
    with pytest.raises(IntegrityError):
        await archive.insert_messages_batch([good, {**good, "id": 2, "date": None}], account_id=1)
    assert await stored_ids(archive) == []


# ---------------------------------------------------------------------------
# Change detection and unique keys see the cleaned value
# ---------------------------------------------------------------------------


async def test_edits_compare_the_cleaned_text(archive, settings):
    client = Client("text_zero")
    await back_up(archive, settings, client)
    stored = await dump(archive)
    text = client.message(3).message
    for _ in range(2):
        await archive.update_message_text(ROOM, 3, text, datetime(2026, 1, 2), account_id=1)
    assert await column(archive, "SELECT id FROM message_versions") == []
    assert [r[0] for r in (await dump(archive))["messages"]] == [r[0] for r in stored["messages"]]

    # A real edit is one version, however often it is read.
    for _ in range(2):
        await archive.update_message_text(ROOM, 3, "new\x00", datetime(2026, 1, 3), account_id=1)
    assert len(await column(archive, "SELECT id FROM message_versions")) == 1


def _link(url: str) -> list[dict]:
    return [{"type": "text_link", "offset": 0, "length": 1, "url": url}]


async def test_an_edit_of_an_old_row_keeps_a_readable_version(archive):
    """A row from before the cleaning can hold the escape; its version must not copy it."""
    await archive.upsert_chat({"id": ROOM, "type": "supergroup", "title": "Room"}, account_id=1)
    row = {"id": 3, "chat_id": ROOM, "date": datetime(2026, 1, 1), "text": "old", "raw_data": {}}
    await archive.insert_message(row, account_id=1)
    old = {"entities": _link(ZERO), "rich_message": {"blocks": [{"text": ZERO}]}, "poll": {"question": ZERO}}
    async with archive.db_manager.engine.begin() as conn:
        await conn.execute(sa.text("UPDATE messages SET raw_data = :raw"), {"raw": json.dumps(old)})
    same = {"entities": old["entities"], "rich_message": old["rich_message"], "update_entities": True}

    await archive.update_message_text(ROOM, 3, "old", datetime(2026, 1, 2), account_id=1, **same)
    assert await column(archive, "SELECT id FROM message_versions") == []
    for _ in range(2):
        await archive.update_message_text(ROOM, 3, "new", datetime(2026, 1, 3), account_id=1, **same)
    kept = ZERO if archive._is_sqlite else "a\ufffdb"
    entities = await column(archive, "SELECT entities FROM message_versions")
    rich = await column(archive, "SELECT rich_message FROM message_versions")
    assert [json.loads(value) for value in entities] == [_link(kept)]
    assert [json.loads(value) for value in rich] == [{"blocks": [{"text": kept}]}]


async def test_versions_stored_before_the_cleaning_are_found_again(archive):
    """Two formattings of one text in one second, both stored with the escape: no third and fourth row."""
    await archive.upsert_chat({"id": ROOM, "type": "supergroup", "title": "Room"}, account_id=1)
    row = {"id": 3, "chat_id": ROOM, "date": datetime(2026, 1, 1), "text": "old", "raw_data": {}}
    await archive.insert_message(row, account_id=1)

    async def record() -> list[bool]:
        async with archive.db_manager.async_session_factory() as session:
            added = [
                await archive._record_message_version(session, 1, ROOM, 3, "old", row["date"], _link(url), "sync")
                for url in (ZERO, "c\x00d")
            ]
            await session.commit()
            return added

    assert await record() == [True, True]
    first, second = await column(archive, "SELECT id FROM message_versions ORDER BY id")
    async with archive.db_manager.engine.begin() as conn:
        for number, url in ((first, ZERO), (second, "c\x00d")):
            values = {"entities": json.dumps(_link(url)), "id": number}
            await conn.execute(sa.text("UPDATE message_versions SET entities = :entities WHERE id = :id"), values)
    assert await record() == [False, False]


async def test_reactions_that_become_one_are_added(archive, settings):
    await back_up(archive, settings, Client())
    observed = [{"emoji": "e" * 50 + "a", "count": 1}, {"emoji": "e" * 50 + "b", "count": 2}]
    for _ in range(2):
        await archive.reconcile_reactions(5, ROOM, observed, mark_removed=True, account_id=1, source="backup")
    counts = await column(archive, "SELECT count FROM reactions WHERE message_id = 5 ORDER BY count")
    assert counts == ([1, 2] if archive._is_sqlite else [3])
    history = await column(archive, "SELECT id FROM reaction_history WHERE message_id = 5")
    assert len(history) == len(counts)


# ---------------------------------------------------------------------------
# More text than PostgreSQL's search column takes
# ---------------------------------------------------------------------------

HUGE = " ".join(f"{number:07x}" for number in range(200_000))
# Longer than the shortened length, but few different words: the search column takes it.
REPEATED = "the same words again " * 10_000


async def test_a_text_too_big_for_the_search_column_is_shortened_once(archive, tmp_path, caplog):
    folder = write_export(tmp_path / "export", "", extra={"text": HUGE})
    caplog.set_level(logging.WARNING)
    await import_export(archive, tmp_path, folder)
    kept = HUGE if archive._is_sqlite else HUGE[:SEARCHABLE_TEXT_LENGTH]
    assert await column(archive, f"SELECT text FROM messages WHERE id = 3 AND chat_id = {ROOM}") == [kept]
    assert caplog.text.count("too much text") == (0 if archive._is_sqlite else 1)

    before = await dump(archive)
    await import_export(archive, tmp_path, folder)
    await archive.update_message_text(ROOM, 3, HUGE, datetime(2026, 1, 2), account_id=1)
    after = await dump(archive)
    assert after["message_versions"] == before["message_versions"] == []
    assert await column(archive, f"SELECT text FROM messages WHERE id = 3 AND chat_id = {ROOM}") == [kept]
    assert caplog.text.count("too much text") == (0 if archive._is_sqlite else 1)


async def test_an_edit_to_a_text_too_big_for_the_search_column(archive, settings, caplog):
    await back_up(archive, settings, Client())
    for _ in range(2):
        await archive.update_message_text(ROOM, 3, HUGE, datetime(2026, 1, 2), account_id=1)
    kept = HUGE if archive._is_sqlite else HUGE[:SEARCHABLE_TEXT_LENGTH]
    assert await column(archive, f"SELECT text FROM messages WHERE id = 3 AND chat_id = {ROOM}") == [kept]
    assert await column(archive, "SELECT text FROM message_versions") == ["m3"]
    assert HUGE[:40] not in caplog.text


async def test_a_long_text_the_search_column_takes_stays_complete(archive, tmp_path, caplog):
    folder = write_export(tmp_path / "export", "", extra={"text": REPEATED})
    await import_export(archive, tmp_path, folder)
    await archive.update_message_text(ROOM, 5, REPEATED, datetime(2026, 1, 2), account_id=1)
    texts = await column(archive, f"SELECT text FROM messages WHERE id IN (3, 5) AND chat_id = {ROOM}")
    assert texts == [REPEATED, REPEATED]
    assert "too much text" not in caplog.text


def _letters(start: int, count: int):
    return [chr(start + i) for i in range(count)]


def _filled(words) -> str:
    text = " ".join(words)
    assert len(text) >= SEARCHABLE_TEXT_LENGTH
    return text[:SEARCHABLE_TEXT_LENGTH]


FULL_TEXTS = {
    # Every CJK extension B letter is four bytes; words of one, two and three letters.
    "one_letter": lambda: _filled(_letters(0x20000, 42_000) + _letters(0x4E00, 20_000)),
    "two_letters": lambda: _filled(a + b for a in _letters(0x20000, 200) for b in _letters(0x20100, 200)),
    "three_letters": lambda: _filled(
        a + b + "\U00020300" for a in _letters(0x20000, 200) for b in _letters(0x20100, 200)
    ),
    "hyphens": lambda: _filled(f"{a}{b}-{b}{a}" for a in _letters(0x20000, 200) for b in _letters(0x20100, 200)),
    "many_hyphens": lambda: _filled(
        "-".join((a + b, b + a, a + a + b, b + b + a)) for a in _letters(0x20000, 100) for b in _letters(0x20100, 100)
    ),
    "hosts_and_paths": lambda: _filled(f"{n:x}.com/{n:x}" for n in range(20_000)),
    "mail": lambda: _filled(f"{n:x}@{n:x}.com" for n in range(20_000)),
    "numbers": lambda: _filled(str(n) for n in range(30_000)),
}


@pytest.mark.parametrize("shape", FULL_TEXTS)
async def test_the_shortened_length_always_fits(archive, caplog, shape):
    """The densest texts of exactly that length: stored whole, without a second try."""
    await archive.upsert_chat({"id": ROOM, "type": "supergroup", "title": "Room"}, account_id=1)
    text = FULL_TEXTS[shape]()
    row = {"id": 1, "chat_id": ROOM, "date": datetime(2026, 1, 1), "text": text, "raw_data": {}}
    await archive.insert_message(row, account_id=1)
    assert await column(archive, "SELECT text FROM messages") == [text]
    assert "too much text" not in caplog.text


# ---------------------------------------------------------------------------
# The two copy commands
# ---------------------------------------------------------------------------


async def _bad_source(url: str) -> None:
    """A SQLite archive that holds one row of each refused value, as it stores them today."""
    manager, db = await open_adapter(url)
    try:
        await db.ensure_account(telegram_user_id=5, env_index=1, label="Source")
        await db.upsert_chat({"id": ROOM, "type": "supergroup", "title": LONG, "username": ZERO}, account_id=1)
        await db.upsert_user({"id": 21, "first_name": ZERO, "last_name": LONG, "phone": "1" * 60})
        for number, text in enumerate((ZERO, HUGE, REPEATED), start=1):
            raw = {"poll": {"question": ZERO}, "kept": "\\u0000"}
            row = {"id": number, "chat_id": ROOM, "date": datetime(2026, 1, 1), "text": text, "raw_data": raw}
            await db.insert_message({**row, "sender_id": 21}, account_id=1)
        await db.update_message_text(ROOM, 1, "next\x00", datetime(2026, 1, 2), account_id=1)
        media = {"id": "m1", "message_id": 1, "chat_id": ROOM, "type": "video", "file_name": LONG}
        await db.insert_media({**media, "mime_type": "a/" + LONG, "duration": 10**12}, account_id=1)
        await db.reconcile_reactions(1, ROOM, [{"emoji": "e" * 60, "count": 1}], mark_removed=True, account_id=1)
    finally:
        await manager.close()


async def _assert_copied(url: str, account_id: int) -> None:
    manager = DatabaseManager(url)
    await manager.init()
    try:
        async with manager.engine.connect() as conn:
            where = f"account_id = {account_id} ORDER BY id"
            texts = list((await conn.execute(sa.text(f"SELECT text FROM messages WHERE {where}"))).scalars())
            raw = (await conn.execute(sa.text(f"SELECT raw_data::jsonb FROM messages WHERE {where} LIMIT 1"))).scalar()
            title = (await conn.execute(sa.text(f"SELECT title FROM chats WHERE account_id = {account_id}"))).scalar()
    finally:
        await manager.close()
    assert texts == ["next\ufffd", HUGE[:SEARCHABLE_TEXT_LENGTH], REPEATED]
    assert (json.loads(raw) if isinstance(raw, str) else raw) == {"poll": {"question": "a\ufffdb"}, "kept": "\\u0000"}
    assert title == "x" * 255


async def test_moving_to_postgresql_copies_every_row(tmp_path, require_postgres, make_postgres_database):
    source = tmp_path / "source.db"
    await _bad_source(sqlite_url(source))
    url, _ = make_postgres_database("telegram_archive_pytest_storable")
    await migrate_sqlite_to_postgres(sqlite_path=str(source), postgres_url=url)
    verified = await verify_migration(sqlite_path=str(source), postgres_url=url)
    assert all(table["match"] for table in verified.values())
    assert verified["messages"]["postgres"] == 3
    assert verified["message_versions"]["postgres"] == verified["reactions"]["postgres"] == 1
    await _assert_copied(url, 1)
    # The search column comes with the next start's migrations and must take every row.
    manager = DatabaseManager(url)
    await manager.init()
    async with manager.engine.begin() as conn:
        await conn.exec_driver_sql(fts.PG_ADD_COLUMN)
    await manager.close()


def _merge_target(make_postgres_database) -> tuple[str, str]:
    """A PostgreSQL archive whose account has logged in once."""
    url, sync_url = make_postgres_database("telegram_archive_pytest_storable")
    upgrade_to_head(url)

    async def log_in() -> None:
        manager, db = await open_adapter(url)
        await db.ensure_account(telegram_user_id=6, env_index=1, label="Target")
        await manager.close()

    asyncio.run(log_in())
    return url, sync_url


def test_merging_into_postgresql_copies_every_row(tmp_path, require_postgres, make_postgres_database):
    source = tmp_path / "source.db"
    upgrade_to_head(sqlite_url(source))
    asyncio.run(_bad_source(sqlite_url(source)))
    url, sync_url = _merge_target(make_postgres_database)
    report = merge.merge_archives(source=str(source), target_url=sync_url, target_media=str(tmp_path / "media"))
    names = ("chats", "messages", "message_versions", "media", "reactions")
    assert [report.rows[name] for name in names] == [1, 3, 1, 1, 1]
    asyncio.run(_assert_copied(url, 2))


@pytest.mark.parametrize("place", ["account", "metadata"])
def test_merging_fits_the_account_name_and_its_metadata(tmp_path, require_postgres, make_postgres_database, place):
    source = tmp_path / "source.db"
    upgrade_to_head(sqlite_url(source))
    with sqlite3.connect(source) as conn:
        label = ZERO + LONG if place == "account" else "Source"
        conn.execute("INSERT OR REPLACE INTO accounts (id, label, telegram_user_id) VALUES (1, ?, 5)", (label,))
        value = ZERO if place == "metadata" else "1"
        conn.execute("INSERT INTO metadata (key, value) VALUES ('import_progress', ?)", (value,))
    _, sync_url = _merge_target(make_postgres_database)
    merge.merge_archives(source=str(source), target_url=sync_url, target_media=str(tmp_path / "media"))
    engine = sa.create_engine(sync_url)
    with engine.connect() as conn:
        labels = conn.execute(sa.text("SELECT label FROM accounts WHERE telegram_user_id = 5")).scalars().all()
        values = conn.execute(sa.text("SELECT value FROM metadata WHERE key LIKE 'import_progress%'"))
        assert values.scalars().all() == [value.replace("\x00", "\ufffd")]
    engine.dispose()
    assert labels == [label.replace("\x00", "\ufffd")[:255]]


# ---------------------------------------------------------------------------
# The rules, over every model
# ---------------------------------------------------------------------------

JSON_COLUMNS = {
    "messages.raw_data",
    "message_versions.entities",
    "message_versions.rich_message",
    "message_snapshots.payload",
}


def _is_id(column) -> bool:
    return column.primary_key or column.name == "id" or column.name.endswith("_id")


@pytest.mark.parametrize("table", Base.metadata.sorted_tables, ids=lambda table: table.name)
def test_every_column_of_every_model_has_a_storable_value(table):
    values: dict = {}
    for col in table.c:
        if isinstance(col.type, String):
            values[col.name] = "\x00\ud800é" * 400
        elif isinstance(col.type, Integer):
            values[col.name] = 2**70
    for given in (values, {k: -(2**70) if isinstance(v, int) else v for k, v in values.items()}):
        cleaned = clean_values(table, given, postgresql=True)
        assert cleaned.keys() == given.keys()
        for col in table.c:
            if col.name not in given:
                continue
            value = cleaned[col.name]
            if _is_id(col):
                assert value == given[col.name], "an id is never changed"
            elif isinstance(col.type, String):
                assert "\x00" not in value
                value.encode()
                if not isinstance(col.type, Text):
                    assert len(value) == col.type.length
            else:
                limit = 2**63 if isinstance(col.type, BigInteger) else 2**31
                assert value is None if col.nullable else -limit <= value < limit
        same = clean_values(table, cleaned, postgresql=True)
        assert same == cleaned, "cleaning twice is cleaning once"
        on_sqlite = clean_values(table, given, postgresql=False)
        for col in table.c:
            if col.name in given and (_is_id(col) or isinstance(col.type, Integer)):
                assert on_sqlite[col.name] == given[col.name]


def test_every_json_column_is_marked():
    marked = {f"{t.name}.{c.name}" for t in Base.metadata.sorted_tables for c in t.c if c.info.get("json")}
    assert marked == JSON_COLUMNS


def test_json_is_cleaned_at_any_depth_and_nothing_else_changes():
    good = {"a": ["\\u0000", "\\\\u0000", "😀", "\\ud800"], "b": {"c": 1.5, "d": None}}
    assert clean_json(good) is good
    text = json.dumps(good)
    assert clean_json_text(text) == text
    bad: object = {ZERO: "\ud83d", "pair": "\ud83d\ude00", "low": "\ude00x"}
    want: object = {"a\ufffdb": "\ufffd", "pair": "😀", "low": "\ufffdx"}
    for _ in range(50):
        bad, want = [bad, {"k": bad}], [want, {"k": want}]
        if len(json.dumps(bad)) > 100_000:
            break
    assert clean_json(bad) == want


@pytest.mark.parametrize(
    ("value", "nullable", "required"),
    [(5, 5, 5), (True, True, True), (2.6, 3, 3), (float("nan"), None, 0), (float("inf"), None, 0), ("7", None, 0)],
)
def test_numbers(value, nullable, required):
    from telegram_archive.db.models import Media, Reaction

    assert clean_values(Media, {"width": value}, postgresql=True)["width"] == nullable
    assert clean_values(Reaction, {"count": value}, postgresql=True)["count"] == required


def test_only_a_refused_value_is_a_data_error():
    class Driver(Exception):
        def __init__(self, state):
            self.sqlstate = state

    for state, expected in {
        "22021": True,
        "22001": True,
        "22003": True,
        "54000": True,
        "23502": False,
        "23503": False,
        "23505": False,
        "40P01": False,
        "42501": False,
        "53100": False,
        "57P01": False,
        "08006": False,
        None: False,
    }.items():
        assert cleaning.is_data_error(DBAPIError("INSERT", {}, Driver(state))) is expected, state
    for error in (sqlite3.OperationalError("database is locked"), sqlite3.IntegrityError("NOT NULL"), OSError(28, "x")):
        assert not cleaning.is_data_error(DBAPIError("INSERT", {}, error))
        assert not cleaning.is_data_error(error)
    assert not cleaning.is_data_error(ValueError("anything"))
