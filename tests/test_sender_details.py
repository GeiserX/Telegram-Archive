"""Sender details come from what the message's own account stored.

``users`` keeps one row per person for the whole archive. A reader whose grant
names accounts or chats, on an archive with several accounts, gets the name
stored on the message, then the private chat the message's own account holds
with the sender, and only the photos that account recorded. A reader without a
grant, and an archive with one account, read ``users`` as before.

Every test runs through the HTTP routes on SQLite and on PostgreSQL.
"""

import io
import json
import os
import zipfile
from contextlib import asynccontextmanager
from datetime import datetime, timedelta
from email.utils import formatdate
from unittest.mock import MagicMock, patch

import pytest
from httpx import ASGITransport, AsyncClient
from PIL import Image
from sqlalchemy import insert

from telegram_archive.db.adapter import SenderSource
from telegram_archive.db.models import (
    Account,
    AvatarHistory,
    Chat,
    Media,
    Message,
    PushSubscription,
    User,
    ViewerAccount,
)
from telegram_archive.web import main as web_main
from telegram_archive.web.push import PushNotificationManager

# Obviously fake ids. SENDER is known to every account, OTHER has a name stored
# on each of account 2's messages.
SENDER, OTHER = 123456701, 123456702
GROUP = {1: -1001000000011, 2: -1001000000022, 3: -1001000000033}
WHEN = datetime(2026, 1, 1, 12)
OWN = {1: ("Onefirst", "Onelast", "one_user"), 3: ("Threefirst", "Threelast", "three_user")}
SHARED = ("Archfirst", "Archlast", "arch_user", "Archother", "Archsurname", "archother_user")
PHOTO = {1: 5551, 2: 5552, 3: 5553}


def ref(account: int, kind: str = "g") -> str:
    return f"ref{account}{kind}".ljust(22, "x")


GRANTS = {
    "account 1": {"allowed_accounts": {1}},
    "account 2": {"allowed_accounts": {2}},
    "one chat of account 2": {"allowed_chat_refs": {ref(2)}},
    "share link": {"allowed_chat_refs": {ref(2)}, "role": "token"},
    "accounts 1 and 2": {"allowed_accounts": {1, 2}},
}


async def seed(adapter, accounts=(1, 2, 3)) -> None:
    async with adapter.db_manager.async_session_factory() as session:

        async def add(model, **values):
            await session.execute(insert(model).values(**values))

        for account in accounts:
            await add(Account, id=account, label=f"account {account}")
        for user, names in ((SENDER, SHARED[:3]), (OTHER, SHARED[3:])):
            first, last, username = names
            await add(
                User, id=user, first_name=first, last_name=last, username=username, is_bot=0, account_deleted_at=WHEN
            )
        for account in accounts:
            chat = {"account_id": account, "last_synced_message_id": 9, "is_forum": 0, "is_archived": 0}
            await add(Chat, **chat, id=GROUP[account], ref=ref(account), type="group", title=f"Group {account}")
            if account in OWN:
                first, last, username = OWN[account]
                await add(
                    Chat,
                    **chat,
                    id=SENDER,
                    ref=ref(account, "p"),
                    type="private",
                    first_name=first,
                    last_name=last,
                    username=username,
                    avatar_photo_id=PHOTO[account],
                )
            else:
                # A private chat whose details this account never learned.
                await add(Chat, **chat, id=OTHER, ref=ref(account, "p"), type="private")
            rows = [
                (1, SENDER, None, "needle first", {"is_pinned": 1}),
                (2, OTHER, "Storedname" if account == 2 else None, "needle reply", {"reply_to_msg_id": 1}),
                (3, SENDER, "  ", "needle photo", {}),
                (4, OTHER, "Storedname" if account == 2 else None, "needle last", {}),
            ]
            for number, sender, name, text, extra in rows:
                await add(
                    Message,
                    **{
                        "account_id": account,
                        "chat_id": GROUP[account],
                        "id": number,
                        "sender_id": sender,
                        "sender_name": name,
                        "text": text,
                        "date": WHEN + timedelta(minutes=number),
                        "raw_data": "{}",
                        "is_outgoing": 0,
                        "is_pinned": 0,
                        "is_deleted": 0,
                    }
                    | extra,
                )
            await add(
                Media,
                account_id=account,
                id=f"m{account}",
                message_id=3,
                chat_id=GROUP[account],
                type="photo",
                file_path=f"{GROUP[account]}/p.jpg",
                file_name="p.jpg",
                downloaded=1,
            )
            peer = SENDER if account in OWN else OTHER
            await add(
                Message,
                account_id=account,
                chat_id=peer,
                id=1,
                sender_id=peer,
                text="needle private",
                date=WHEN,
                raw_data="{}",
                is_outgoing=0,
                is_pinned=0,
                is_deleted=0,
            )
        await session.commit()


