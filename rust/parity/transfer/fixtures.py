# SPDX-License-Identifier: GPL-3.0-or-later
"""Synthetic archives only. Each case starts with a copy of the same migrated database."""

import hashlib
import json
import shutil
import sqlite3
from contextlib import closing
from pathlib import Path
from typing import NamedTuple

DB = Path("data/backups/telegram_backup.db")
SOURCE = Path("source/telegram_backup.db")
MEDIA = DB.parent / "media"
DOC = b"\x00synthetic attachment\xff"
DATE = "2024-03-04 12:30:00.000000"
GROUP = -1000000000202


class Step(NamedTuple):
    name: str
    args: tuple[str, ...]
    status: int = 0


IMPORT = ("import", "-p", "desktop")
HTML = (*IMPORT, f"--chat-id={GROUP}")
MERGE = ("merge", "--source", str(SOURCE), "--account", "Incoming")
CHAT = ("export-chat", "--chat=101", "--format", "json", "--to", "2024-03-04", "-o", "chat.json")
CASES = {
    "import": [
        Step("preview", (*IMPORT, "--dry-run")),
        Step("load", IMPORT),
        Step("refuse", IMPORT, 1),
        Step("retry-first", IMPORT, 1),
        Step("retry-second", IMPORT),
        Step("edit", (*IMPORT, "--merge")),
    ],
    "resume": [Step("interrupt", IMPORT, 1), Step("resume", IMPORT)],
    "html": [
        Step("html-missing-id", IMPORT, 1),
        Step("html-preview", (*HTML, "--dry-run")),
        Step("html-load", HTML),
        Step("html-refuse", HTML, 1),
        Step("html-merge", (*HTML, "--merge")),
        Step("html-json-first", IMPORT),
    ],
    "merge": [
        Step("plan", (*MERGE, "--dry-run")),
        Step("copy", MERGE),
        Step("overlap", MERGE, 1),
    ],
    "export": [
        Step("archive", ("export", "-o", "archive.json")),
        Step("filtered", ("export", "-c", "101", "-e", "2024-03-04", "-o", "filtered.json")),
        Step("chat", CHAT),
        Step("no-clobber", CHAT, 2),
    ],
    "media": [
        Step("inspect", ("check-media",), 1),
        Step("restore", ("check-media", "--repair")),
        Step("verify", ("check-media",)),
    ],
}


def desktop(root: Path, resume: bool) -> None:
    folder = root / "desktop"
    folder.mkdir()
    (folder / "source.bin").write_bytes(DOC)
    message = {"type": "message", "date": "2024-03-04T14:30:00+02:00", "from": " Nova ", "from_id": "user101"}
    first = {"id": 1, **message, "text": ["Hello ", {"type": "bold", "text": "🌍"}]}
    attachment = {**message, "id": 1, "text": "document", "file": "source.bin", "file_name": "sample.bin"}
    group = [
        attachment,
        {
            "type": "service",
            "id": 2,
            "date_unixtime": "1709555401",
            "actor": "Peer",
            "actor_id": "user303",
            "action": "pin_message",
            "reply_to_message_id": 1,
        },
        {**message, "id": 3, "text": "forward", "forwarded_from": "Synthetic peer"},
        {**message, "id": 4, "date": "invalid", "text": "skip"},
    ]
    if resume:
        group = [attachment, *({**message, "id": i, "text": f"item {i}"} for i in range(2, 503))]
        # Fail after 500 committed messages and a pending write in the next transaction.
        with closing(sqlite3.connect(root / DB)) as db, db:
            db.execute("""
                CREATE TRIGGER pause BEFORE INSERT ON messages WHEN NEW.id = 502
                BEGIN SELECT RAISE(ABORT, 'synthetic interruption'); END
            """)
    chats = [
        {"id": 101, "type": "personal_chat", "name": "Nova", "messages": [first]},
        {"id": 202, "type": "private_supergroup", "name": "Group", "messages": group},
    ]
    payload = {"personal_information": {"user_id": 101}, "chats": {"list": chats}}
    (folder / "result.json").write_text(json.dumps(payload), encoding="utf-8")


