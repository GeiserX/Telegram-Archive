"""Account badges and chat folding: one row per shared chat, named by account.

Since 8.0 several Telegram accounts archive into one database, so the same
channel subscribed from two accounts is two ``chats`` rows with the same id and
different refs — and the chat list showed it twice with nothing to say which
account either copy came from.

8.12 folds those copies and labels them. This file pins the rule, because every
part of it is a decision that can silently go the wrong way:

* A non-private chat several ENTITLED accounts hold is listed once, through its
  LOWEST entitled account. Lowest because the surviving copy owns the ref the
  viewer deep-links and subscribes with, and that ref must not move as messages
  arrive.
* A private chat is NEVER folded. ``chats.id`` is the other party's user id
  there, so the two rows are two different conversations that merely collide on
  an id — merging them would invent a thread.
* Folding sees only what the principal may see. A viewer entitled to account 2
  alone keeps account 2's copy and a single-element ``accounts`` list: nothing
  of its view may depend on a row it has no right to.
* ``total`` and ``has_more`` count folded rows. Counting the unfolded ones
  promises pages that do not exist.
* ``/api/accounts`` answers id and label and nothing else. The third column on
  that table, ``telegram_user_id``, is PII.

The adapter half runs on ``real_adapter``, so the fold predicate is compiled and
executed by SQLite AND PostgreSQL rather than asserted against a mock.
"""

import json
import os
import re
import tempfile
from datetime import datetime, timedelta

import pytest

pytest.importorskip("fastapi")
pytest.importorskip("httpx")

os.environ.setdefault("BACKUP_PATH", tempfile.mkdtemp(prefix="ta_test_badges_"))

from httpx import ASGITransport, AsyncClient
from sqlalchemy import text

from telegram_archive.db.adapter import ChatScope, SenderSource
from telegram_archive.web import main as web_main

BASE = datetime(2026, 3, 1, 10, 0, 0)

UNRESTRICTED = ChatScope.build()
ONLY_ACCOUNT_1 = ChatScope.build(accounts={1})
ONLY_ACCOUNT_2 = ChatScope.build(accounts={2})
ACCOUNTS_1_AND_2 = ChatScope.build(accounts={1, 2})

# A channel and a legacy group, each archived by BOTH accounts, plus a private
# chat whose id collides across accounts and a channel only account 2 has. The
# ids are distinctive so an assertion failure is unambiguous.
SHARED_CHANNEL = -1008100001
SHARED_GROUP = -8100002
COLLIDING_PRIVATE = 810000003
ACCOUNT_2_ONLY = -1008100004

UNIVERSE = [
    (1, SHARED_CHANNEL, "channel", "badgeRefA1chan0000001"),
    (2, SHARED_CHANNEL, "channel", "badgeRefA2chan0000001"),
    (1, SHARED_GROUP, "group", "badgeRefA1grp00000002"),
    (2, SHARED_GROUP, "group", "badgeRefA2grp00000002"),
    (1, COLLIDING_PRIVATE, "private", "badgeRefA1priv0000003"),
    (2, COLLIDING_PRIVATE, "private", "badgeRefA2priv0000003"),
    (2, ACCOUNT_2_ONLY, "channel", "badgeRefA2chan0000004"),
]


async def seed_universe(adapter) -> None:
    """Seed the chat rows above with pinned refs and one message each."""
    for index, (account_id, chat_id, chat_type, _ref) in enumerate(UNIVERSE):
        await adapter.upsert_chat(
            {"id": chat_id, "type": chat_type, "title": f"badge fixture {chat_id}"}, account_id=account_id
        )
        await adapter.insert_message(
            {
                "id": 5000 + index,
                "chat_id": chat_id,
                "sender_id": 4242,
                "date": BASE + timedelta(minutes=index),
                "text": "badge fixture message",
                "raw_data": {},
            },
            account_id=account_id,
        )
    # upsert_chat mints a random ref; pin them so the assertions can name refs.
    async with adapter.db_manager.async_session_factory() as session:
        for account_id, chat_id, _type, ref in UNIVERSE:
            await session.execute(
                text("UPDATE chats SET ref = :ref WHERE account_id = :a AND id = :c"),
                {"ref": ref, "a": account_id, "c": chat_id},
            )
        await session.commit()


@pytest.fixture
async def seeded_adapter(real_adapter):
    await seed_universe(real_adapter)
    return real_adapter


def keyed(rows) -> dict[int, dict]:
    """Rows by chat id — only valid where no id appears twice."""
    return {row["id"]: row for row in rows}


# ============================================================================
# The fold rule, compiled and executed by both backends
# ============================================================================