@pytest.fixture
async def archive(real_adapter, tmp_path, monkeypatch):
    """The app on a real database with an empty media folder; ``seed`` fills the rows."""
    media = tmp_path / "media"
    (media / "avatars" / "users").mkdir(parents=True)
    monkeypatch.setattr(web_main, "db", real_adapter)
    monkeypatch.setattr(web_main, "_media_root", media.resolve())
    monkeypatch.setattr(web_main.config, "media_path", str(media))
    monkeypatch.setattr(web_main.config, "display_chat_ids", set())
    for cache in ("_avatar_cache", "_avatar_dir_index", "_sender_lookup_cache", "_broadcast_chat_cache"):
        getattr(web_main, cache).clear()
    try:
        yield real_adapter
    finally:
        web_main.app.dependency_overrides.clear()
        for cache in ("_avatar_cache", "_avatar_dir_index", "_sender_lookup_cache", "_broadcast_chat_cache"):
            getattr(web_main, cache).clear()


def photo_file(user: int, photo: int, body: bytes | None = None, mtime: int = 1_760_000_000) -> bytes:
    path = web_main._media_root / "avatars" / "users" / f"{user}_{photo}.jpg"
    path.write_bytes(body or b"photo-%d" % photo)
    os.utime(path, (mtime, mtime))
    return path.read_bytes()


async def get(url: str, headers: dict | None = None, method: str = "GET", **grant):
    user = web_main.UserContext(username="reader", role=grant.pop("role", "viewer"), **grant)
    web_main.app.dependency_overrides[web_main.require_auth] = lambda: user
    async with AsyncClient(transport=ASGITransport(app=web_main.app), base_url="http://test") as http:
        return await http.request(method, url, headers=headers)


def places(account: int) -> dict[str, str]:
    base = f"/api/chats/{ref(account)}"
    return {
        "messages": f"{base}/messages",
        "in-chat search": f"{base}/messages?search=needle",
        "older page": f"{base}/messages?before_id=99",
        "by date": f"{base}/messages/by-date?date=2026-01-01",
        "pinned": f"{base}/pinned",
        "gallery": f"{base}/media",
        "json export": f"{base}/export",
        "html export": f"{base}/export?format=html",
        "chat": base,
        "photo history": f"{base}/avatars",
        "chat list": "/api/chats",
        "search": "/api/search/messages?q=needle",
        "changes": "/api/changes",
    }


def body(response) -> str:
    if response.headers["content-type"].startswith("application/zip"):
        with zipfile.ZipFile(io.BytesIO(response.content)) as pages:
            return "\n".join(pages.read(n).decode() for n in pages.namelist() if n.endswith(".html"))
    return response.text


def shared_details(text: str) -> list[str]:
    return [value for value in SHARED if value in text]


@pytest.mark.parametrize("login", GRANTS)
async def test_every_place_shows_only_the_accounts_own_details(archive, login):
    await seed(archive)
    grant = GRANTS[login]
    found = {}
    for account in (1, 2):
        if account not in grant.get("allowed_accounts", {2}):
            continue
        for place, url in places(account).items():
            response = await get(url, **grant)
            assert response.status_code == 200, (place, response.text)
            if details := shared_details(body(response)):
                found[f"{place} of account {account}"] = details
    assert found == {}


