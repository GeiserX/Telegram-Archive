"""Differential test only. Compares Rust migrations with Python 9.14.2.

TA_PYTHON_REFERENCE is a checkout of that release. Run this with its Python
environment. rust.yml shows both steps. Requires initdb and pg_ctl on PATH. All databases, including the PostgreSQL
cluster, are disposable. No existing database URL or service is used.
"""

import os
import runpy
import subprocess
import sys
import tempfile
from datetime import datetime
from pathlib import Path

import sqlalchemy as sa
from legacy_cases import LEGACY, prepare, rows, violations

CRATE = Path(__file__).resolve().parents[1]
ROOT = Path(os.environ["TA_PYTHON_REFERENCE"]).resolve()
sys.path.insert(0, str(ROOT))

# The only columns v10 adds to a 9.x table (ta_db::migrate V10_COLUMNS).
# 9.x never makes them, so every Rust result has each one and no Python
# reference has it. Other checks read this list, so it cannot drift.
V10_COLUMNS = (("chat_folders", "ref"),)


def without_v10_additions(diff, rust_side, where):
    """A schema diff between a Python and a Rust archive, after it showed
    every v10 column on the Rust side ("orm" left, "alembic" right)."""
    for table, column in V10_COLUMNS:
        assert diff.pop(f"column-only-in-{rust_side}:{table}.{column}", None), (where, f"no v10 {table}.{column}")
    if where.startswith("postgresql"):
        key = f"index-only-in-{rust_side}:media_transcripts.ix_media_transcripts_event_at"
        assert diff.pop(key, None), (where, "no PostgreSQL transcript event index")
    return diff


NAMES = ("orm", "alembic", "fresh", "early", "avatar", "partial", "reference")
# The SQLite indexes v10 may add to a 9.x archive: expression indexes for
# the change feed. Reflection skips expression indexes, so they are listed by
# name from sqlite_schema.
V10_INDEXES = {
    "ix_message_versions_event_at",
    "ix_reaction_history_event_at",
    "ix_messages_deleted_event_at",
    "ix_media_transcripts_event_at",
}


def run(*args):
    subprocess.run(args, cwd=CRATE, check=True)


def seed(url, avatar=False):
    engine = sa.create_engine(url)
    with engine.begin() as conn:
        for statement in [
            "INSERT INTO accounts (label) VALUES ('other')",
            """INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
               VALUES (1,-5000000000,'first','group',1),(2,-5000000000,'second','group',1)""",
            """INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned)
               VALUES (1,-5000000000,1,'2020-01-01 00:00:00','orchard',0,0),
                      (2,-5000000000,1,'2020-01-01 00:00:00','garden',0,0)""",
            """INSERT INTO reactions (account_id,chat_id,message_id,emoji,count,created_at,removed_at)
               VALUES (1,-5000000000,1,'custom_73',2,'2020-02-01 00:00:00.123456','2020-03-01 00:00:00'),
                      (2,-5000000000,1,'custom_73',4,'2020-01-01 00:00:00.123456',NULL)""",
            """INSERT INTO media (account_id,id,message_id,chat_id,type,file_name,downloaded)
               VALUES (1,'m',1,-5000000000,'video','a_sticker.webm',1)""",
        ]:
            conn.exec_driver_sql(statement)
        if avatar:
            conn.exec_driver_sql("UPDATE chats SET avatar_photo_id=55 WHERE account_id=1")
    engine.dispose()