class TestFolding:
    async def test_shared_channel_and_group_fold_to_the_lowest_entitled_account(self, seeded_adapter):
        """Both non-private types fold, and the copy that survives is account 1's."""
        rows = await seeded_adapter.get_all_chats(scope=ACCOUNTS_1_AND_2, fold_shared=True)
        by_id = keyed([row for row in rows if row["type"] != "private"])

        assert by_id[SHARED_CHANNEL]["account_id"] == 1
        assert by_id[SHARED_CHANNEL]["ref"] == "badgeRefA1chan0000001"
        assert by_id[SHARED_CHANNEL]["accounts"] == [1, 2]

        assert by_id[SHARED_GROUP]["account_id"] == 1
        assert by_id[SHARED_GROUP]["ref"] == "badgeRefA1grp00000002"
        assert by_id[SHARED_GROUP]["accounts"] == [1, 2]

        # The chat only one account holds is untouched and says so.
        assert by_id[ACCOUNT_2_ONLY]["account_id"] == 2
        assert by_id[ACCOUNT_2_ONLY]["accounts"] == [2]

    async def test_private_chats_with_the_same_id_are_never_folded(self, seeded_adapter):
        """Two accounts' conversations with the same person stay two conversations."""
        rows = await seeded_adapter.get_all_chats(scope=ACCOUNTS_1_AND_2, fold_shared=True)
        privates = [row for row in rows if row["type"] == "private"]

        assert len(privates) == 2
        assert sorted(row["account_id"] for row in privates) == [1, 2]
        assert sorted(row["ref"] for row in privates) == ["badgeRefA1priv0000003", "badgeRefA2priv0000003"]
        # Each names ONLY its own account: the other copy is a different chat.
        assert {row["account_id"]: row["accounts"] for row in privates} == {1: [1], 2: [2]}

    async def test_a_private_chat_never_folds_behind_a_non_private_one(self, real_adapter):
        """The rule is "this row is private", not "the other row is private".

        The inner half of the predicate already refuses to fold behind a
        private copy. The outer half is what protects a private chat from
        being folded away by a NON-private chat that happens to carry the same
        id in a lower account — the one arrangement where the two halves
        disagree, and the reason the outer clause exists.
        """
        collision = 810009999
        await real_adapter.upsert_chat({"id": collision, "type": "group", "title": "group copy"}, account_id=1)
        await real_adapter.upsert_chat({"id": collision, "type": "private", "title": "dm copy"}, account_id=2)

        rows = await real_adapter.get_all_chats(scope=ACCOUNTS_1_AND_2, fold_shared=True)

        assert sorted((row["account_id"], row["type"]) for row in rows) == [(1, "group"), (2, "private")]
        # The private row names its own account, never the group's.
        assert next(row for row in rows if row["type"] == "private")["accounts"] == [2]

    async def test_an_account_2_viewer_sees_its_own_copies_and_one_badge(self, seeded_adapter):
        """Nothing a restricted viewer sees may depend on a row it may not see."""
        rows = await seeded_adapter.get_all_chats(scope=ONLY_ACCOUNT_2, fold_shared=True)

        assert {row["account_id"] for row in rows} == {2}
        assert all(row["accounts"] == [2] for row in rows)
        # Same rows it saw before folding existed, and the same count.
        unfolded = await seeded_adapter.get_all_chats(scope=ONLY_ACCOUNT_2)
        assert sorted(row["ref"] for row in rows) == sorted(row["ref"] for row in unfolded)

    async def test_an_account_1_viewer_sees_only_its_own_accounts_badge(self, seeded_adapter):
        rows = await seeded_adapter.get_all_chats(scope=ONLY_ACCOUNT_1, fold_shared=True)
        assert all(row["accounts"] == [1] for row in rows)
        assert ACCOUNT_2_ONLY not in {row["id"] for row in rows}

    async def test_a_ref_grant_naming_only_the_higher_copy_keeps_it(self, seeded_adapter):
        """The fold may only hide behind a copy the grant actually reaches.

        A viewer granted account 2's copy of the shared channel and nothing
        else must still see it. Account 1's copy is lower, but it is not in
        this viewer's scope, so it cannot be what the chat folds into.
        """
        scope = ChatScope.build(refs={"badgeRefA2chan0000001"})
        rows = await seeded_adapter.get_all_chats(scope=scope, fold_shared=True)

        assert len(rows) == 1
        assert rows[0]["ref"] == "badgeRefA2chan0000001"
        assert rows[0]["accounts"] == [2]

    async def test_unfolded_reads_are_untouched(self, seeded_adapter):
        """The admin chat picker still gets every copy, with no accounts field."""
        rows = await seeded_adapter.get_all_chats()
        assert len(rows) == len(UNIVERSE)
        assert all("accounts" not in row for row in rows)