async def test_each_message_is_named_by_its_own_account(archive):
    """A reader of two accounts gets each account's details in that account's chats."""
    await seed(archive)
    grant = {"allowed_accounts": {1, 2}}
    one = {m["id"]: m for m in (await get(places(1)["messages"], **grant)).json()}
    two = {m["id"]: m for m in (await get(places(2)["messages"], **grant)).json()}
    fields = ("first_name", "last_name", "username", "sender_account_deleted_at")
    assert [one[1][f] for f in fields] == [*OWN[1], None]
    assert one[2]["reply_to_sender_name"] == "Onefirst Onelast"
    assert [two[1][f] for f in fields] == [None] * 4
    assert two[2]["reply_to_sender_name"] is None
    assert (two[2]["sender_name"], [two[2][f] for f in fields]) == ("Storedname", [None] * 4)

    gallery = {a: (await get(places(a)["gallery"], **grant)).json()["items"][0]["sender_name"] for a in (1, 2)}
    assert gallery == {1: "Onefirst Onelast", 2: None}
    exported = json.loads((await get(places(2)["json export"], **grant)).text)["messages"]
    assert [m["sender"] for m in exported] == [
        {"name": "Unknown", "username": None},
        {"name": "Storedname", "username": None},
    ] * 2
    own = json.loads((await get(places(1)["json export"], **grant)).text)["messages"]
    assert own[0]["sender"] == {"name": "Onefirst Onelast", "username": "one_user"}


async def test_a_group_that_posts_as_itself_gets_no_personal_details(archive):
    """An anonymous admin's message has the group's id as its sender: no person, so no username."""
    await seed(archive)
    async with archive.db_manager.async_session_factory() as session:
        group = await session.get(Chat, {"account_id": 2, "id": GROUP[2]})
        group.username = "the_group"
        message = await session.get(Message, {"account_id": 2, "chat_id": GROUP[2], "id": 4})
        message.sender_id = GROUP[2]
        await session.commit()
    for grant in ({}, {"allowed_accounts": {2}}):
        newest = (await get(places(2)["messages"], **grant)).json()[0]
        assert (newest["id"], newest["sender_name"], newest["username"]) == (4, "Storedname", None)


async def test_the_own_deleted_date_stays(archive):
    await seed(archive)
    async with archive.db_manager.async_session_factory() as session:
        chat = await session.get(Chat, {"account_id": 1, "id": SENDER})
        chat.account_deleted_at = WHEN + timedelta(days=1)
        await session.commit()
    rows = (await get(places(1)["messages"], allowed_accounts={1})).json()
    assert {m["sender_account_deleted_at"] for m in rows if m["sender_id"] == SENDER} == {"2026-01-02T12:00:00"}


async def test_the_chat_list_prefers_the_stored_name(archive):
    await seed(archive)
    async with archive.db_manager.async_session_factory() as session:
        last = await session.get(Message, {"account_id": 1, "chat_id": GROUP[1], "id": 4})
        last.sender_id = SENDER
        await session.commit()

    async def senders(**grant):
        rows = (await get("/api/chats", **grant)).json()["chats"]
        return {row["title"]: row["preview"]["sender"] for row in rows if row["type"] == "group"}

    assert await senders(allowed_accounts={1, 2}) == {"Group 1": "Onefirst", "Group 2": "Storedname"}
    async with archive.db_manager.async_session_factory() as session:
        last = await session.get(Message, {"account_id": 1, "chat_id": GROUP[1], "id": 4})
        last.sender_name = "Keptname"
        await session.commit()
    assert await senders(allowed_accounts={1}) == {"Group 1": "Keptname"}


async def test_a_reader_without_a_grant_reads_the_archive_row(archive, monkeypatch):
    await seed(archive)
    for display in (set(), {GROUP[2]}):
        monkeypatch.setattr(web_main.config, "display_chat_ids", display)
        for role in ("master", "viewer"):
            rows = (await get(places(2)["messages"], role=role)).json()
            assert {(m["first_name"], m["username"]) for m in rows} == {
                ("Archfirst", "arch_user"),
                ("Archother", "archother_user"),
            }
            chats = (await get("/api/chats", role=role)).json()["chats"]
            assert "Archother" in [chat["preview"]["sender"] for chat in chats]


