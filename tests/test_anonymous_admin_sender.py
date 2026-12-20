"""An anonymous group admin's message is archived with the group as its sender (#862).

Telethon derives ``sender_id`` from ``from_id``. Without a ``from_id`` it uses
the peer only for a channel post or an incoming private message. An anonymous
group admin's message has no ``from_id``, so Telethon leaves ``sender_id``
None, and the archive used to store a row with no sender. Telegram shows the
group itself as the sender. These tests build real Telethon messages, so they
also pin the Telethon behaviour the fix relies on.
"""

import asyncio
import unittest
from datetime import datetime
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock

from telethon import events
from telethon.tl.types import Message, PeerChannel, PeerChat, PeerUser
from telethon.utils import get_peer_id
from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node
from test_listener_extended import _make_listener_with_handlers

from telegram_archive.message_utils import archived_sender
from telegram_archive.telegram_backup import TelegramBackup

GROUP = PeerChannel(1234567890)
GROUP_ID = get_peer_id(GROUP)  # the marked id the archive stores, -100...
BASIC_GROUP = PeerChat(4242)
BASIC_GROUP_ID = get_peer_id(BASIC_GROUP)
USER = PeerUser(555)
DATE = datetime(2026, 1, 2, 3, 4, 5)


def _message(peer, *, from_id=None, post=False, out=False, post_author=None, chat=None):
    message = Message(
        id=10,
        peer_id=peer,
        date=DATE,
        message="hello",
        from_id=from_id,
        post=post,
        out=out,
        post_author=post_author,
    )
    message._chat = chat
    return message


class TestTelethonLeavesTheSenderEmpty(unittest.TestCase):
    """The premise of the fix, checked against the installed Telethon."""

    def test_a_group_message_without_from_id_has_no_sender(self):
        self.assertIsNone(_message(GROUP).sender_id)
        self.assertIsNone(_message(BASIC_GROUP).sender_id)

    def test_a_message_sent_as_a_channel_already_names_it(self):
        channel = PeerChannel(99)
        self.assertEqual(_message(GROUP, from_id=channel).sender_id, get_peer_id(channel))


class TestArchivedSender(unittest.TestCase):
    def test_an_anonymous_admin_is_archived_as_the_group(self):
        group = SimpleNamespace(title="Test Group")
        message = _message(GROUP, post_author="Admin Title", chat=group)
        self.assertEqual(archived_sender(message, GROUP_ID, None), (GROUP_ID, "Test Group"))

    def test_a_basic_group_works_the_same_way(self):
        message = _message(BASIC_GROUP, chat=SimpleNamespace(title="Test Group"))
        self.assertEqual(archived_sender(message, BASIC_GROUP_ID, None), (BASIC_GROUP_ID, "Test Group"))

    def test_without_the_chat_entity_only_the_id_is_known(self):
        self.assertEqual(archived_sender(_message(GROUP), GROUP_ID, None), (GROUP_ID, None))

    def test_a_chat_entity_the_caller_holds_names_the_group(self):
        message = _message(GROUP)
        group = SimpleNamespace(title="Test Group")
        self.assertEqual(archived_sender(message, GROUP_ID, None, group), (GROUP_ID, "Test Group"))

    def test_a_known_sender_is_kept(self):
        member = SimpleNamespace(first_name="Sample", last_name="Member")
        message = _message(GROUP, from_id=PeerUser(777), chat=SimpleNamespace(title="Test Group"))
        self.assertEqual(archived_sender(message, GROUP_ID, member), (777, "Sample Member"))

    def test_a_message_sent_as_a_channel_keeps_the_channel(self):
        channel = PeerChannel(99)
        message = _message(GROUP, from_id=channel, chat=SimpleNamespace(title="Test Group"))
        self.assertEqual(archived_sender(message, GROUP_ID, None), (get_peer_id(channel), None))

    def test_a_private_chat_gets_no_fallback(self):
        # An outgoing private message without from_id: the sender is not the peer.
        message = _message(USER, out=True, chat=SimpleNamespace(first_name="Sample"))
        self.assertEqual(archived_sender(message, get_peer_id(USER), None), (None, None))

    def test_a_mock_without_a_peer_gets_no_fallback(self):
        message = SimpleNamespace(sender_id=None)
        self.assertEqual(archived_sender(message, GROUP_ID, None), (None, None))