class TestSenderAccountLabelling:
    """Which of the archive's own identities spoke, in a chat shown once.

    A group both accounts hold is displayed through one copy, so without this
    the other account's messages read as an ordinary participant's and the
    displayed copy's own read as the only outgoing ones. Nothing on the wire
    says which identity spoke.
    """

    OWNER_ONE = 700000901
    OWNER_TWO = 700000902
    OUTSIDER = 700000903

    async def seed_two_owners(self, adapter) -> None:
        """Two logged-in accounts, and one group each of them archived."""
        await seed_accounts(adapter, [(1, "first", self.OWNER_ONE), (2, "second", self.OWNER_TWO)])
        for index, (account_id, sender_id) in enumerate([(1, self.OWNER_ONE), (2, self.OWNER_TWO), (1, self.OUTSIDER)]):
            await adapter.upsert_chat(
                {"id": SHARED_GROUP, "type": "group", "title": "shared group"}, account_id=account_id
            )
            await adapter.insert_message(
                {
                    "id": 7100 + index,
                    "chat_id": SHARED_GROUP,
                    "sender_id": sender_id,
                    "date": BASE + timedelta(minutes=index),
                    "text": "who said this",
                    "raw_data": {},
                },
                account_id=account_id,
            )

    async def test_each_account_s_own_messages_name_their_account(self, real_adapter):
        await self.seed_two_owners(real_adapter)

        from_one = await real_adapter.get_messages_paginated(SHARED_GROUP, account_id=1, senders=SenderSource.ARCHIVE)
        from_two = await real_adapter.get_messages_paginated(SHARED_GROUP, account_id=2, senders=SenderSource.ARCHIVE)

        by_id = {row["id"]: row["sender_account_id"] for row in from_one + from_two}
        assert by_id[7100] == 1  # the first account speaking
        assert by_id[7101] == 2  # the second account speaking
        assert by_id[7102] is None  # anybody else

    async def test_a_restricted_viewer_gets_the_field_on_its_own_copy(self, real_adapter):
        """The field is derived from the sender, not from the reader's grant."""
        await self.seed_two_owners(real_adapter)

        rows = await real_adapter.get_messages_paginated(SHARED_GROUP, account_id=2, senders=SenderSource.ARCHIVE)

        assert [row["sender_account_id"] for row in rows] == [2]

    async def test_an_account_that_never_logged_in_labels_nothing(self, real_adapter):
        """telegram_user_id is NULL until first login, and NULL matches no sender."""
        await seed_accounts(real_adapter, [(1, "first", None)])
        await real_adapter.upsert_chat({"id": SHARED_GROUP, "type": "group", "title": "g"}, account_id=1)
        await real_adapter.insert_message(
            {
                "id": 7200,
                "chat_id": SHARED_GROUP,
                "sender_id": self.OWNER_ONE,
                "date": BASE,
                "text": "hello",
                "raw_data": {},
            },
            account_id=1,
        )

        rows = await real_adapter.get_messages_paginated(SHARED_GROUP, account_id=1, senders=SenderSource.ARCHIVE)

        assert rows[0]["sender_account_id"] is None

    async def test_pinned_and_by_date_reads_carry_it_too(self, real_adapter):
        """Every surface that renders a bubble has to answer the same question."""
        await self.seed_two_owners(real_adapter)
        await real_adapter.sync_pinned_messages(SHARED_GROUP, [7101], account_id=2)

        pinned = await real_adapter.get_pinned_messages(SHARED_GROUP, account_id=2, senders=SenderSource.ARCHIVE)
        by_date = await real_adapter.find_message_by_date_with_joins(
            SHARED_GROUP, BASE + timedelta(minutes=1), account_id=2, senders=SenderSource.ARCHIVE
        )

        assert [row["sender_account_id"] for row in pinned] == [2]
        assert by_date["sender_account_id"] == 2

    async def test_search_hits_name_the_account_without_leaking_the_sender_id(self, real_adapter):
        """The id the label is derived from must not ride along with it."""
        await self.seed_two_owners(real_adapter)

        payload = await real_adapter.search_messages_global("said", scope=UNRESTRICTED)

        assert payload["results"], "the fixture message must be findable"
        assert {row["sender_account_id"] for row in payload["results"]} == {1, 2, None}
        assert all("sender_id" not in row for row in payload["results"])

    async def test_tag_hits_name_the_account_without_leaking_the_sender_id(self, real_adapter):
        await self.seed_two_owners(real_adapter)
        await real_adapter.insert_message(
            {
                "id": 7300,
                "chat_id": SHARED_GROUP,
                "sender_id": self.OWNER_TWO,
                "date": BASE + timedelta(minutes=9),
                "text": "tagged #quokka here",
                "raw_data": {},
            },
            account_id=2,
        )

        payload = await real_adapter.search_messages_by_tag("#quokka", scope=UNRESTRICTED)

        assert [row["sender_account_id"] for row in payload["results"]] == [2]
        assert all("sender_id" not in row for row in payload["results"])

    async def test_the_owner_map_is_read_once_not_once_per_message(self, real_adapter):
        """A query per row is the shape this exists to avoid."""
        await self.seed_two_owners(real_adapter)
        # Warm the cache, then count reads across a second page.
        await real_adapter._account_owner_ids()
        reads = 0
        original = real_adapter._account_owner_ids

        async def counted():
            nonlocal reads
            reads += 1
            return await original()

        real_adapter._account_owner_ids = counted
        rows = await real_adapter.get_messages_paginated(SHARED_GROUP, account_id=1, senders=SenderSource.ARCHIVE)
        real_adapter._account_owner_ids = original

        assert len(rows) == 2  # the fixture put two messages under account 1
        assert reads == 1