@pytest.mark.parametrize("grant", [{"allowed_accounts": {2}}, {"allowed_chat_refs": {ref(2)}}])
async def test_an_archive_with_one_account_reads_the_archive_row(archive, grant):
    await seed(archive, accounts=(2,))
    photo_file(SENDER, 9001)
    first = (await get(places(2)["messages"], **grant)).json()[-1]
    assert (first["first_name"], first["last_name"], first["username"]) == SHARED[:3]
    assert first["sender_avatar_url"]
    assert (await get(f"/media/avatar/{ref(2)}/1", **grant)).status_code == 200


# ============================================================================
# Photos
# ============================================================================


class TestPhotos:
    async def test_a_photo_the_account_never_recorded_is_not_served_or_linked(self, archive):
        await seed(archive)
        photo_file(SENDER, PHOTO[1])
        photo_file(OTHER, 7001)
        grant = {"allowed_accounts": {2}}
        for url in (f"/media/avatar/{ref(2)}/1", f"/media/avatar/{ref(2)}/2", f"/media/avatar/{ref(2, 'p')}"):
            assert (await get(url)).status_code == 200, url
            assert (await get(url, **grant)).status_code == 404, url
        for photo in (PHOTO[1], 7001):
            assert (await get(f"/media/avatar/{ref(2, 'p')}?photo_id={photo}", **grant)).status_code == 404
        for name in (f"{SENDER}_{PHOTO[1]}.jpg", f"{SENDER}_{PHOTO[1]}", "1_photo"):
            for route in (f"/media/{ref(2)}/{name}", f"/media/thumb/320/{ref(2)}/{name}", f"/media/avatars/{name}"):
                response = await get(route, **grant)
                assert response.status_code in (400, 404) and b"photo-" not in response.content, route

        for place in ("messages", "pinned"):
            assert {m["sender_avatar_url"] for m in (await get(places(2)[place], **grant)).json()} == {None}
        assert (await get(places(2)["by date"], **grant)).json()["sender_avatar_url"] is None
        assert {c["avatar_url"] for c in (await get("/api/chats", **grant)).json()["chats"]} == {None}
        assert (await get(f"/api/chats/{ref(2, 'p')}", **grant)).json()["avatar_url"] is None
        results = (await get(places(2)["search"], **grant)).json()["results"]
        assert results and {r["chat"]["avatar_url"] for r in results} == {None}

    async def test_the_accounts_own_photo_is_served_and_linked(self, archive):
        await seed(archive)
        own = photo_file(SENDER, PHOTO[1])
        photo_file(SENDER, PHOTO[3], mtime=1_770_000_000)
        grant = {"allowed_accounts": {1}}
        for url in (f"/media/avatar/{ref(1)}/1", f"/media/avatar/{ref(1, 'p')}"):
            assert (await get(url, **grant)).content == own
        messages = {m["id"]: m for m in (await get(places(1)["messages"], **grant)).json()}
        assert messages[1]["sender_avatar_url"] == f"/media/avatar/{ref(1)}/1"
        assert messages[2]["sender_avatar_url"] is None
        links = {c["type"]: c["avatar_url"] for c in (await get("/api/chats", **grant)).json()["chats"]}
        assert links == {"group": None, "private": f"/media/avatar/{ref(1, 'p')}"}

    async def test_a_recorded_photo_without_its_file_falls_back_to_the_accounts_history(self, archive):
        await seed(archive)
        photo_file(SENDER, PHOTO[3], mtime=1_770_000_000)
        grant, url = {"allowed_accounts": {1}}, f"/media/avatar/{ref(1)}/1"
        assert (await get(url)).status_code == 200
        assert (await get(url, **grant)).status_code == 404
        async with archive.db_manager.async_session_factory() as session:
            for day, photo in ((1, 4001), (2, 4002)):
                session.add(AvatarHistory(account_id=1, chat_id=SENDER, photo_id=photo, seen_at=WHEN + timedelta(day)))
            session.add(AvatarHistory(account_id=3, chat_id=SENDER, photo_id=4003, seen_at=WHEN + timedelta(3)))
            await session.commit()
        photo_file(SENDER, 4001)
        photo_file(SENDER, 4003)
        assert (await get(url, **grant)).content == b"photo-4001"
        photo_file(SENDER, 4002)
        assert (await get(url, **grant)).content == b"photo-4002"

    async def test_a_photo_the_account_saw_removed_is_not_served(self, archive):
        await seed(archive)
        photo_file(OTHER, 4001)
        async with archive.db_manager.async_session_factory() as session:
            for day, photo in ((1, 4001), (2, None)):
                session.add(AvatarHistory(account_id=2, chat_id=OTHER, photo_id=photo, seen_at=WHEN + timedelta(day)))
            await session.commit()
        assert (await get(f"/media/avatar/{ref(2, 'p')}", allowed_accounts={2})).status_code == 404
        assert (await get("/api/chats/" + ref(2, "p"), allowed_accounts={2})).json()["avatar_url"] is None

    async def test_one_browser_after_another_login(self, archive):
        """A copy kept from one login is checked again, and never confirmed for another photo."""
        await seed(archive)
        own = photo_file(SENDER, PHOTO[1], body=b"own-photo")
        newer = photo_file(SENDER, PHOTO[3], body=b"new-photo")
        async with archive.db_manager.async_session_factory() as session:
            chat = await session.get(Chat, {"account_id": 1, "id": SENDER})
            chat.avatar_photo_id = None
            session.add(AvatarHistory(account_id=1, chat_id=SENDER, photo_id=PHOTO[1], seen_at=WHEN))
            await session.commit()
        os.remove(web_main._media_root / "avatars" / "users" / f"{SENDER}_{PHOTO[1]}.jpg")
        url, grant = f"/media/avatar/{ref(1)}/1", {"allowed_accounts": {1}}

        first = await get(url)
        assert (first.status_code, first.content) == (200, newer)
        assert first.headers["cache-control"] == "private, no-cache"
        kept = {"If-None-Match": first.headers["etag"], "If-Modified-Since": first.headers["last-modified"]}
        assert (await get(url, kept, **grant)).status_code == 404
        photo_file(SENDER, PHOTO[1], body=b"own-photo")  # same size and time as the kept copy
        second = await get(url, kept, **grant)
        assert (second.status_code, second.content) == (200, own)
        assert second.headers["cache-control"] == "private, no-cache"
        again = await get(url, {"If-None-Match": second.headers["etag"]}, **grant)
        assert (again.status_code, again.content) == (304, b"")
        assert (await get(f"/media/avatar/{ref(2)}/1", kept, allowed_accounts={2})).status_code == 404


