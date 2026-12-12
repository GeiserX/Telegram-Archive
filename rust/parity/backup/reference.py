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

from telethon import events, types
from telethon.tl.functions.messages import GetDialogFiltersRequest


class Interruption(asyncio.CancelledError):
    """Inject cancellation between two history messages."""


class Traffic:
    flood_sleep_threshold = 0

    def __init__(self, fixture, step):
        self.owner = types.User(fixture["owner"], first_name="Owner", is_self=True)
        self.peer = types.User(fixture["peer"], first_name="Peer")
        self.history = {item["id"]: item for item in fixture["history"]}
        self.step = step
        self.trace = []
        self.handlers = {}
        self.attempted = set()

    def message(self, item):
        sender = self.owner if item.get("out") else self.peer
        date = datetime.fromisoformat(item["date"])
        media = None
        if doc := item.get("document"):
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
        msg = types.Message(
            id=item["id"],
            peer_id=types.PeerUser(self.peer.id),
            from_id=types.PeerUser(sender.id),
            date=date,
            out=sender is self.owner,
            message=item["text"],
            media=media,
            reply_to=types.MessageReplyHeader(reply_to_msg_id=item["reply_to"]) if "reply_to" in item else None,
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
        return [] if folder else [SimpleNamespace(entity=self.peer, id=self.peer.id)]

    async def __call__(self, request):
        if not isinstance(request, GetDialogFiltersRequest):
            raise ValueError(type(request).__name__)
        self.trace.append(["folders"])
        return []

    async def iter_messages(self, entity, *, min_id, reverse):
        self.trace.append(["history", entity.id, min_id, reverse])
        for mid, item in self.history.items():
            if min_id < mid <= self.step["through"]:
                yield self.message(item)
                if mid == self.step.get("interrupt_after"):
                    raise Interruption

    async def get_messages(self, entity, *, filter, limit):
        if not isinstance(filter, types.InputMessagesFilterPinned):
            raise ValueError(type(filter).__name__)
        self.trace.append(["pinned", entity.id, limit])
        return []

    async def download_media(self, message, file):
        doc = self.history[message.id]["document"]
        data = bytes.fromhex(doc["hex"])
        if doc.get("short_once") and message.id not in self.attempted:
            data = data[:-1]
        self.attempted.add(message.id)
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
        peer = types.PeerUser(self.peer.id)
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
        account = await db.ensure_account(telegram_user_id=client.owner.id, env_index=1, label="Replay")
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
    if event in {"socket.connect", "socket.getaddrinfo", "socket.sendto"}:
        raise RuntimeError("network access during offline replay")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--step", type=int, required=True)
    parser.add_argument("--root", type=Path, required=True)
    args = parser.parse_args()
    os.environ.clear()
    os.environ.update(HOME=str(args.root), PATH=os.defpath, TZ="UTC")
    sys.addaudithook(offline)
    fixture = json.loads(args.fixture.read_bytes())
    with patch("dotenv.load_dotenv", return_value=False):
        print(json.dumps(asyncio.run(replay(args.root, fixture, fixture["steps"][args.step]))))