class TestPagingIsStableAcrossAccounts:
    async def test_two_accounts_copies_of_one_private_chat_have_a_defined_order(self, real_adapter):
        """Nothing in the chat list may be left for the planner to decide.

        The list orders by last message date and breaks ties on the chat id.
        Both are equal for two message-less copies of the same private chat,
        because the primary key is ``(account_id, id)`` — so before 8.12 that
        pair had no specified order at all, and LIMIT/OFFSET was free to split
        the tie group differently on each page, repeating one row and losing
        the other. That is a latent nondeterminism, not a reproducible symptom,
        so what this asserts is the rule that removes it: the account is the
        last tiebreaker, descending, so the higher account comes first.

        Asserted rather than paged for exactly that reason. Both engines happen
        to return this tie group in insertion order today, so a paging test
        would stay green with the tiebreaker deleted — and a check that cannot
        fail is not a check. This one goes red: insertion order puts account 1
        first, the rule puts account 2 first.
        """
        for account_id in (1, 2):
            await real_adapter.upsert_chat(
                {"id": COLLIDING_PRIVATE, "type": "private", "title": "same person"}, account_id=account_id
            )

        rows = await real_adapter.get_all_chats(fold_shared=True)

        assert [row["account_id"] for row in rows] == [2, 1]

    async def test_the_tie_group_still_pages_one_row_at_a_time(self, real_adapter):
        """The end-to-end shape of the rule above: three chats, three pages, no repeats."""
        for account_id in (1, 2):
            await real_adapter.upsert_chat(
                {"id": COLLIDING_PRIVATE, "type": "private", "title": "same person"}, account_id=account_id
            )
        await real_adapter.upsert_chat({"id": 810007777, "type": "group", "title": "other"}, account_id=1)

        seen = []
        for offset in range(3):
            page = await real_adapter.get_all_chats(limit=1, offset=offset, fold_shared=True)
            seen.extend(row["ref"] for row in page)

        assert len(seen) == len(set(seen)) == 3


class TestCountAgreesWithTheRows:
    @pytest.mark.parametrize(
        "scope",
        [UNRESTRICTED, ONLY_ACCOUNT_1, ONLY_ACCOUNT_2, ACCOUNTS_1_AND_2],
        ids=["unrestricted", "account-1", "account-2", "accounts-1-2"],
    )
    async def test_count_matches_the_folded_page(self, seeded_adapter, scope):
        rows = await seeded_adapter.get_all_chats(scope=scope, fold_shared=True)
        total = await seeded_adapter.get_chat_count(scope=scope, fold_shared=True)
        assert total == len(rows)

    async def test_the_unfolded_count_is_larger(self, seeded_adapter):
        """Positive control: the count really does change when folding is on."""
        folded = await seeded_adapter.get_chat_count(scope=ACCOUNTS_1_AND_2, fold_shared=True)
        unfolded = await seeded_adapter.get_chat_count(scope=ACCOUNTS_1_AND_2)
        assert unfolded == len(UNIVERSE)
        assert folded == unfolded - 2  # the channel copy and the group copy