class TestPhotoValidators:
    """One photo URL can mean another file for another reader, so only the ETag may confirm a kept copy."""

    URLS = {"sender": f"/media/avatar/{ref(1)}/1", "chat": f"/media/avatar/{ref(1, 'p')}"}
    OLD, NEW = 1_750_000_000, 1_770_000_000

    async def seed(self, archive, own: int, other: int) -> None:
        """Account 1's own photo and a photo of account 3, which a reader without a grant gets."""
        await seed(archive)
        photo_file(SENDER, PHOTO[1], body=b"own-photo", mtime=own)
        photo_file(SENDER, PHOTO[3], body=b"other-photo", mtime=other)
        async with archive.db_manager.async_session_factory() as session:
            chat = await session.get(Chat, {"account_id": 1, "id": SENDER})
            chat.avatar_photo_id = None
            session.add(AvatarHistory(account_id=1, chat_id=SENDER, photo_id=PHOTO[1], seen_at=WHEN))
            await session.commit()

    @pytest.mark.parametrize("kind", URLS)
    @pytest.mark.parametrize("own,other", [(OLD, NEW), (NEW, OLD), (OLD, OLD)])
    async def test_a_date_never_confirms_a_kept_photo(self, archive, kind, own, other):
        await self.seed(archive, own, other)
        url, grant = self.URLS[kind], {"allowed_accounts": {1}}
        for date in (formatdate(self.OLD, usegmt=True), formatdate(self.NEW, usegmt=True)):
            answer = await get(url, {"If-Modified-Since": date}, **grant)
            assert (answer.status_code, answer.content) == (200, b"own-photo")
            assert "last-modified" not in answer.headers
            assert answer.headers["cache-control"] == "private, no-cache"
        again = await get(url, {"If-None-Match": answer.headers["etag"], "If-Modified-Since": date}, **grant)
        assert (again.status_code, again.content) == (304, b"")
        assert "last-modified" not in again.headers

    @pytest.mark.parametrize("kind", URLS)
    async def test_a_copy_with_only_a_date_after_the_other_reader(self, archive, kind):
        """Both directions: a date kept from one reader's photo, sent by the other."""
        await self.seed(archive, self.OLD, self.NEW)
        url, grant = self.URLS[kind], {"allowed_accounts": {1}}
        open_reader = await get(url)
        assert open_reader.content == b"other-photo"
        limited = await get(url, {"If-Modified-Since": open_reader.headers["last-modified"]}, **grant)
        assert (limited.status_code, limited.content) == (200, b"own-photo")
        kept = {"If-None-Match": limited.headers["etag"]}
        assert "last-modified" not in limited.headers
        back = await get(url, kept)
        assert (back.status_code, back.content) == (200, b"other-photo")

    @pytest.mark.parametrize("kind", URLS)
    async def test_a_part_is_only_added_to_a_copy_of_the_same_photo(self, archive, kind):
        await self.seed(archive, self.OLD, self.OLD)
        url, grant = self.URLS[kind], {"allowed_accounts": {1}}
        open_reader, own = await get(url), await get(url, **grant)
        rest = {"Range": "bytes=4-"}
        for kept in (open_reader.headers["last-modified"], open_reader.headers["etag"], f"W/{own.headers['etag']}"):
            answer = await get(url, rest | {"If-Range": kept}, **grant)
            assert (answer.status_code, answer.content) == (200, b"own-photo"), kept
        same = await get(url, rest | {"If-Range": own.headers["etag"]}, **grant)
        assert (same.status_code, same.content) == (206, b"photo")
        assert same.headers["etag"] == own.headers["etag"] and "last-modified" not in same.headers
        assert (await get(url, rest, **grant)).content == b"photo"

    @pytest.mark.parametrize("kind", URLS)
    async def test_two_recorded_photos_have_two_etags(self, archive, kind):
        """The account records a new photo of the same size and time: the kept copy is not confirmed."""
        await seed(archive)
        url, grant = self.URLS[kind], {"allowed_accounts": {1}}
        photo_file(SENDER, PHOTO[1], body=b"first-one", mtime=self.OLD)
        photo_file(SENDER, 6001, body=b"other-one", mtime=self.OLD)
        first = await get(url, **grant)
        async with archive.db_manager.async_session_factory() as session:
            chat = await session.get(Chat, {"account_id": 1, "id": SENDER})
            chat.avatar_photo_id = 6001
            await session.commit()
        second = await get(url, {"If-None-Match": first.headers["etag"]}, **grant)
        assert (first.content, second.status_code, second.content) == (b"first-one", 200, b"other-one")
        assert first.headers["etag"] != second.headers["etag"]

    @pytest.mark.parametrize("kind", URLS)
    async def test_an_etag_from_before_the_update(self, archive, kind):
        """9.15.1 built it from the file's time and size, which another photo can share."""
        await self.seed(archive, self.OLD, self.OLD)
        photo_file(SENDER, PHOTO[3], body=b"xyz-photo", mtime=self.OLD)
        url = self.URLS[kind]
        before = (await get(url)).headers
        kept = {"If-None-Match": before["etag"], "If-Modified-Since": before["last-modified"]}
        answer = await get(url, kept, allowed_accounts={1})
        assert (answer.status_code, answer.content) == (200, b"own-photo")

    async def test_an_open_reader_and_one_account_keep_both_validators(self, archive):
        await seed(archive, accounts=(1,))
        photo_file(SENDER, PHOTO[1], mtime=self.OLD)
        for grant in ({}, {"allowed_accounts": {1}}):
            for url in self.URLS.values():
                first = await get(url, **grant)
                assert first.headers["last-modified"] == formatdate(self.OLD, usegmt=True)
                date_only = {"If-Modified-Since": first.headers["last-modified"]}
                assert (await get(url, date_only, **grant)).status_code == 304

    async def test_media_and_thumbnails_are_one_file_for_every_reader(self, archive):
        await seed(archive)
        folder = web_main._media_root / str(GROUP[2])
        folder.mkdir()
        Image.new("RGB", (64, 64), "navy").save(folder / "p.jpg")
        for url in (f"/media/{ref(2)}/3_photo", f"/media/thumb/320/{ref(2)}/3_photo"):
            answers = [await get(url, **grant) for grant in ({}, *(GRANTS[k] for k in GRANTS if k != "account 1"))]
            assert {a.status_code for a in answers} == {200}, url
            assert len({(a.content, a.headers["etag"], a.headers["last-modified"]) for a in answers}) == 1, url

    async def test_photo_routes_answer_get_only(self, archive):
        await self.seed(archive, self.OLD, self.NEW)
        for grant in ({}, {"allowed_accounts": {1}}):
            for url in self.URLS.values():
                assert (await get(url, method="HEAD", **grant)).status_code == 405


