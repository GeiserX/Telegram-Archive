# SPDX-License-Identifier: GPL-3.0-or-later
"""Build isolated database templates and synthetic media before cloning either side."""

import argparse
import os
from datetime import datetime
from pathlib import Path

from PIL import Image
from sqlalchemy import create_engine
from sqlalchemy.orm import Session

from telegram_archive.db.models import Account, Base, Chat, CustomEmoji, Media, Message, MessageVersion

from .postgres import url

GROUP = -1000000000808


def populate(db, root, legacy):
    stamp = datetime(2024, 1, 2, 12)
    for account, ref in [(1, "sample-room"), (2, "other-room")]:
        if legacy and account == 1:
            continue  # Already present before migration.
        db.add(Account(id=account, label=ref))
        db.add(
            Chat(
                account_id=account,
                id=7,
                ref=ref,
                type="private",
                title=ref,
                # Account 1 recorded its photo, so its restricted login shows it too.
                avatar_photo_id=1 if account == 1 else None,
                created_at=stamp,
                updated_at=stamp,
            )
        )
        db.add(
            Message(
                account_id=account,
                chat_id=7,
                id=1,
                date=stamp,
                created_at=stamp,
                sender_id=7,
                text=f"{ref} #sample",
                is_pinned=1,
                edit_date=stamp,
            )
        )
    db.add(
        Message(
            account_id=1, chat_id=7, id=2, date=stamp, created_at=stamp, text="retained", is_deleted=1, deleted_at=stamp
        )
    )
    if not legacy:
        db.add(
            MessageVersion(
                account_id=1,
                chat_id=7,
                message_id=1,
                date=stamp,
                captured_at=stamp,
                text="before",
                change_hash="a" * 64,
                source="sync",
            )
        )
    # An anonymous admin posts as the group (#862): the group is the sender and
    # gets the group's avatar. Another channel as sender, and a row stored with
    # no sender before 9.15.1, get none.
    db.add(
        Chat(
            account_id=1,
            id=GROUP,
            ref="sample-group",
            type="group",
            title="Commons",
            avatar_photo_id=5,
            created_at=stamp,
            updated_at=stamp,
        )
    )
    for message_id, sender, name in [(1, GROUP, "Commons"), (2, GROUP - 1, None), (3, None, None)]:
        db.add(
            Message(
                account_id=1,
                chat_id=GROUP,
                id=message_id,
                date=stamp,
                created_at=stamp,
                sender_id=sender,
                sender_name=name,
                text=f"notice {message_id}",
                raw_data='{"post_author": "Moderator"}' if message_id == 1 else None,
            )
        )
    db.flush()
    image = Image.new("RGB", (32, 24), "teal")
    for name in (
        "7/picture.png",
        "avatars/users/7_1.jpg",
        f"avatars/chats/{GROUP}_5.jpg",
        f"avatars/chats/{GROUP - 1}_6.jpg",
        "_emoji/8.webp",
        ".thumbs/320/7/picture.png.webp",
    ):
        path = root / "media" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        image.save(path)
        os.utime(path, (1704196800, 1704196800))
    db.add(CustomEmoji(document_id=8, file_name="8.webp", downloaded=1))
    for kind, filename, mime in [
        ("photo", "picture.png", "image/png"),
        ("voice", "sample.ogg", "audio/ogg"),
        ("file", None, None),
    ]:
        if kind == "voice":
            (root / "media/7/sample.ogg").write_bytes(b"OggS synthetic fixture")
        db.add(
            Media(
                account_id=1,
                chat_id=7,
                message_id=1,
                id=f"sample-{kind}",
                type=kind,
                file_path=f"7/{filename}" if filename else None,
                file_name=filename,
                mime_type=mime,
                file_size=(root / "media/7" / filename).stat().st_size if filename else None,
                downloaded=int(filename is not None),
            )
        )


def upgrade_legacy(engine, database_url):
    from alembic import command
    from alembic.config import Config

    config = Config()
    config.set_main_option("script_location", "telegram_archive/alembic")
    os.environ["DATABASE_URL"] = database_url
    try:
        command.upgrade(config, "022")
        # Seed the original multi-account schema before full-text indexes
        # and version metadata existed. Revision 022 supplies account 1.
        with engine.begin() as conn:
            conn.exec_driver_sql(
                """INSERT INTO chats (account_id,id,ref,type,title,last_synced_message_id,created_at,updated_at)
                   VALUES (1,7,'sample-room','private','sample-room',1,'2024-01-02 12:00:00','2024-01-02 12:00:00')"""
            )
            conn.exec_driver_sql(
                """INSERT INTO messages (account_id,chat_id,id,date,created_at,sender_id,text,is_pinned,is_outgoing,edit_date)
                   VALUES (1,7,1,'2024-01-02 12:00:00','2024-01-02 12:00:00',7,'legacy #sample',1,0,'2024-01-02 12:00:00')"""
            )
            conn.exec_driver_sql(
                """INSERT INTO message_versions (account_id,chat_id,message_id,date,captured_at,text,change_hash)
                   VALUES (1,7,1,'2024-01-02 12:00:00','2024-01-02 12:00:00','before','legacy')"""
            )
        command.upgrade(config, "head")
    finally:
        del os.environ["DATABASE_URL"]
    with engine.connect() as conn:
        if conn.exec_driver_sql("SELECT source FROM message_versions WHERE text='before'").scalar_one() is not None:
            raise ValueError("unexpected source on a pre-035 edit")


def build(root: Path, database_url):
    root.mkdir()
    engine = create_engine(database_url)
    legacy = root.name == "legacy"
    try:
        if legacy:
            upgrade_legacy(engine, database_url)
        else:
            Base.metadata.create_all(engine)
        if root.name != "empty":
            with Session(engine) as db, db.begin():
                populate(db, root, legacy)
        with engine.connect() as conn:
            counts = conn.exec_driver_sql(
                "SELECT (SELECT count(*) FROM chats), (SELECT count(*) FROM messages), (SELECT count(*) FROM media)"
            ).one()
            expected = (0, 0, 0) if root.name == "empty" else (3, 6, 3)
            if counts != expected:
                raise ValueError(f"invalid fixture {root.name}: expected {expected}, got {counts}")
    finally:
        engine.dispose()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--postgresql", action="store_true")
    parser.add_argument("--legacy", action="store_true")
    args = parser.parse_args()
    directory = Path(os.environ["HOME"])
    for name in ("empty", "archive", "legacy") if args.legacy else ("empty", "archive"):
        root = directory / name
        database_url = url(directory.parent, name) if args.postgresql else f"sqlite:///{root}/archive.db"
        build(root, database_url)