class TestGlobalSearchDedupe:
    async def test_a_shared_channel_answers_once_through_the_displayed_copy(self, seeded_adapter):
        """Both copies hold the same channel message; a search must return one.

        And it must be the copy the chat list shows, because that is the only
        ``chat_ref`` whose row the sidebar has.
        """
        for account_id in (1, 2):
            await seeded_adapter.insert_message(
                {
                    "id": 6001,
                    "chat_id": SHARED_CHANNEL,
                    "sender_id": 4242,
                    "date": BASE + timedelta(hours=1),
                    "text": "quokka announcement",
                    "raw_data": {},
                },
                account_id=account_id,
            )

        both = await seeded_adapter.search_messages_global("quokka", scope=UNRESTRICTED)
        assert len(both["results"]) == 2  # positive control: the duplicate is real

        folded = await seeded_adapter.search_messages_global("quokka", scope=UNRESTRICTED, fold_shared=True)
        assert len(folded["results"]) == 1
        assert folded["results"][0]["chat_ref"] == "badgeRefA1chan0000001"

    async def test_private_chats_are_not_deduped_by_search(self, seeded_adapter):
        """Two accounts' conversations with the same person are two results."""
        for account_id in (1, 2):
            await seeded_adapter.insert_message(
                {
                    "id": 6002,
                    "chat_id": COLLIDING_PRIVATE,
                    "sender_id": 4242,
                    "date": BASE + timedelta(hours=2),
                    "text": "wombat plans",
                    "raw_data": {},
                },
                account_id=account_id,
            )

        folded = await seeded_adapter.search_messages_global("wombat", scope=UNRESTRICTED, fold_shared=True)
        assert len(folded["results"]) == 2
        assert sorted(row["chat_ref"] for row in folded["results"]) == [
            "badgeRefA1priv0000003",
            "badgeRefA2priv0000003",
        ]


# ============================================================================
# The routes
# ============================================================================


@pytest.fixture
async def app_on(real_adapter):
    """Point the real FastAPI app at a real adapter, and put it back afterwards."""
    saved = (
        web_main.db,
        web_main.AUTH_ENABLED,
        web_main.ALLOW_ANONYMOUS_VIEWER,
        web_main.config.display_chat_ids,
    )
    web_main.db = real_adapter
    web_main.AUTH_ENABLED = False
    web_main.ALLOW_ANONYMOUS_VIEWER = True
    web_main.config.display_chat_ids = set()
    try:
        yield real_adapter
    finally:
        web_main.app.dependency_overrides.clear()
        (
            web_main.db,
            web_main.AUTH_ENABLED,
            web_main.ALLOW_ANONYMOUS_VIEWER,
            web_main.config.display_chat_ids,
        ) = saved


def as_principal(**fields) -> None:
    """Run the next requests as a specific principal."""
    user = web_main.UserContext(username="badge-test", role=fields.pop("role", "viewer"), **fields)
    web_main.app.dependency_overrides[web_main.require_auth] = lambda: user
    web_main.app.dependency_overrides[web_main.require_master] = lambda: user


def client() -> AsyncClient:
    return AsyncClient(transport=ASGITransport(app=web_main.app), base_url="http://test")


async def seed_accounts(adapter, rows: list[tuple[int, str | None, int | None]]) -> None:
    """Insert ``accounts`` rows directly — labels and (unused) telegram user ids."""
    async with adapter.db_manager.async_session_factory() as session:
        for account_id, label, telegram_user_id in rows:
            await session.execute(
                text("INSERT INTO accounts (id, label, telegram_user_id) VALUES (:id, :label, :telegram_user_id)"),
                {"id": account_id, "label": label, "telegram_user_id": telegram_user_id},
            )
        await session.commit()