async def test_one_reader_after_another_gets_its_own_answer(archive):
    """No server-side copy of a page, a list or a photo link passes between readers."""
    await seed(archive)
    photo_file(SENDER, PHOTO[1])
    photo_file(OTHER, 7001)
    for place, url in places(2).items():
        before = await get(url)
        kept = {
            name: before.headers[header]
            for name, header in (("If-None-Match", "etag"), ("If-Modified-Since", "last-modified"))
            if header in before.headers
        }
        limited = await get(url, kept, allowed_accounts={2})
        assert limited.status_code == 200 and shared_details(body(limited)) == [], place
        after = await get(url)
        if place not in ("json export", "html export"):
            assert after.content == before.content, place


# ============================================================================
# Push
# ============================================================================


@pytest.fixture
async def push(archive, monkeypatch):
    """The real push manager on the real rows, with the network call recorded."""
    await seed(archive)
    manager = PushNotificationManager(
        archive, MagicMock(push_notifications="full", vapid_contact="mailto:t@example.invalid")
    )
    manager._vapid = MagicMock(sign=MagicMock(return_value={}))
    monkeypatch.setattr(web_main, "push_manager", manager)
    async with archive.db_manager.async_session_factory() as session:
        for name, grant in (
            ("open", {}),
            ("account", {"allowed_accounts": "[2]"}),
            ("both", {"allowed_accounts": "[1, 2]"}),
            ("chat", {"allowed_chat_refs": json.dumps([ref(2)])}),
            ("elsewhere", {"allowed_accounts": "[1]"}),
            ("unreadable", {"allowed_accounts": "{"}),
        ):
            session.add(ViewerAccount(username=name, password_hash="h", salt="s", is_active=1))
            session.add(
                PushSubscription(endpoint=f"https://push.example/{name}", p256dh="k", auth="a", username=name, **grant)
            )
        await session.commit()
    sent = {}

    def record(subscription_info, data, **_kwargs):
        assert set(subscription_info) == {"endpoint", "keys"}
        sent[subscription_info["endpoint"].rsplit("/", 1)[1]] = json.loads(data)["body"]

    async def event(account=2, **message):
        sent.clear()
        payload = {"id": 9, "text": "hello", "sender_id": SENDER} | message
        with patch("telegram_archive.web.push.webpush", side_effect=record):
            await web_main.handle_realtime_notification(
                {"type": "new_message", "chat_id": GROUP[account], "account_id": account, "data": {"message": payload}}
            )
        return dict(sent)

    return event