def verify(url, seeded=False, avatar=False, carried=()):
    engine = sa.create_engine(url)
    with engine.begin() as conn:
        query = conn.exec_driver_sql
        assert query("SELECT version_num FROM alembic_version").scalar_one() == "044"
        assert query("SELECT label FROM accounts WHERE id=1").scalar_one() == "default"
        if seeded:
            assert query(
                "SELECT account_id,count,previous_count FROM reaction_history ORDER BY account_id,count"
            ).all() == [(1, 0, 2), (1, 2, None), (2, 4, None)]
            assert query("SELECT type FROM media").scalar_one() == "sticker"
            assert (
                str(query("SELECT first_seen FROM custom_emoji WHERE document_id=73").scalar_one())
                == "2020-01-01 00:00:00.123456"
            )
            assert query("SELECT count(*) FROM avatar_history").scalar_one() == int(avatar)
            if url.startswith("sqlite"):
                assert query("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'orch*'").scalar_one() == 1
            else:
                assert (
                    query(
                        "SELECT count(*) FROM messages WHERE text_search @@ to_tsquery('simple','orch:*')"
                    ).scalar_one()
                    == 1
                )
        else:
            assert query("INSERT INTO accounts (label) VALUES ('next') RETURNING id").scalar_one() == 2
        if url.startswith("sqlite"):
            found = sorted((table, parent) for table, _, parent, _ in query("PRAGMA foreign_key_check"))
            assert found == list(carried)
            assert (
                query("SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name LIKE '%_fts_%'").scalar_one()
                == 6
            )
        else:
            assert (
                "gin_trgm_ops"
                in query("SELECT indexdef FROM pg_indexes WHERE indexname='idx_messages_text_trgm'").scalar_one()
            )
            assert (
                query("SELECT count(*) FROM pg_indexes WHERE indexdef LIKE '%%USING gin (text_search)%%'").scalar_one()
                == 2
            )
    engine.dispose()


def sqlite_indexes(url):
    engine = sa.create_engine(url)
    with engine.connect() as conn:
        names = {name for (name,) in conn.exec_driver_sql("SELECT name FROM sqlite_schema WHERE type='index'")}
    engine.dispose()
    return names


def added_indexes(url, reference):
    """Fail on any SQLite index a Rust result has that the 9.x reference lacks, outside the v10 allow-list."""
    if url.startswith("sqlite"):
        extra = sqlite_indexes(url) - sqlite_indexes(reference)
        assert extra <= V10_INDEXES, (url, sorted(extra - V10_INDEXES))


def rollback(directory):
    """Python 9.x writes to every table v10 indexes and to chat_folders, then v10 opens the archive again."""
    from sqlalchemy.orm import Session

    from telegram_archive.db import models

    url = f"sqlite:///{directory}/fresh.db"
    assert sqlite_indexes(url) >= V10_INDEXES, sorted(V10_INDEXES - sqlite_indexes(url))
    at = datetime(2024, 1, 1, 12, 0, 0, 123456)
    engine = sa.create_engine(url)
    with Session(engine) as session, session.begin():
        session.add(models.Chat(account_id=1, id=-100, type="group", title="rollback"))
        session.flush()
        session.add(
            models.Message(account_id=1, chat_id=-100, id=1, date=at, text="rollback", is_deleted=1, deleted_at=at)
        )
        session.add(models.Media(account_id=1, id="rollback", message_id=1, chat_id=-100, type="voice"))
        session.flush()
        session.add(
            models.MessageVersion(
                account_id=1, chat_id=-100, message_id=1, date=at, change_hash="0" * 64, captured_at=at
            )
        )
        session.add(
            models.ReactionHistory(
                account_id=1, chat_id=-100, message_id=1, emoji="x", count=0, previous_count=1, observed_at=at
            )
        )
        session.add(models.MediaTranscript(account_id=1, media_id="rollback", status="completed", completed_at=at))
        # 9.x knows no folder ref, so its folder has none until v10 reopens.
        session.add(models.ChatFolder(account_id=1, id=2, title="rollback"))
    engine.dispose()
    run("cargo", "test", "--test", "rollback", "--", "--ignored")