class TestAccountsEndpoint:
    async def test_lists_id_and_label_and_never_the_telegram_user_id(self, app_on):
        await seed_accounts(app_on, [(1, "first", 555000111), (2, "second", 555000222)])
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            resp = await http.get("/api/accounts")

        assert resp.status_code == 200
        assert resp.json() == {"accounts": [{"id": 1, "label": "first"}, {"id": 2, "label": "second"}]}
        # The PII column must not reach the wire under ANY key name.
        assert "555000111" not in resp.text
        assert "telegram_user_id" not in resp.text

    async def test_a_null_label_falls_back_to_the_account_id(self, app_on):
        await seed_accounts(app_on, [(1, None, None)])
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            resp = await http.get("/api/accounts")

        assert resp.json() == {"accounts": [{"id": 1, "label": "account 1"}]}

    async def test_the_account_grant_narrows_the_list(self, app_on):
        await seed_accounts(app_on, [(1, "first", None), (2, "second", None), (3, "third", None)])
        as_principal(allowed_accounts={2})

        async with client() as http:
            resp = await http.get("/api/accounts")

        assert resp.json() == {"accounts": [{"id": 2, "label": "second"}]}

    async def test_a_ref_grant_hides_the_accounts_it_has_no_chat_in(self, app_on):
        """A share token must not learn the name of every identity in the archive.

        Tokens carry a ref grant and no account grant, so without this the
        outsider holding one chat's link would be handed every account label —
        and an operator names accounts after people.
        """
        await seed_universe(app_on)
        await seed_accounts(app_on, [(1, "first", None), (2, "second", None)])
        as_principal(role="token", allowed_chat_refs={"badgeRefA2chan0000004"})

        async with client() as http:
            resp = await http.get("/api/accounts")

        assert resp.json() == {"accounts": [{"id": 2, "label": "second"}]}
        assert "first" not in resp.text

    async def test_display_chat_ids_does_not_narrow_the_list(self, app_on):
        """The operator's own filter must not empty the admin grant editor."""
        await seed_universe(app_on)
        await seed_accounts(app_on, [(1, "first", None), (2, "second", None)])
        web_main.config.display_chat_ids = {ACCOUNT_2_ONLY}
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            resp = await http.get("/api/accounts")

        assert resp.json() == {"accounts": [{"id": 1, "label": "first"}, {"id": 2, "label": "second"}]}

    async def test_an_empty_grant_lists_nothing(self, app_on):
        """The empty grant denies here exactly as it denies in the chat list."""
        await seed_accounts(app_on, [(1, "first", None), (2, "second", None)])
        as_principal(allowed_accounts=set())

        async with client() as http:
            resp = await http.get("/api/accounts")

        assert resp.json() == {"accounts": []}


class TestChatByRefErrors:
    async def test_a_badge_lookup_failure_answers_like_the_chat_read(self, app_on):
        """Both reads answer one response, so both fail the same way.

        A degraded badge alongside a 200 would mean the same database fault
        produced two different outcomes in one handler depending on which of
        its two reads hit it.
        """
        await seed_universe(app_on)
        as_principal(role="master", allowed_accounts=None)

        async def refuse(*args, **kwargs):
            raise ConnectionRefusedError("no database")

        app_on.get_chat_account_ids = refuse
        async with client() as http:
            resp = await http.get("/api/chats/badgeRefA1chan0000001")

        assert resp.status_code == 503


class TestChatsEndpointFolds:
    async def test_total_and_has_more_describe_the_folded_rows(self, app_on):
        await seed_universe(app_on)
        await seed_accounts(app_on, [(1, "one", None), (2, "two", None)])
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            first = (await http.get("/api/chats?limit=3&offset=0")).json()
            second = (await http.get("/api/chats?limit=3&offset=3")).json()

        # 7 rows in the universe, 2 folded away.
        assert first["total"] == 5
        assert first["has_more"] is True
        assert len(first["chats"]) == 3
        assert second["has_more"] is False
        assert len(second["chats"]) == 2

        refs = [row["ref"] for row in first["chats"] + second["chats"]]
        assert len(refs) == len(set(refs)) == 5
        assert "badgeRefA2chan0000001" not in refs  # the hidden channel copy
        assert "badgeRefA2grp00000002" not in refs  # the hidden group copy

    async def test_every_row_carries_its_accounts(self, app_on):
        await seed_universe(app_on)
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            rows = (await http.get("/api/chats?limit=50")).json()["chats"]

        by_ref = {row["ref"]: row["accounts"] for row in rows}
        assert by_ref["badgeRefA1chan0000001"] == [1, 2]
        assert by_ref["badgeRefA1grp00000002"] == [1, 2]
        assert by_ref["badgeRefA2chan0000004"] == [2]
        assert by_ref["badgeRefA1priv0000003"] == [1]
        assert by_ref["badgeRefA2priv0000003"] == [2]

    async def test_a_single_account_viewer_sees_what_it_saw_before(self, app_on):
        await seed_universe(app_on)
        as_principal(allowed_accounts={2})

        async with client() as http:
            payload = (await http.get("/api/chats?limit=50")).json()

        assert payload["total"] == 4
        assert {row["account_id"] for row in payload["chats"]} == {2}
        assert all(row["accounts"] == [row["account_id"]] for row in payload["chats"])

    async def test_the_archived_badge_matches_the_archived_list(self, app_on):
        """A badge that counts unfolded rows promises chats the list cannot show."""
        await seed_universe(app_on)
        async with app_on.db_manager.async_session_factory() as session:
            # Archive BOTH copies of the shared channel and the account-2 channel.
            await session.execute(
                text("UPDATE chats SET is_archived = 1 WHERE id IN (:shared, :only2)"),
                {"shared": SHARED_CHANNEL, "only2": ACCOUNT_2_ONLY},
            )
            await session.commit()
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            badge = (await http.get("/api/archived/count")).json()["count"]
            listed = (await http.get("/api/chats?archived=true&limit=50")).json()

        assert badge == listed["total"] == len(listed["chats"]) == 2

    async def test_the_admin_chat_picker_still_lists_every_copy(self, app_on):
        """It edits per-copy grants, so folding there would hide grantable rows."""
        await seed_universe(app_on)
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            rows = (await http.get("/api/admin/chats")).json()["chats"]

        assert len(rows) == len(UNIVERSE)
        assert "badgeRefA2chan0000001" in {row["ref"] for row in rows}


