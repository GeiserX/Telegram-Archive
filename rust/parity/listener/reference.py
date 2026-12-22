# SPDX-License-Identifier: GPL-3.0-or-later
"""Deliver a synthetic envelope through the handlers registered by TelegramListener."""

import argparse
import asyncio
import json
import os
import sys
from datetime import datetime
from pathlib import Path
from unittest.mock import AsyncMock, patch
from urllib.parse import urlencode

from telethon import errors, events, types, utils
from telethon._updates import EntityCache, EntityType

from rust.parity.backup.reference import Traffic


class ListenerTraffic(Traffic):
    def __init__(self, envelope, step):
        super().__init__(envelope, step)
        self.refused = envelope.get("refused", [])
        self._self_id = self.owner.id
        # Telethon's own cache of access hashes. It holds no names.
        self._mb_entity_cache = EntityCache({user: (1, EntityType.USER) for user in self.senders})

    async def get_entity(self, entity):
        user = utils.get_peer_id(entity)
        # 9.15.1 asks twice for a person who is also the sender. Rust asks once.
        if self.trace[-1:] != [["sender", user]]:
            self.trace.append(["sender", user])
        if user in self.refused:
            raise errors.PeerIdInvalidError(None)
        return self.senders[user]

    async def deliver(self, item, pts):
        peer = utils.get_peer(self.peer)
        mid = item["id"]
        reactions = None
        if "reactions" in item:
            results = [types.ReactionCount(types.ReactionEmoji(emoji), count) for emoji, count in item["reactions"]]
            reactions = types.MessageReactions(results=results, min=item.get("min", False))
        match item["kind"]:
            case "new" | "edit":
                if doc := item.get("document"):
                    self.documents[doc["id"]] = doc
                message = self.message(item)
                message.reactions = reactions
                if "sender" in item and not item.get("carried"):
                    # Telethon's own get_sender resolves this one.
                    message._sender = None
                    message._client = self
                builder = events.NewMessage if item["kind"] == "new" else events.MessageEdited
                event = builder.Event(message)
                event._chat = self.peer
            case "service":
                users = item.get("users", [])
                action = {
                    "add": lambda: types.MessageActionChatAddUser(users),
                    "link": lambda: types.MessageActionChatJoinedByLink(item["sender"]),
                    "remove": lambda: types.MessageActionChatDeleteUser(users[0]),
                }[item["action"]]()
                date = datetime.fromisoformat(item["date"])
                message = types.MessageService(mid, peer, date, action=action, from_id=types.PeerUser(item["sender"]))
                event = events.ChatAction.build(types.UpdateNewMessage(message, pts, 1))
                event._entities = {}
                event._set_client(self)
            case "reaction":
                event = types.UpdateMessageReactions(peer, mid, reactions)
            case "pin":
                event = types.UpdatePinnedMessages(
                    peer=peer, messages=[mid], pts=pts, pts_count=1, pinned=item["pinned"]
                )
            case "delete":
                # Private deletion updates have no peer. Both listeners must resolve it.
                event = events.MessageDeleted.Event([mid], None)
            case _:
                raise ValueError(item["kind"])
        await self.handlers[type(event)](event)


async def replay(envelope):
    from telegram_archive.config import Config
    from telegram_archive.db import create_adapter
    from telegram_archive.listener import TelegramListener

    client = ListenerTraffic(envelope | {"history": []}, {})
    db = await create_adapter()
    try:
        account = await db.ensure_account(telegram_user_id=client.owner.id, env_index=1, label="Replay")
        with patch.object(Config, "validate_credentials"):
            listener = TelegramListener(Config(), db, client, account_id=account)
        listener._notifier = AsyncMock()
        await listener.attach()
        try:
            for pts, item in enumerate(envelope["updates"], 1):
                await client.deliver(item, pts)
            await listener._flush_reactions()
        finally:
            await listener.stop()
        counters = (
            "new_messages_saved",
            "edits_applied",
            "edits_stored_as_new",
            "edits_skipped",
            "deletions_applied",
            "reactions_received",
            "reactions_applied",
            "pins",
            "errors",
        )
        return {"traffic": client.trace, "stats": {k: listener.stats.get(k, 0) for k in counters}}
    finally:
        await db.close()


def offline(event, args):
    if event == "socket.connect" and postgres_socket is not None and args[1] == postgres_socket:
        return
    if event in {"socket.connect", "socket.getaddrinfo", "socket.sendto"}:
        raise RuntimeError("network access during offline listener replay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("root", type=Path)
    parser.add_argument("--pg-socket", type=Path)
    args = parser.parse_args()
    root = args.root
    os.environ.clear()
    os.environ.update(
        HOME=str(root),
        PATH=os.defpath,
        TZ="UTC",
        BACKUP_PATH=str(root / "backup"),
        DATABASE_PATH=str(root / "archive.sqlite"),
        LISTEN_DELETIONS="true",
    )
    postgres_socket = None
    if args.pg_socket:
        if not root.is_absolute() or args.pg_socket != root.parent / "socket" or root.name != "reference":
            parser.error("expected private replay socket")
        postgres_socket = str(args.pg_socket / ".s.PGSQL.5432")
        query = urlencode({"host": str(args.pg_socket), "port": 5432})
        os.environ["DATABASE_URL"] = f"postgresql://synthetic@/reference?{query}"
    sys.addaudithook(offline)
    with patch("dotenv.load_dotenv", return_value=False):
        print(json.dumps(asyncio.run(replay(json.load(sys.stdin)))))