def html_pages(folder: Path, *, merged: bool) -> None:
    title = "Renamed export" if merged else "Orbit &amp; Co"
    (folder / "messages.html").write_text(
        f"""<html><body>
<div class="page_header"><div class="text bold">{title}</div></div>
<div class="message service" id="message-1"><div class="body details">4 March 2024</div></div>
<div class="message service" id="message1">
  <div class="date" title="04.03.2024 14:29:00 UTC+02:00"></div>
  <div class="body details"><b>Nova</b> started the chat</div>
</div>
<div class="message default" id="message2"><div class="body">
  <div class="date details" title="04.03.2024 14:30:00 UTC+02:00">14:30</div>
  <div class="from_name">Nova via @SyntheticBot</div>
  <div class="text">Hello <b>🌍</b><br>one &amp; <i>two</i></div>
</div></div>
</body></html>""",
        encoding="utf-8",
    )
    # The first message on page two inherits the sender from page one. Its
    # forward uses Telegram Desktop's own markup, a `.forwarded.body` block with
    # the origin's `.from_name` (Telegram/SourceFiles/export/output/
    # export_output_html.cpp, Desktop v5.0.0, as in ta-import/tests/html.rs).
    extra = ""
    if merged:
        extra = """<div class="message default" id="message4"><div class="body">
  <div class="date" title="04.03.2024 12:32:00"></div>
  <div class="from_name">Peer</div><div class="text">Added on merge</div>
</div></div>"""
    (folder / "messages2.html").write_text(
        f"""<html><body>
<div class="message default joined" id="message3"><div class="body">
  <div class="date" title="04.03.2024 07:31:00 UTC-05:00"></div>
  <div class="reply_to"><a href="#go_to_message2">reply</a></div>
  <div class="forwarded body"><div class="from_name">Origin</div><div class="text">nested</div></div>
  <div class="media_wrap"><div class="media media_file"><a href="files/sample.bin">file</a></div></div>
  <div class="text">Caption</div>
</div></div>
{extra}
</body></html>""",
        encoding="utf-8",
    )


def prepare_step(root: Path, step: Step) -> None:
    if step.name == "html-merge":
        html_pages(root / "desktop", merged=True)
    if step.name == "html-json-first":
        payload = {
            "id": 101,
            "type": "personal_chat",
            "name": "JSON chat",
            "messages": [{"id": 1, "type": "message", "date": "2024-03-05T00:00:00", "text": "JSON only"}],
        }
        (root / "desktop/result.json").write_text(json.dumps(payload), encoding="utf-8")
    if step.name == "resume":
        with closing(sqlite3.connect(root / DB)) as db, db:
            db.execute("DROP TRIGGER pause")
    if step.name == "edit":
        path = root / "desktop/result.json"
        payload = json.loads(path.read_bytes())
        payload["chats"]["list"][0]["messages"][0].update(text="Edited", edited="2024-03-05T00:00:00")
        path.write_text(json.dumps(payload), encoding="utf-8")


def populate(path: Path, incoming: bool = False) -> None:
    """Use known, fixed timestamps and refs so exported and merged values must match exactly."""
    label, owner, chat, ref = (
        ("Incoming", 808, 202, "BBBBBBBBBBBBBBBBBBBBBQ") if incoming else ("Local", 707, 101, "AAAAAAAAAAAAAAAAAAAAAA")
    )
    with closing(sqlite3.connect(path)) as db, db:
        db.execute("UPDATE accounts SET label=?, telegram_user_id=? WHERE id=1", (label, owner))
        db.execute(
            "INSERT INTO users(id,first_name,is_bot,created_at,updated_at) VALUES(303,?,0,?,?)",
            (label, DATE, DATE),
        )
        db.execute(
            """INSERT INTO chats(id,ref,type,first_name,last_synced_message_id,created_at,updated_at)
               VALUES(?,?,'private',?,0,?,?)""",
            (chat, ref, label, DATE, DATE),
        )
        db.execute(
            """INSERT INTO sync_status(chat_id,last_message_id,last_sync_date,message_count)
               VALUES(?,3,?,3)""",
            (chat, DATE),
        )
        for index, name in enumerate(("found.bin", "absent.bin", "returned.bin"), 1):
            db.execute(
                """INSERT INTO messages(chat_id,id,sender_id,sender_name,date,text,created_at,is_outgoing,is_pinned)
                   VALUES(?,?,303,?,?,?,?,0,0)""",
                (chat, index, label, DATE, f"{label} {index} – 🌍", DATE),
            )
            db.execute(
                """INSERT INTO media(id,chat_id,message_id,type,file_path,file_name,file_size,downloaded,created_at)
                   VALUES(?,?,?,'document',?,?,?,1,?)""",
                (f"sample_{chat}_{index}", chat, index, f"{chat}/{name}", name, len(DOC), DATE),
            )
            file = path.parent / "media" / str(chat) / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(DOC)


