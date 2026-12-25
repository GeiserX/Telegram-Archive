# SPDX-License-Identifier: GPL-3.0-or-later
"""Run one checkpoint in a fresh Python process with a synthetic Telegram client."""

import argparse
import asyncio
import json
import os
import sys
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch
from urllib.parse import urlencode

from telethon import events, types, utils
from telethon.tl.functions.messages import GetDialogFiltersRequest, GetForumTopicsRequest


class Interruption(asyncio.CancelledError):
    """Inject cancellation between two history messages."""


def dialog(fixture):
    peer = fixture["peer"]
    info = fixture.get("dialog")
    if info is None:
        return types.User(peer, first_name="Peer")
    photo = types.ChatPhotoEmpty()
    match info["kind"]:
        case "group":
            return types.Chat(peer, info["title"], photo, info["participants_count"], date=None, version=1)
        case "supergroup" | "channel":
            broadcast = info["kind"] == "channel"
            return types.Channel(
                peer,
                info["title"],
                photo,
                date=None,
                access_hash=0,
                username=info.get("username"),
                megagroup=not broadcast,
                broadcast=broadcast,
                forum=bool(info.get("topic")),
            )
        case _:
            raise ValueError(info["kind"])


class Traffic:
    flood_sleep_threshold = 0

    def __init__(self, fixture, step):
        self.owner = types.User(step.get("owner", fixture["owner"]), first_name="Owner", is_self=True)
        self.peer = dialog(fixture)
        self.topic = fixture.get("dialog", {}).get("topic")
        self.senders = {user["id"]: types.User(**user) for user in fixture.get("senders", [])}
        self.history = {item["id"]: item for item in fixture["history"]}
        self.documents = {}
        self.step = step
        self.trace = []
        self.handlers = {}
        self.attempted = set()

    def message(self, item):
        post = isinstance(self.peer, types.Channel) and self.peer.broadcast
        if item.get("anonymous"):
            # An anonymous group admin: no from_id and no sender entity (#862).
            sender = None
        elif item.get("out"):
            sender = self.owner
        elif post or isinstance(self.peer, types.User):
            sender = self.peer
        else:
            sender = self.senders[item["sender"]]
        reply = None
        if "reply_to" in item:
            reply = types.MessageReplyHeader(
                reply_to_msg_id=item["reply_to"],
                forum_topic=item.get("forum_topic", False),
                reply_to_top_id=item.get("reply_to_top_id"),
            )
        date = datetime.fromisoformat(item["date"])
        media = None
        if doc := item.get("document"):
            self.documents[item["id"], doc["id"]] = doc
            media = types.MessageMediaDocument(
                document=types.Document(
                    id=doc["id"],
                    access_hash=0,
                    file_reference=b"",
                    date=date,
                    dc_id=1,
                    mime_type="application/octet-stream",
                    size=len(bytes.fromhex(doc["hex"])),
                    attributes=[types.DocumentAttributeFilename(doc["name"])],
                )
            )
        rich = None
        if blocks := item.get("blocks"):
            constructors = {
                "PageBlockHeading3": types.PageBlockHeading3,
                "PageBlockParagraph": types.PageBlockParagraph,
                "PageBlockPreformatted": types.PageBlockPreformatted,
                "TextPlain": types.TextPlain,
                "TextBold": types.TextBold,
                "TextItalic": types.TextItalic,
                "TextConcat": types.TextConcat,
            }

            def build(node):
                if isinstance(node, list):
                    return [build(child) for child in node]
                if isinstance(node, dict):
                    return constructors[node["_"]](**{k: build(v) for k, v in node.items() if k != "_"})
                return node

            rich = types.RichMessage(blocks=build(blocks), photos=[], documents=[])
        entities = {
            "MessageEntityBold": types.MessageEntityBold,
            "MessageEntityItalic": types.MessageEntityItalic,
            "MessageEntitySpoiler": types.MessageEntitySpoiler,
        }
        msg = types.Message(
            id=item["id"],
            peer_id=utils.get_peer(self.peer),
            from_id=None if post or sender is None else utils.get_peer(sender),
            post=post,
            date=date,
            out=bool(item.get("out")),
            post_author=item.get("post_author"),
            message=item["text"],
            media=media,
            rich_message=rich,
            entities=[entities[e["_"]](e["offset"], e["length"]) for e in item.get("entities", [])],
            grouped_id=item.get("grouped_id"),
            reply_to=reply,
            edit_date=datetime.fromisoformat(item["edit_date"]) if "edit_date" in item else None,
        )
        msg._sender = sender
        msg._chat = self.peer
        return msg

    async def start(self, *, phone):
        pass

    async def get_me(self):
        return self.owner

    async def get_dialogs(self, *, folder):
        self.trace.append(["dialogs", folder])
        return [] if folder else [SimpleNamespace(entity=self.peer, id=utils.get_peer_id(self.peer))]

    async def get_input_entity(self, entity):
        return utils.get_input_peer(entity)

    async def __call__(self, request):
        if isinstance(request, GetForumTopicsRequest):
            self.trace.append(
                [
                    "topics",
                    utils.get_peer_id(request.peer),
                    request.offset_id,
                    request.offset_topic,
                    request.limit,
                ]
            )
            data = self.topic
            topic = types.ForumTopic(
                id=data["id"],
                date=datetime.fromisoformat(data["date"]),
                peer=utils.get_peer(self.peer),
                title=data["title"],
                icon_color=data["icon_color"],
                top_message=self.step["through"],
                read_inbox_max_id=0,
                read_outbox_max_id=0,
                unread_count=0,
                unread_mentions_count=0,
                unread_reactions_count=0,
                unread_poll_votes_count=0,
                from_id=utils.get_peer(self.owner),
                notify_settings=types.PeerNotifySettings(),
                pinned=data.get("pinned", False),
            )
            return types.messages.ForumTopics(count=1, topics=[topic], messages=[], chats=[self.peer], users=[], pts=1)
        if not isinstance(request, GetDialogFiltersRequest):
            raise ValueError(type(request).__name__)
        self.trace.append(["folders"])
        return []

    async def iter_messages(self, entity, *, min_id, reverse):
        self.trace.append(["history", utils.get_peer_id(entity), min_id, reverse])
        for mid, item in self.history.items():
            if min_id < mid <= self.step["through"]:
                yield self.message(item)
                if mid == self.step.get("interrupt_after"):
                    raise Interruption

    async def get_messages(self, entity, *, filter, limit):
        if not isinstance(filter, types.InputMessagesFilterPinned):
            raise ValueError(type(filter).__name__)
        self.trace.append(["pinned", utils.get_peer_id(entity), limit])
        return []

    async def download_media(self, message, file):
        doc = self.documents[message.id, message.document.id]
        data = bytes.fromhex(doc["hex"])
        if doc.get("short_once") and doc["id"] not in self.attempted:
            data = data[:-1]
        self.attempted.add(doc["id"])
        self.trace.append(["download", message.id, doc["id"], len(data)])
        Path(file).write_bytes(data)
        return file

    def on(self, builder):
        def register(handler):
            if isinstance(builder, events.Raw):
                for event_type in builder.types:
                    self.handlers[event_type] = handler
            else:
                self.handlers[builder.Event] = handler
            return handler

        return register

    def remove_event_handler(self, callback):
        self.handlers = {k: v for k, v in self.handlers.items() if v != callback}

    async def dispatch(self, update):
        mid = update["id"]
        peer = utils.get_peer(self.peer)
        match update["kind"]:
            case "new":
                event = events.NewMessage.Event(self.message(self.history[mid]))
                event._chat = self.peer
            case "edit":
                event = events.MessageEdited.Event(self.message(self.history[mid] | update))
                event._chat = self.peer
            case "delete":
                event = events.MessageDeleted.Event([mid], peer)
            case "reaction":
                count = types.ReactionCount(types.ReactionEmoji(update["emoji"]), update["count"])
                event = types.UpdateMessageReactions(peer, mid, types.MessageReactions(results=[count]))
            case _:
                raise ValueError(update["kind"])
        await self.handlers[type(event)](event)


