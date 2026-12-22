"""Names written while capturing a message come from the account that captures it.

"Forwarded from X" and "X was added to the group" name a person who is not the
sender. In an archive with several accounts the name comes from the message
itself, then the account's own private chat with that person, then the
account's own session. An archive with one account keeps the text it always
stored. No test here allows a Telegram request that was not made before.

Real Telethon messages, on SQLite and on PostgreSQL.
"""

import json
from datetime import datetime
from unittest.mock import AsyncMock, MagicMock

import pytest
from sqlalchemy import insert, select, update
from telethon.sessions import SQLiteSession
from telethon.tl.types import (
    Message,
    MessageActionChatAddUser,
    MessageActionChatDeleteUser,
    MessageFwdHeader,
    MessageService,
    PeerChannel,
    PeerUser,
    User,
)
from telethon.utils import get_peer_id

from telegram_archive.db.models import Account, Chat
from telegram_archive.db.models import Message as Row
from telegram_archive.db.models import User as Person
from telegram_archive.telegram_backup import TelegramBackup

# Obviously fake ids.
PERSON, ADMIN = 123456701, 123456799
GROUP = PeerChannel(1000000022)
GROUP_ID = get_peer_id(GROUP)
WHEN = datetime(2026, 1, 2, 3, 4, 5)
KINDS = ("forward", "added", "removed")
NO_NAME = {
    "forward": None,
    "added": "Someone was added to the group",
    "removed": "Someone was removed from the group",
}


def expected(kind: str, name: str) -> str:
    return {
        "forward": name,
        "added": f"{name} was added to the group",
        "removed": f"{name} was removed from the group",
    }[kind]


def person(first: str | None, last: str | None = None, username: str | None = None) -> User:
    return User(id=PERSON, first_name=first, last_name=last, username=username, access_hash=7)


class Archive:
    def __init__(self, adapter, tmp_path):
        self.db, self.tmp_path, self.backups = adapter, tmp_path, {}

    async def seed(self, accounts=(1, 2)) -> None:
        async with self.db.db_manager.async_session_factory() as session:
            for account in accounts:
                await session.execute(insert(Account).values(id=account, label=f"account {account}"))
                await session.execute(
                    insert(Chat).values(
                        account_id=account,
                        id=GROUP_ID,
                        ref=f"ref{account}g".ljust(22, "x"),
                        type="group",
                        title="Group",
                        last_synced_message_id=0,
                        is_forum=0,
                        is_archived=0,
                    )
                )
            await session.commit()

    async def private_chat(self, account: int, first=None, last=None, username=None) -> None:
        async with self.db.db_manager.async_session_factory() as session:
            await session.execute(
                insert(Chat).values(
                    account_id=account,
                    id=PERSON,
                    ref=f"ref{account}p".ljust(22, "x"),
                    type="private",
                    first_name=first,
                    last_name=last,
                    username=username,
                    last_synced_message_id=0,
                    is_forum=0,
                    is_archived=0,
                )
            )
            await session.commit()

    async def shared(self, first=None, last=None, username=None) -> None:
        await self.db.upsert_user(
            {"id": PERSON, "first_name": first, "last_name": last, "username": username, "is_bot": False}
        )

    def backup(self, account: int, new_run: bool = False) -> TelegramBackup:
        if new_run or account not in self.backups:
            backup = TelegramBackup.__new__(TelegramBackup)
            backup.account_id, backup.db, backup.config = account, self.db, MagicMock()
            backup.config.should_download_media_for_chat = MagicMock(return_value=False)
            backup.client = MagicMock(
                get_entity=AsyncMock(side_effect=ValueError("no request expected")), _self_id=1, parse_mode=None
            )
            backup.client.session = SQLiteSession(str(self.tmp_path / f"account{account}"))
            self.backups[account] = backup
        return self.backups[account]

    async def capture(
        self, account: int, kind: str, *, number: int = 10, carried: User | None = None, album: int | None = None
    ) -> str | None:
        """Capture one message as ``account``'s backup does, and read back what the archive holds."""
        backup, admin = self.backup(account), User(id=ADMIN, first_name="Admin")
        common = {"id": number, "peer_id": GROUP, "date": WHEN, "from_id": PeerUser(ADMIN)}
        if kind == "forward":
            message = Message(
                **common, message="hi", grouped_id=album, fwd_from=MessageFwdHeader(date=WHEN, from_id=PeerUser(PERSON))
            )
        else:
            added = kind == "added"
            action = MessageActionChatAddUser([PERSON]) if added else MessageActionChatDeleteUser(PERSON)
            message = MessageService(**common, action=action)
        message._finish_init(backup.client, {ADMIN: admin} | ({PERSON: carried} if carried else {}), None)
        await self.db.insert_messages_batch([await backup._process_message(message, GROUP_ID)], account_id=account)
        return await self.stored(account, kind, number)

    async def stored(self, account: int, kind: str, number: int = 10) -> str | None:
        async with self.db.db_manager.async_session_factory() as session:
            where = (Row.account_id == account, Row.chat_id == GROUP_ID, Row.id == number)
            text, raw = (await session.execute(select(Row.text, Row.raw_data).where(*where))).one()
        return json.loads(raw).get("forward_from_name") if kind == "forward" else text

    def requests(self) -> int:
        return sum(backup.client.get_entity.await_count for backup in self.backups.values())