async def test_one_event_gives_each_subscriber_its_own_text(push):
    assert await push() == {
        "open": "Archfirst Archlast: hello",
        "account": "hello",
        "both": "hello",
        "chat": "hello",
    }
    assert await push(account=1) == {
        "open": "Archfirst Archlast: hello",
        "both": "Onefirst Onelast: hello",
        "elsewhere": "Onefirst Onelast: hello",
    }


async def test_reading_the_subscriptions_holds_one_connection_at_a_time(archive, push):
    """A second connection taken while holding the first could drain the pool in a burst of messages."""
    factory, open_now, most = archive.db_manager.async_session_factory, 0, 0

    @asynccontextmanager
    async def counted():
        nonlocal open_now, most
        open_now += 1
        most = max(most, open_now)
        try:
            async with factory() as session:
                yield session
        finally:
            open_now -= 1

    with patch.object(archive.db_manager, "async_session_factory", counted):
        subscriptions = await web_main.push_manager.get_subscriptions(GROUP[2], account_id=2, chat_ref=ref(2))
    assert (len(subscriptions), most) == (4, 1)


async def test_a_name_in_the_event_goes_to_everyone(push):
    assert set((await push(first_name="Livefirst")).values()) == {"Livefirst: hello"}
    assert set((await push(sender_name="Livename")).values()) == {"Livename: hello"}
    assert set((await push(sender_id=None)).values()) == {"hello"}