async def replay(root, fixture, step):
    os.environ.update(
        BACKUP_PATH=str(root / "backup"),
        DATABASE_PATH=str(root / "archive.sqlite"),
        BATCH_SIZE="2",
        CHECKPOINT_INTERVAL="1",
        LISTEN_DELETIONS="true",
    )
    from telegram_archive import listener, message_utils, telegram_backup
    from telegram_archive.config import Config
    from telegram_archive.db import create_adapter
    from telegram_archive.listener import TelegramListener
    from telegram_archive.telegram_backup import TelegramBackup

    now = datetime.fromisoformat(step["now"])

    class ClockType(type):
        def __instancecheck__(cls, value):
            return isinstance(value, datetime)

    class Frozen(datetime, metaclass=ClockType):
        @classmethod
        def now(cls, tz=None):
            return now.astimezone(tz) if tz else now.replace(tzinfo=None)

    # All ORM defaults call message_utils.utcnow_naive, including on worker threads.
    message_utils.datetime = listener.datetime = telegram_backup.datetime = Frozen
    config = Config()
    client = Traffic(fixture, step)
    db = await create_adapter()
    try:
        account = await db.ensure_account(
            telegram_user_id=client.owner.id, env_index=step.get("account", 1), label="Replay"
        )
        with patch.object(Config, "validate_credentials"):
            if "updates" in step:
                worker = TelegramListener(config, db, client, account_id=account)
                worker._notifier = AsyncMock()
                await worker.attach()
                try:
                    for update in step["updates"]:
                        await client.dispatch(update)
                    await worker._flush_reactions()
                    if worker.stats["errors"]:
                        raise RuntimeError("listener reported errors")
                finally:
                    await worker.stop()
            else:
                worker = TelegramBackup(config, db, client, account_id=account)
                try:
                    await worker.backup_all()
                except Interruption:
                    if "interrupt_after" not in step:
                        raise
                else:
                    if "interrupt_after" in step:
                        raise RuntimeError("missed interruption")
    finally:
        await db.close()
    return client.trace


def offline(event, args):
    if event == "socket.connect" and args[1] == postgres_socket:
        return
    if event in {"socket.connect", "socket.getaddrinfo", "socket.sendto"}:
        raise RuntimeError("network access during offline replay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--step", type=int, required=True)
    parser.add_argument("--pg-socket", type=Path)
    parser.add_argument("--root", type=Path, required=True)
    args = parser.parse_args()
    os.environ.clear()
    os.environ.update(HOME=str(args.root), PATH=os.defpath, TZ="UTC")
    postgres_socket = None
    if args.pg_socket:
        if args.pg_socket != args.root.parent / "socket" or args.root.name not in {"reference", "candidate"}:
            parser.error("expected private replay socket")
        postgres_socket = str(args.pg_socket / ".s.PGSQL.5432")
        query = urlencode({"host": str(args.pg_socket), "port": 5432})
        os.environ["DATABASE_URL"] = f"postgresql://synthetic@/{args.root.name}?{query}"
    sys.addaudithook(offline)
    fixture = json.loads(args.fixture.read_bytes())
    with patch("dotenv.load_dotenv", return_value=False):
        if args.pg_socket and args.step == 0:
            from telegram_archive.db.migrations import upgrade_to_head

            upgrade_to_head()
        print(json.dumps(asyncio.run(replay(args.root, fixture, fixture["steps"][args.step]))))
