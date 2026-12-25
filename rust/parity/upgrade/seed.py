# SPDX-License-Identifier: GPL-3.0-or-later
"""Run with the selected release's own Python interpreter and adapter.

The harness supplies a new, empty fixture directory and, for PostgreSQL, a
private Unix socket. No Telegram client or user configuration is needed.
"""

import argparse
import asyncio
import importlib
import inspect
import os
import sys
from datetime import datetime
from pathlib import Path

ROOT = Path.cwd()
sys.path.insert(0, str(ROOT))
PACKAGE = "telegram_archive" if (ROOT / "telegram_archive/db").is_dir() else "src"


async def populate():
    package = importlib.import_module(PACKAGE + ".db")
    db = await package.create_adapter()
    try:
        scope = {}
        if "account_id" in inspect.signature(db.upsert_chat).parameters:
            scope = {"account_id": 1}
        await db.upsert_user({"id": 7, "first_name": "Sample"})
        await db.upsert_chat({"id": 7, "type": "private", "title": "Sample"}, **scope)
        stamp = datetime(2024, 1, 2, 12)
        await db.insert_messages_batch(
            [
                {
                    "chat_id": 7,
                    "id": i,
                    "sender_id": 7,
                    "text": f"Sample orchard {i}",
                    "date": stamp,
                    "is_outgoing": 0,
                    "raw_data": {},
                    **(
                        {"media_id": "7_1_document", "media_type": "document", "media_path": "7/orchard.txt"}
                        if i == 1
                        else {}
                    ),
                }
                for i in (1, 2)
            ],
            **scope,
        )
        file = Path(os.environ["BACKUP_PATH"]) / "media/7/orchard.txt"
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(b"sample archive\n")
        await db.insert_media(
            {
                "id": "7_1_document",
                "message_id": 1,
                "chat_id": 7,
                "type": "document",
                "file_name": file.name,
                "file_path": "7/orchard.txt",
                "file_size": file.stat().st_size,
                "mime_type": "text/plain",
                "downloaded": 1,
                "download_date": stamp,
            },
            **scope,
        )
        await db.update_sync_status(7, 2, 2, **scope)
        # The group shares a message ID with the private document. A join
        # on message ID alone would attach the wrong file or reactions.
        await db.upsert_chat({"id": -42, "type": "group", "title": "Sample group"}, **scope)
        await db.insert_messages_batch(
            [
                {
                    "chat_id": -42,
                    "id": 1,
                    "sender_id": 7,
                    "text": "Mañana 雨",
                    "date": datetime(2024, 1, 3, 12, 0, 0, 500000),
                    "is_outgoing": 1,
                    "raw_data": {},
                }
            ],
            **scope,
        )
        reactions = [{"emoji": "🎉", "count": 3}]
        if hasattr(db, "reconcile_reactions"):
            await db.reconcile_reactions(1, -42, reactions, **scope)
        else:
            table = importlib.import_module(PACKAGE + ".db.models").Reaction.__table__
            if table.foreign_keys:
                await db.insert_reactions(1, -42, reactions, **scope)
            else:
                # 3.0.0 declares Message.reactions without a matching foreign
                # key. Its ORM cannot configure that relationship. Use its
                # original table and session so the archive keeps that layout.
                async with db.db_manager.async_session_factory() as session:
                    await session.execute(table.insert().values(message_id=1, chat_id=-42, **reactions[0]))
                    await session.commit()
        await db.update_sync_status(-42, 1, 1, **scope)
        if hasattr(db, "upsert_chat_folder") and hasattr(db, "sync_folder_members"):
            folder_scope = (
                {"account_id": 1} if "account_id" in inspect.signature(db.upsert_chat_folder).parameters else {}
            )
            await db.upsert_chat_folder(
                {"id": 2, "title": "Sample folder", "emoticon": "📁", "sort_order": 1}, **folder_scope
            )
            await db.sync_folder_members(2, [7], **folder_scope)
    finally:
        await package.close_adapter()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("destination", type=Path)
    parser.add_argument("--socket", type=Path)
    parser.add_argument("--orm", action="store_true", help="Use 5.x startup create_all on a fresh database")
    parser.add_argument(
        "--commit-legacy-lock", action="store_true", help="Commit the 6.2.0 PostgreSQL lock transaction"
    )
    args = parser.parse_args()
    root = args.destination.resolve()
    root.mkdir(parents=True, exist_ok=False)
    url = f"sqlite:///{root}/telegram_backup.db"
    if args.socket:
        socket = args.socket.resolve()
        if not (socket / ".s.PGSQL.5432").is_socket():
            parser.error("missing private fixture socket")
        url = f"postgresql://synthetic@/release_template?host={socket}"
    os.environ.clear()
    os.environ.update(HOME=str(root), DATABASE_URL=url, BACKUP_PATH=str(root), PYTHON_DOTENV_DISABLED="1")
    # The 5.0 and 5.4 images did not ship Alembic scripts. Their native
    # create_adapter startup creates the release ORM schema on both backends.
    if args.commit_legacy_lock:
        # 6.2.0 takes a PG advisory lock before beginning Alembic. SQLAlchemy
        # has already opened a transaction, so closing the connection rolls
        # back all DDL. Commit that transaction once the release unlocks it.
        if not args.socket:
            parser.error("the advisory lock workaround is PostgreSQL only")
        from sqlalchemy import event
        from sqlalchemy.engine import Engine

        @event.listens_for(Engine, "after_execute")
        def commit_unlock(conn, clauseelement, multiparams, params, execution_options, result):
            if str(clauseelement).strip() == "SELECT pg_advisory_unlock(7483920165)":
                conn.commit()

    if not args.orm:
        from alembic import command
        from alembic.config import Config

        config = Config()
        migrations = ROOT / PACKAGE / "alembic"
        config.set_main_option("script_location", str(migrations if migrations.is_dir() else ROOT / "alembic"))
        command.upgrade(config, "head")
    asyncio.run(populate())


if __name__ == "__main__":
    main()