async def test_a_sender_that_is_no_person_gets_no_name(archive, push):
    """A group posting as itself has a negative id, and a flag is not an id; neither names a private chat."""
    async with archive.db_manager.async_session_factory() as session:
        group = await session.get(Chat, {"account_id": 2, "id": GROUP[2]})
        group.username = "the_group"
        group.first_name = "Groupfirst"
        await session.execute(
            insert(Chat).values(
                account_id=2,
                id=1,
                ref="refone".ljust(22, "x"),
                type="private",
                first_name="Numberone",
                last_synced_message_id=0,
                is_forum=0,
                is_archived=0,
            )
        )
        await session.commit()
    assert set((await push(sender_id=GROUP[2])).values()) == {"hello"}
    assert (await push(sender_id=1))["account"] == "Numberone: hello"
    assert await web_main._account_sender_name(1, 2) == "Numberone"
    assert await web_main._account_sender_name(True, 2) is None


async def test_a_reply_quote_without_an_account_filter_stays_with_its_own_account(archive):
    """Two accounts hold the same chat and ids; each reply quotes its own account's message."""
    await seed(archive, accounts=(1, 3))
    async with archive.db_manager.async_session_factory() as session:
        for account, name, text in ((1, "Quotedone", "from one"), (3, "Quotedthree", "from three")):
            await session.execute(
                insert(Chat).values(
                    account_id=account,
                    id=-1001000000099,
                    ref=f"ref{account}s".ljust(22, "x"),
                    type="group",
                    title="Shared",
                    last_synced_message_id=0,
                    is_forum=0,
                    is_archived=0,
                )
            )
            common = {"account_id": account, "chat_id": -1001000000099, "raw_data": "{}", "is_outgoing": 0}
            for number, extra in (
                (1, {"sender_id": SENDER, "sender_name": name, "text": text, "is_pinned": 0}),
                (2, {"sender_id": OTHER, "text": "answer", "reply_to_msg_id": 1, "is_pinned": 1}),
            ):
                await session.execute(
                    insert(Message).values(
                        **common, id=number, date=WHEN + timedelta(minutes=number * 10 + account), **extra
                    )
                )
        await session.commit()
    expected = {("Quotedone", "from one"), ("Quotedthree", "from three")}
    for source in SenderSource:
        for read in (archive.get_messages_paginated, archive.get_pinned_messages):
            rows = [m for m in await read(-1001000000099, senders=source) if m["reply_to_msg_id"]]
            assert {(m["reply_to_sender_name"], m["reply_to_text"]) for m in rows} == expected
        for minutes, name in ((21, "Quotedone"), (23, "Quotedthree")):
            found = await archive.find_message_by_date_with_joins(
                -1001000000099, WHEN + timedelta(minutes=minutes), senders=source
            )
            assert found["reply_to_sender_name"] == name
