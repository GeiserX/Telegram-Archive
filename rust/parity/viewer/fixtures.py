# SPDX-License-Identifier: GPL-3.0-or-later
"""Build a closed SQLite database and synthetic media before copying either side."""

import os
from datetime import datetime
from pathlib import Path

from PIL import Image
from sqlalchemy import create_engine
from sqlalchemy.orm import Session

from telegram_archive.db.models import Account, Base, Chat, CustomEmoji, Media, Message, MessageVersion


def populate(db, root):
    stamp = datetime(2024, 1, 2, 12)
    for account, ref in [(1, "sample-room"), (2, "other-room")]:
        db.add(Account(id=account, label=ref))
        db.add(Chat(account_id=account, id=7, ref=ref, type="private", title=ref, created_at=stamp, updated_at=stamp))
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
    db.flush()
    image = Image.new("RGB", (32, 24), "teal")
    for name in ("7/picture.png", "avatars/users/7_1.jpg", "_emoji/8.webp", ".thumbs/320/7/picture.png.webp"):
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


def build(root: Path):
    root.mkdir()
    engine = create_engine(f"sqlite:///{root}/archive.db")
    try:
        Base.metadata.create_all(engine)
        if root.name != "empty":
            with Session(engine) as db, db.begin():
                populate(db, root)
    finally:
        engine.dispose()


if __name__ == "__main__":
    for name in ("empty", "archive"):
        build(Path(os.environ["HOME"]) / name)