def exercise(directory, sqlite_only):
    parity = runpy.run_path(str(ROOT / "tests/test_schema_parity.py"))
    upgrade = parity["_build_alembic_schema"]
    names = (*NAMES, *LEGACY, "replay", *(f"oracle{rev:03}" for rev in range(1, 22)))
    databases = [{name: f"sqlite:///{directory}/{name}.db" for name in names}]
    if not sqlite_only:
        admin = sa.create_engine(f"postgresql://fixture@/postgres?host={directory}", isolation_level="AUTOCOMMIT")
        with admin.connect() as conn:
            for name in names:
                conn.exec_driver_sql(f'CREATE DATABASE "{name}"')
        admin.dispose()
        databases.append({name: f"postgresql://fixture@/{name}?host={directory}" for name in names})
    for urls in databases:
        parity["_build_orm_schema"](urls["orm"])
        upgrade(urls["alembic"])
        for name, revision in [("early", "022"), ("avatar", "030"), ("reference", "022")]:
            upgrade(urls[name], revision)
            seed(urls[name], name == "avatar")
        upgrade(urls["reference"])
        upgrade(urls["partial"], "040")
        engine = sa.create_engine(urls["partial"])
        with engine.begin() as conn:
            for col in ["diarize", "job_stored_at", "copied_from_id"]:
                conn.exec_driver_sql(f"ALTER TABLE media_transcripts DROP COLUMN {col}")
        engine.dispose()
        for name, rev in LEGACY.items():
            prepare(urls[name], rev, name.startswith("unstamped"), upgrade)
        for rev in range(1, 22):
            url = urls[f"oracle{rev:03}"]
            prepare(url, rev, False, upgrade)
            upgrade(url)
        prepare(urls["replay"], 21, False, upgrade)
        engine = sa.create_engine(urls["replay"])
        with engine.begin() as conn:
            conn.exec_driver_sql("UPDATE alembic_version SET version_num='018'")
        engine.dispose()
        upgrade(urls["replay"])
    (directory / "fixture-marker").write_text("\n".join((*NAMES[:-1], *LEGACY)))
    if not sqlite_only:
        run("cargo", "test", "--test", "pg_keys", "--", "--ignored")
        run("cargo", "test", "--test", "paths", "--", "--ignored")
    run("cargo", "test", "--test", "differential", "--", "--ignored")
    for urls in databases:
        expected = parity["_snapshot"](urls["alembic"])
        for name, rev in LEGACY.items():
            url = urls[name]
            reference = urls["replay" if name == "unstamped021" else f"oracle{rev:03}"]
            diff = parity["_diff"](parity["_snapshot"](reference), parity["_snapshot"](url))
            without_v10_additions(diff, "alembic", url)
            assert not diff, (name, diff)
            assert rows(url) == rows(reference), name
            carried = violations(reference)
            if url.startswith("sqlite") and rev >= 6:
                assert ("chat_folder_members", "chat_folders") in carried, name
            verify(url, carried=carried)
            added_indexes(url, reference)
            upgrade(url)
        # Rust upgraded the Alembic archive too, so the expected schema holds
        # the v10 columns. Only "reference" stays a Python archive.
        for name in NAMES:
            url = urls[name]
            diff = parity["_diff"](expected, parity["_snapshot"](url))
            if name == "reference":
                without_v10_additions(diff, "orm", url)
            assert not diff, (name, diff)
            if name == "orm":
                engine = sa.create_engine(url)
                with engine.connect() as conn:
                    assert conn.exec_driver_sql("SELECT count(*) FROM accounts").scalar_one() == 0
                engine.dispose()
            else:
                verify(url, name in {"early", "avatar", "reference"}, name == "avatar")
            added_indexes(url, urls["reference"])
            upgrade(url)  # Python Alembic must reopen every Rust result.
        print(urls["fresh"].split(":")[0], "ORM, Alembic and Rust schemas and fixture rows agree")
    rollback(directory)
    print("sqlite 9.x wrote to a v10 archive and v10 reopened it")


def main():
    with tempfile.TemporaryDirectory(prefix="ta-db-", dir="/tmp") as tmp:
        directory = Path(tmp)
        os.environ.update(TA_DB_FIXTURES=tmp, BACKUP_PATH=tmp, PGPASSFILE=str(directory / "unused"))
        os.environ.pop("DATABASE_URL", None)
        if "--sqlite-only" in sys.argv:
            exercise(directory, True)
            return
        data = directory / "cluster"
        run("initdb", "-D", data, "-U", "fixture", "-A", "trust", "--no-locale", "-E", "UTF8")
        run("pg_ctl", "-D", data, "-l", directory / "pg.log", "-o", f"-h '' -k {tmp}", "-w", "start")
        try:
            exercise(directory, False)
        finally:
            run("pg_ctl", "-D", data, "-m", "fast", "-w", "stop")


if __name__ == "__main__":
    main()