@pytest.fixture
async def archive(real_adapter, tmp_path):
    archive = Archive(real_adapter, tmp_path)
    yield archive
    for backup in archive.backups.values():
        backup.client.session.close()


@pytest.mark.parametrize("order", [(1, 2), (2, 1)])
@pytest.mark.parametrize("kind", KINDS)
async def test_each_account_writes_the_name_it_knows(archive, kind, order):
    """Whichever account runs first or last, each stores its own name for the person."""
    await archive.seed()
    names = {1: ("Onefirst", "Onelast"), 2: ("Twofirst", "Twolast")}
    for account in order:
        await archive.private_chat(account, *names[account])
        await archive.shared(*names[account])
    for account in order:
        assert await archive.capture(account, kind) == expected(kind, " ".join(names[account]))
    assert archive.requests() == 0


@pytest.mark.parametrize("order", [(1, 2), (2, 1)])
@pytest.mark.parametrize("kind", KINDS)
async def test_an_account_that_knows_no_name_stores_none(archive, kind, order):
    await archive.seed()
    await archive.private_chat(1, "Onefirst", "Onelast")
    await archive.private_chat(2)
    await archive.shared("Onefirst", "Onelast", "one_user")
    stored = {account: await archive.capture(account, kind) for account in order}
    assert stored == {1: expected(kind, "Onefirst Onelast"), 2: NO_NAME[kind]}
    assert archive.requests() == 0


@pytest.mark.parametrize("kind", KINDS)
async def test_the_order_of_the_accounts_own_sources(archive, kind):
    """The message, then the private chat, then the session."""
    await archive.seed()
    await archive.shared("Archfirst", "Archlast")
    session = archive.backup(2).client.session
    session.process_entities([person("Sessionfirst", "Sessionlast")])
    session.save()
    assert await archive.capture(2, kind, number=11) == expected(kind, "Sessionfirst Sessionlast")
    await archive.private_chat(2, "Chatfirst", "Chatlast")
    archive.backup(2, new_run=True)
    assert await archive.capture(2, kind, number=12) == expected(kind, "Chatfirst Chatlast")
    carried = person("Messagefirst", "Messagelast")
    assert await archive.capture(2, kind, number=13, carried=carried) == expected(kind, "Messagefirst Messagelast")
    assert await archive.capture(1, kind) == NO_NAME[kind]
    assert archive.requests() == 0


@pytest.mark.parametrize("source", ["message", "chat", "session"])
async def test_a_person_with_only_a_username(archive, source):
    """A forward falls back to the username, as it always did; an add or remove line does not."""
    await archive.seed()
    await archive.shared("Archfirst", None, "arch_user")
    carried = person(None, None, "own_user") if source == "message" else None
    if source == "chat":
        await archive.private_chat(2, None, None, "own_user")
    if source == "session":
        archive.backup(2).client.session.process_entities([person(None, None, "own_user")])
    assert await archive.capture(2, "forward", number=11, carried=carried) == "own_user"
    assert await archive.capture(2, "added", number=12, carried=carried) == NO_NAME["added"]