def seed(root: Path, blank: Path, case: str) -> None:
    (root / DB.parent).mkdir(parents=True)
    shutil.copyfile(blank, root / DB)
    if case in ("import", "resume"):
        desktop(root, case == "resume")
        return
    if case == "html":
        folder = root / "desktop"
        (folder / "files").mkdir(parents=True)
        (folder / "files/sample.bin").write_bytes(DOC)
        html_pages(folder, merged=False)
        return
    populate(root / DB)
    if case == "export":
        # Python uses a signed, two-digit exponent in both kinds of export.
        # Its spelling in user text must pass through unchanged.
        with closing(sqlite3.connect(root / DB)) as db, db:
            db.execute(
                """INSERT INTO media_transcripts(
                       account_id,media_id,status,text,confidence,language_confidence,requested_at,completed_at,created_at)
                   VALUES(1,'sample_101_1','completed','Reading 1e-5',0.00001,0.875,?,?,?)""",
                (DATE, DATE, DATE),
            )
    if case == "merge":
        (root / SOURCE.parent).mkdir()
        shutil.copyfile(blank, root / SOURCE)
        populate(root / SOURCE, incoming=True)
    if case == "media":
        folder = root / MEDIA / "101"
        shared = root / MEDIA / "_shared"
        shared.mkdir()
        (folder / "found.bin").rename(shared / "found.bin")
        (folder / "absent.bin").unlink()
        with closing(sqlite3.connect(root / DB)) as db, db:
            db.execute("UPDATE media SET content_hash=? WHERE message_id=1", (hashlib.sha256(DOC).hexdigest(),))
            db.execute("UPDATE media SET downloaded=0 WHERE message_id=3")