class TestAdminAccountGrantRoundTrip:
    async def test_create_and_update_round_trip_allowed_accounts(self, app_on):
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            created = await http.post(
                "/api/admin/viewers",
                json={
                    "username": "badge-viewer",
                    "password": "viewer@test/value",
                    "allowed_accounts": [2, 1],
                },
            )
            assert created.status_code == 200
            # Stored sorted, so the grant reads the same however it was sent.
            assert created.json()["allowed_accounts"] == [1, 2]
            viewer_id = created.json()["id"]

            listed = (await http.get("/api/admin/viewers")).json()["viewers"]
            assert [v["allowed_accounts"] for v in listed if v["id"] == viewer_id] == [[1, 2]]

            narrowed = await http.put(f"/api/admin/viewers/{viewer_id}", json={"allowed_accounts": [2]})
            assert narrowed.status_code == 200
            assert narrowed.json()["allowed_accounts"] == [2]

            widened = await http.put(f"/api/admin/viewers/{viewer_id}", json={"allowed_accounts": None})
            assert widened.status_code == 200
            assert widened.json()["allowed_accounts"] is None

            denied = await http.put(f"/api/admin/viewers/{viewer_id}", json={"allowed_accounts": []})
            assert denied.status_code == 200
            # [] is a real grant meaning "nothing", never "unset".
            assert denied.json()["allowed_accounts"] == []

    async def test_the_partial_put_leaves_the_chat_grant_alone(self, app_on):
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            created = await http.post(
                "/api/admin/viewers",
                json={
                    "username": "badge-viewer-2",
                    "password": "viewer@test/value",
                    "allowed_chat_refs": ["badgeRefA1chan0000001"],
                },
            )
            viewer_id = created.json()["id"]
            updated = await http.put(f"/api/admin/viewers/{viewer_id}", json={"allowed_accounts": [1]})

        assert updated.json()["allowed_chat_refs"] == ["badgeRefA1chan0000001"]
        assert updated.json()["allowed_accounts"] == [1]

    async def test_a_stored_account_grant_reaches_the_session(self, app_on):
        """The round trip is only worth anything if the stored grant is read back."""
        as_principal(role="master", allowed_accounts=None)

        async with client() as http:
            created = await http.post(
                "/api/admin/viewers",
                json={
                    "username": "badge-viewer-3",
                    "password": "viewer@test/value",
                    "allowed_accounts": [2],
                },
            )
        row = await app_on.get_viewer_account(created.json()["id"])
        assert json.loads(row["allowed_accounts"]) == [2]
        accounts, _refs = web_main._grants_from_row(row)
        assert accounts == {2}


def _element_at(html: str, start: int, tag: str) -> str:
    depth, index = 0, start
    while True:
        opening = html.find("<" + tag, index)
        closing = html.find("</" + tag + ">", index)
        if opening != -1 and opening < closing:
            depth, index = depth + 1, opening + len(tag) + 1
            continue
        depth, index = depth - 1, closing + len(tag) + 3
        if depth == 0:
            return html[start:index]