async def test_a_name_found_late_in_a_run_is_used(archive):
    """The per-run cache remembers a miss, and a later message that carries the name still counts."""
    await archive.seed()
    await archive.shared("Archfirst")
    assert await archive.capture(2, "forward", number=11) is None
    assert await archive.capture(2, "forward", number=12, carried=person("Messagefirst")) == "Messagefirst"
    assert await archive.capture(2, "forward", number=13) == "Messagefirst"


@pytest.mark.parametrize("album", [None, 5])
@pytest.mark.parametrize("kind", KINDS)
async def test_a_second_backup_keeps_a_good_name(archive, kind, album):
    """A later read that finds no name neither blanks the stored one nor takes the shared one.

    A message with other extras, here an album id, is the one whose extras a second read replaces.
    """
    await archive.seed()
    await archive.shared("Archfirst", "Archlast")
    good, carried = expected(kind, "Messagefirst Messagelast"), person("Messagefirst", "Messagelast")
    assert await archive.capture(2, kind, carried=carried, album=album) == good
    archive.backup(2, new_run=True)
    await archive.shared("Newarchfirst", "Newarchlast")
    assert await archive.capture(2, kind, album=album) == good
    assert archive.requests() == 0


@pytest.mark.parametrize("kind", KINDS)
async def test_an_archive_with_one_account_stores_what_it_always_did(archive, kind):
    await archive.seed(accounts=(1,))
    await archive.private_chat(1, "Chatfirst", "Chatlast")
    await archive.shared("Archfirst", "Archlast")
    archive.backup(1).client.session.process_entities([person("Sessionfirst")])
    carried = person("Messagefirst", "Messagelast")
    assert await archive.capture(1, kind, number=11, carried=carried) == expected(kind, "Archfirst Archlast")
    assert await archive.capture(1, kind, number=12) == expected(kind, "Archfirst Archlast")
    assert archive.requests() == 0


@pytest.mark.parametrize("accounts", [(1,), (1, 2)])
@pytest.mark.parametrize("kind", KINDS)
async def test_a_person_the_archive_cannot_name_is_asked_for_as_before(archive, kind, accounts):
    """The one request that was always made, for a person no stored row names, stays one request."""
    await archive.seed(accounts)
    account = accounts[-1]
    archive.backup(account).client.get_entity = AsyncMock(return_value=person("Askedfirst", "Askedlast"))
    assert await archive.capture(account, kind) == expected(kind, "Askedfirst Askedlast")
    assert archive.requests() == 1


@pytest.mark.parametrize("accounts", [(1,), (1, 2)])
@pytest.mark.parametrize("kind", ["added", "removed"])
async def test_a_stored_username_does_not_name_an_added_or_removed_person(archive, kind, accounts):
    """These lines never use a username, so a row with nothing else still takes the one request."""
    await archive.seed(accounts)
    await archive.shared(None, None, "arch_user")
    account = accounts[-1]
    archive.backup(account).client.get_entity = AsyncMock(return_value=person("Askedfirst", "Askedlast"))
    assert await archive.capture(account, kind) == expected(kind, "Askedfirst Askedlast")
    assert archive.requests() == 1


async def test_an_account_count_that_cannot_be_read_counts_as_several(archive, monkeypatch):
    await archive.seed(accounts=(1,))
    await archive.shared("Archfirst")
    monkeypatch.setattr(archive.db, "get_account_ids", AsyncMock(side_effect=RuntimeError("down")))
    assert await archive.capture(1, "forward") is None


async def test_the_stored_name_of_another_account_is_never_read_back(archive):
    """Both accounts hold the same message; only the account's own row can keep a name."""
    await archive.seed()
    await archive.shared("Archfirst")
    assert await archive.capture(1, "forward", carried=person("Onefirst")) == "Onefirst"
    assert await archive.capture(2, "forward") is None
    async with archive.db.db_manager.async_session_factory() as session:
        await session.execute(
            update(Person).where(Person.id == PERSON).values(first_name=None, last_name=None, username=None)
        )
        await session.commit()
    assert await archive.stored(2, "forward") is None


async def test_another_persons_name_is_never_used(archive):
    await archive.seed()
    backup = archive.backup(2)
    for carried in (User(id=PERSON + 1, first_name="Otherfirst"), None, "Otherfirst"):
        assert backup._carried_person_name(PERSON, carried, with_username=True) is None
    assert backup._carried_person_name(PERSON, person("Messagefirst"), with_username=True) == "Messagefirst"