def check_reference(root: Path, step: Step, *, stored_count: bool = False) -> None:
    """Guard against equivalent no-ops, partial setup and failures for the wrong reason."""
    with closing(sqlite3.connect(f"{(root / DB).as_uri()}?mode=ro", uri=True)) as db:

        def expect(query, expected):
            actual = db.execute(query).fetchall()
            if actual != expected:
                raise ValueError(f"{step.name}: {query} expected {expected!r}, found {actual!r}")

        name = step.name
        if name in ("html-missing-id", "html-preview"):
            for table in ("chats", "messages", "media", "sync_status"):
                expect(f"SELECT count(*) FROM {table}", [(0,)])
            if (root / MEDIA / str(GROUP)).exists():
                raise ValueError(f"{name}: reference wrote media before import")
        if name in ("html-load", "html-refuse", "html-merge", "html-json-first"):
            messages = [
                (GROUP, 1, None, "Nova started the chat", None),
                (GROUP, 2, "Nova", "Hello 🌍\none & two", None),
                (GROUP, 3, "Nova", "Caption", 2),
            ]
            chats = [(GROUP, "unknown", "Orbit & Co")]
            sync = [(GROUP, 3, 3)]
            if name in ("html-merge", "html-json-first"):
                messages.append((GROUP, 4, "Peer", "Added on merge", None))
                # The sync counter accumulates both complete batches (3 + 4).
                sync = [(GROUP, 4 if stored_count else 7, 4)]
            if name == "html-json-first":
                messages.append((101, 1, None, "JSON only", None))
                chats.append((101, "private", None))
                sync.append((101, 1, 1))
            expect("SELECT id,type,title FROM chats ORDER BY id", chats)
            expect("SELECT chat_id,id,sender_name,text,reply_to_msg_id FROM messages ORDER BY chat_id,id", messages)
            expect("SELECT date FROM messages WHERE id=2", [(DATE,)])
            expect(
                "SELECT date,raw_data FROM messages WHERE id=3",
                [("2024-03-04 12:31:00.000000", json.dumps({"forward_from_name": "Origin"}))],
            )
            expect("SELECT chat_id,message_count,last_message_id FROM sync_status ORDER BY chat_id", sync)
            path = f"{GROUP}/import_{GROUP}_3_sample.bin"
            expect(
                "SELECT chat_id,message_id,type,file_path,file_size,downloaded FROM media",
                [(GROUP, 3, "document", path, len(DOC), 1)],
            )
            if (root / MEDIA / path).read_bytes() != DOC:
                raise ValueError(f"{name}: reference lost HTML attachment")
        if name == "preview":
            expect("SELECT count(*) FROM messages", [(0,)])
        if name in ("load", "refuse", "retry-first", "retry-second", "edit", "interrupt", "resume"):
            size = {"interrupt": 500, "resume": 502}.get(name, 3)
            expect(
                "SELECT chat_id,count(*),max(id) FROM messages GROUP BY chat_id ORDER BY chat_id",
                [(GROUP, size, size), (101, 1, 1)],
            )
            sync = [(101, 1, 1)] if name == "interrupt" else [(GROUP, size, size), (101, 1, 1)]
            expect("SELECT chat_id,message_count,last_message_id FROM sync_status ORDER BY chat_id", sync)
            expect("SELECT count(*) FROM media", [(1,)])
            file = root / MEDIA / str(GROUP) / f"import_{GROUP}_1_sample.bin"
            if file.read_bytes() != DOC:
                raise ValueError("reference lost imported attachment")
            marker = ""
            if name in ("refuse", "retry-first", "interrupt"):
                data = (root / "desktop/result.json").read_bytes()
                marker = json.dumps(
                    {
                        "fingerprint": f"{len(data)}:{hashlib.sha256(data[: 1024 * 1024]).hexdigest()}",
                        "completed": [] if name == "refuse" else [101],
                        "started": 101 if name == "refuse" else GROUP,
                    }
                )
            expect("SELECT value FROM metadata WHERE key='import_progress'", [(marker,)])
        if name == "edit":
            expect("SELECT text FROM messages WHERE chat_id=101", [("Edited",)])
            expect("SELECT text FROM message_versions", [("Hello 🌍",)])
        if name in ("plan", "copy", "overlap"):
            accounts = [(1, "Local")] if name == "plan" else [(1, "Local"), (2, "Incoming")]
            expect("SELECT id,label FROM accounts ORDER BY id", accounts)
            expect("SELECT count(*) FROM messages", [(3 * len(accounts),)])
            if name != "plan" and (root / MEDIA / "202/found.bin").read_bytes() != DOC:
                raise ValueError("reference lost merged file")
        if name in ("archive", "filtered", "chat", "no-clobber"):
            file = {"archive": "archive.json", "filtered": "filtered.json"}.get(name, "chat.json")
            count = len(json.loads((root / file).read_bytes())["messages"])
            if count != (0 if name == "filtered" else 3):
                raise ValueError(f"unexpected reference message count in {file}: {count}")
        if name in ("inspect", "restore", "verify"):
            flags = [(1,), (1,), (0,)] if name == "inspect" else [(1,), (0,), (1,)]
            expect("SELECT downloaded FROM media ORDER BY message_id", flags)
            found = root / MEDIA / "101/found.bin"
            if name != "inspect" and (not found.is_symlink() or found.read_bytes() != DOC):
                raise ValueError("reference did not restore the shared file")