def test_message_search_hits_carry_the_account_badge() -> None:
    """#996: with several accounts, a message hit names the account it came from.

    The badge markup is lifted from the shipped hit row and rendered with the
    real Vue compiler: two hits in same-titled chats of accounts 1 and 2 read
    "Account A" and "Account B"; a single-account archive shows no badge.
    """
    from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function
    from test_linked_message_frontend import _VUE_RUNTIME
    from test_sidebar_status_frontend import _run_node_output

    html = INDEX_HTML.read_text(encoding="utf-8")
    row = _element_at(html, html.index('<div v-for="(row, index) in messageSearch.results"'), "div")
    found = re.search(r'class="account-tag[" ]', row)
    assert found, "the message-hit row has no account badge"
    at = found.start()
    badge = _element_at(row, row.rindex("<span", 0, at), "span")
    assert "row.chat.account_id" in badge
    script = (
        _VUE_RUNTIME
        + """
const t = (key, params = {}) => key.replace(/\\{(\\w+)\\}/g, (_, name) => String(params[name]));
const ref = (value) => ({ value });
const computed = (get) => ({ get value() { return get() } });
const accountList = ref([]);
const accountLabels = ref({ 1: 'Account A', 2: 'Account B' });
"""
        + "\n".join(
            "const " + line
            for line in (
                "multiAccount = computed(() => accountList.value.length > 1)",
                "accountLabel = (id) => accountLabels.value[id] || t('account {id}', { id })",
                "ACCOUNT_TAG_ORDER = [5, 3, 2, 1, 4, 6, 0]",
            )
        )
        + "\n"
        + _extract_const_arrow_function(html, "accountTagStyle", asynchronous=False)
        + """
const hits = [{ chat: { ref: 'a', account_id: 1 } }, { chat: { ref: 'b', account_id: '2' } }, { chat: { ref: 'c' } }];
const render = () => hits.map((row) => {
    const root = mount(BADGE, () => ({ row, t, multiAccount: multiAccount.value, accountLabel, accountTagStyle }));
    return walk(root).filter((n) => n.tag === 'span').map((n) => [(n.text || n.children.map((c) => c.text).join('')).trim(), n.props.style && n.props.style['--tag']]);
});
const single = render();
accountList.value = [{ id: 1 }, { id: 2 }];
console.log(JSON.stringify({ single, multi: render() }));
"""
    ).replace("BADGE", json.dumps(badge))
    out = json.loads(_run_node_output(script))
    assert out["single"] == [[], [], []], "a single-account archive shows a badge on search hits"
    assert out["multi"] == [
        [["Account A", "var(--tg-tag-5)"]],
        [["Account B", "var(--tg-tag-3)"]],
        [],
    ]


def test_a_chat_row_held_by_three_accounts_keeps_one_readable_badge() -> None:
    """#999: on a 360px phone, three badges in 40% of the line cut to two letters.

    The row's chips span is rendered from the shipped markup with the real Vue
    compiler. A chat that several accounts hold shows its first account's badge
    whole and a "+N" count; the other names stay in the tooltip and for screen
    readers. The chat header and the info panel still list every account.
    """
    from test_frontend_audit_fixes import INDEX_HTML
    from test_linked_message_frontend import _VUE_RUNTIME
    from test_sidebar_status_frontend import _run_node_output

    html = INDEX_HTML.read_text(encoding="utf-8")
    chips = _element_at(
        html, html.index('<span v-if="multiAccount && chatAccountLabels(chat).length" class="chat-row-chips"'), "span"
    )
    script = (
        _VUE_RUNTIME
        + """
const t = (key, params = {}) => key.replace(/\\{(\\w+)\\}/g, (_, name) => String(params[name]));
const accountLabels = { value: { 1: 'Work', 2: 'Family', 3: 'Phone' } };
const accountLabel = (id) => accountLabels.value[id] || t('account {id}', { id });
const accountTagStyle = (id) => ({ '--tag': 'var(--tg-tag-' + id + ')' });
"""
        + html[
            html.index("const chatAccountLabels = (chat) =>") : html.index(
                "\n                // ", html.index("const chatAccountLabels")
            )
        ]
        + """
const render = (accounts) => {
    const root = mount(CHIPS, () => ({ chat: { accounts }, t, multiAccount: true, chatAccountLabels, accountLabel, accountTagStyle }));
    const spans = walk(root).filter((n) => n.tag === 'span' && n !== root.children[0]);
    const text = (n) => (n.text || n.children.map((c) => c.text || '').join('')).trim();
    return {
        shown: spans.filter((n) => !String(n.props.class || '').includes('sr-only')).map(text),
        spoken: spans.filter((n) => String(n.props.class || '').includes('sr-only')).map(text),
        title: root.children[0].props.title || null,
    };
};
console.log(JSON.stringify([render([1, 2, 3]), render([1, 2]), render([2])]));
"""
    ).replace("CHIPS", json.dumps(chips))
    three, two, one = json.loads(_run_node_output(script))
    assert three["shown"] == ["Work", "+2"], "a chat held by three accounts cuts every badge to a stub"
    assert three["spoken"] == ["Family, Phone"]
    assert three["title"] == "Work, Family, Phone"
    assert two["shown"] == ["Work", "+1"]
    assert one == {"shown": ["Family"], "spoken": [], "title": "Family"}