class TestSweepStoresTheGroup(unittest.TestCase):
    def setUp(self):
        self.backup = TelegramBackup.__new__(TelegramBackup)
        self.backup.account_id = 1
        self.backup.db = AsyncMock()
        self.backup.config = MagicMock()
        self.backup.config.should_download_media_for_chat = MagicMock(return_value=False)
        self.backup.client = AsyncMock()

    def test_process_message_stores_the_group_and_the_signature(self):
        message = _message(GROUP, post_author="Admin Title", chat=SimpleNamespace(title="Test Group"))
        result = asyncio.run(self.backup._process_message(message, GROUP_ID))
        self.assertEqual(result["sender_id"], GROUP_ID)
        self.assertEqual(result["sender_name"], "Test Group")
        self.assertEqual(result["raw_data"]["post_author"], "Admin Title")


class TestListenerStoresTheGroup:
    async def test_new_message_stores_the_group_and_the_signature(self):
        _listener, handlers, db, _config = _make_listener_with_handlers()
        handler = handlers[events.NewMessage]
        group = SimpleNamespace(title="Test Group")
        event = MagicMock()
        event.chat_id = GROUP_ID
        # Telethon attached no chat here; the handler's own lookup names the group.
        event.message = _message(GROUP, post_author="Admin Title")
        event.get_chat = AsyncMock(return_value=group)
        event.get_sender = AsyncMock(return_value=None)

        await handler(event)

        data = db.insert_message.call_args[0][0]
        assert data["sender_id"] == GROUP_ID
        assert data["sender_name"] == "Test Group"
        assert data["raw_data"]["post_author"] == "Admin Title"


VIEWER_PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const t = key => key;
const selectedChat = { value: null };
const getCurrentSenderName = (msg) => msg.first_name || msg.username || null;
"""


def _viewer_script(body: str) -> str:
    html = INDEX_HTML.read_text(encoding="utf-8")
    parts = [VIEWER_PRELUDE]
    parts.extend(_extract_const_arrow_function(html, name, asynchronous=False) for name in ("getSenderName",))
    parts.append(body)
    return "\n".join(parts)


def test_the_viewer_names_the_group_for_a_row_with_no_sender():
    _run_node(
        _viewer_script(
            f"""
const group = {{ id: {GROUP_ID}, type: 'supergroup', title: 'Test Group' }};
selectedChat.value = group;
// A row archived before the fix: no sender at all.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: null, sender_name: null }}), 'Test Group');
// The admin's signature still comes first, as for a channel post.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: null, raw_data: {{ post_author: 'Admin Title' }} }}), 'Admin Title');
// A row stored with the group as sender but no name.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: {GROUP_ID}, sender_name: null }}), 'Test Group');
// A member posting as another channel keeps that channel's id.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: -100999 }}), 'User -100999');
// A group with no title never reads "Deleted Account".
selectedChat.value = {{ id: {GROUP_ID}, type: 'supergroup', title: null }};
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: null }}), 'Unknown');
selectedChat.value = group;
// A row from another chat is not given this chat's name.
assert.equal(getSenderName({{ chat_id: -100999, sender_id: null }}), 'Unknown');
// A private chat with no sender says it does not know.
selectedChat.value = {{ id: 555, type: 'private', first_name: 'Sample' }};
assert.equal(getSenderName({{ chat_id: 555, sender_id: null }}), 'Unknown');
// Only a recorded deletion says Deleted Account.
assert.equal(getSenderName({{ sender_id: null, sender_account_deleted_at: '2026-01-02T03:04:05' }}), 'Deleted Account');
assert.equal(getSenderName({{ sender_id: 777 }}), 'User 777');
"""
        )
    )
