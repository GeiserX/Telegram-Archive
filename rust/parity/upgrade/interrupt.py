# SPDX-License-Identifier: GPL-3.0-or-later
"""Migrate interrupted Python 9.14.2 SQLite archives with a candidate CLI, on copies only.

Every case builds one synthetic archive with the newest Python package: the
bundled Alembic migrations, then the real ``DatabaseAdapter`` writes in a
separate process. Most cases stop that process with SIGKILL while it holds a
write transaction or an un-checkpointed WAL. The source tree is then made
read-only and is never opened again. Each side gets its own byte copy. The
reference side runs ``python -m telegram_archive migrate`` and the candidate
side runs the candidate's ``migrate``. Both copies are reopened with the
original Python package (``migrate``, ``check-media``, ``status --json``), and
the driver compares committed rows, schema and media bytes. The source must
be byte-identical at the end.
"""

import argparse
import ast
import asyncio
import difflib
import hashlib
import json
import os
import re
import shlex
import shutil
import sqlite3
import stat
import subprocess
import sys
import time
from contextlib import closing
from datetime import datetime, timedelta
from pathlib import Path
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[3]
PYTHON = [sys.executable, "-B", "-m", "telegram_archive"]
SELF = [sys.executable, "-B", "-m", "rust.parity.upgrade.interrupt"]
TIMEOUT = 180

DB = Path("data/backups/telegram_backup.db")
MEDIA = DB.parent / "media"
SIDECARS = tuple(f"{DB.as_posix()}{suffix}" for suffix in ("", "-wal", "-shm"))
# Python 9.14.2 ships Alembic head 044, and so does ta_db::HEAD. A new
# revision on either side must fail here until the driver is reviewed.
HEAD = "044"
# The SQLite indexes v10 may add to a 9.x archive. Read from the one list
# ta-db's own schema test keeps, so this allowance cannot drift from it.
V10_INDEX_LIST = ROOT / "rust/crates/ta-db/tests/parity.py"


def v10_indexes(path: Path = V10_INDEX_LIST) -> frozenset[str]:
    for node in ast.parse(path.read_text()).body:
        if isinstance(node, ast.Assign) and [getattr(t, "id", None) for t in node.targets] == ["V10_INDEXES"]:
            return frozenset(ast.literal_eval(node.value))
    raise ValueError(f"{path}: no V10_INDEXES list")


V10_INDEXES = v10_indexes()
V10_INDEX_LINE = re.compile(r"^(?:[a-z-]+ )?schema \('index', '([^']+)'")


# The columns v10 adds to a 9.x table. Read from the same ta-db list as the
# indexes, so this allowance cannot drift from it.
def v10_columns(path: Path = V10_INDEX_LIST) -> tuple[tuple[str, str], ...]:
    for node in ast.parse(path.read_text()).body:
        if isinstance(node, ast.Assign) and [getattr(t, "id", None) for t in node.targets] == ["V10_COLUMNS"]:
            return tuple(ast.literal_eval(node.value))
    raise ValueError(f"{path}: no V10_COLUMNS list")


V10_COLUMNS = v10_columns()
# v10 adds each column as ALTER TABLE ... ADD COLUMN <name> VARCHAR(22).
V10_COLUMN_TYPE = "VARCHAR(22)"
V10_REF = re.compile(r"[A-Za-z0-9_-]{22}")
TABLE_LINE = re.compile(r"^(?P<label>(?:[a-z-]+ )?)(?P<table>[a-z_]+) (?P<rest>.*)$")
SCHEMA_LINE = re.compile(r"^(?P<label>(?:[a-z-]+ )?)schema (?P<row>\(.*\))$")


def without_v10_column(line: str) -> str:
    """The line without a v10 column; a row keeps one that is not a well-formed ref."""
    if (m := SCHEMA_LINE.match(line)) is not None:
        kind, name, table, sql = ast.literal_eval(m["row"])
        for v10_table, column in V10_COLUMNS:
            if kind == "table" and name == v10_table:
                sql = sql.replace(f", {column} {V10_COLUMN_TYPE}", "", 1)
        return f"{m['label']}schema {(kind, name, table, sql)!r}"
    if (m := TABLE_LINE.match(line)) is None:
        return line
    for v10_table, column in V10_COLUMNS:
        if m["table"] != v10_table:
            continue
        if m["rest"].startswith("columns "):
            columns = [name for name in ast.literal_eval(m["rest"].removeprefix("columns ")) if name != column]
            return f"{m['label']}{v10_table} columns {columns!r}"
        if m["rest"].startswith("{"):
            row = ast.literal_eval(m["rest"])
            if isinstance(row.get(column), str) and V10_REF.fullmatch(row[column]):
                del row[column]
                return f"{m['label']}{v10_table} {row!r}"
    return line


# v10's migrate publishes the database identity in BACKUP_PATH under this
# name (ta_db::identity MARKER). 9.x never writes it.
V10_MARKER = ".telegram-archive-database.json"


# A state line may carry one label ("tree", "resume", "no-repeats") before
# the entry, in this module's format or the backup driver's JSON one.
ENTRY_LINE = re.compile(r"^(?:[a-z-]+ )?(?:(?P<kind>file|directory|link) (?P<name>\S+)|(?P<json>\[.*\]))")


def entry_of(line: str) -> tuple[str, str] | None:
    """The (kind, name) a tree line describes, or None for any other state line."""
    m = ENTRY_LINE.match(line)
    if m is None:
        return None
    if m["kind"]:
        return m["kind"], m["name"]
    try:
        entry = json.loads(m["json"])
    except ValueError:
        return None
    if not (isinstance(entry, list) and len(entry) >= 2 and all(isinstance(e, str) for e in entry[:2])):
        return None
    return {"sha256": "file", "symlink": "link"}.get(entry[0], entry[0]), entry[1]


V10_MARKER_PATHS = frozenset({(*DB.parent.parts, V10_MARKER), ("backup", V10_MARKER)})
THUMBNAIL_CACHE_ROOTS = ((*MEDIA.parts, ".thumbs"), ("backup", "media", ".thumbs"))


def is_v10_marker(line: str) -> bool:
    """A file line for the identity record at the backup root."""
    entry = entry_of(line)
    return entry is not None and entry[0] == "file" and Path(entry[1]).parts in V10_MARKER_PATHS


def is_thumbnail_cache(line: str) -> bool:
    """An entry under the configured media/.thumbs cache directory."""
    entry = entry_of(line)
    if entry is None:
        return False
    parts = Path(entry[1]).parts
    return any(parts[: len(root)] == root for root in THUMBNAIL_CACHE_ROOTS)


def without_v10_indexes(state: list[str]) -> list[str]:
    """The candidate's state without the v10 indexes, columns and identity record it may add; anything else still differs."""
    return [
        without_v10_column(line)
        for line in state
        if ((m := V10_INDEX_LINE.match(line)) is None or m[1] not in V10_INDEXES) and not is_v10_marker(line)
    ]


ACCOUNT = 1
PEER = 303
PRIVATE = 101
GROUP = -1000000000202
DATE = datetime(2024, 3, 4, 12, 30)
COMMITTED_GROUP = 50  # interrupt: committed before the held transaction
HELD = 4000  # interrupt: rows inside the transaction that never commits
BATCH = 200  # checkpoint: messages per committed batch
BATCHES = 3
CHECKPOINTED = 2  # batches covered by the last sync_status checkpoint
FILL = "x" * 400  # forces page spills into the WAL while the transaction is open

# Telethon's smallest part size. A stopped download ends on a multiple of it
# (telegram_archive.media_integrity.CUT_SHORT_GRAIN).
GRAIN = 128 * 1024
CLIP = (
    b"\x00\x00\x00\x10ftypisom\x00\x00\x02\x00"
    + (8 + 200_000).to_bytes(4, "big")
    + b"mdat"
    + bytes(range(256)) * 781
    + bytes(64)
    + b"\x00\x00\x00\x10moov\x00\x00\x00\x08free"
)
FILES = (
    # name, media type, mime, message id, bytes
    ("doc.bin", "document", "application/octet-stream", 1, b"\x00synthetic document\xff"),
    ("gone.bin", "document", "application/octet-stream", 2, b"\x01synthetic missing file\xfe"),
    ("linked.bin", "document", "application/octet-stream", 3, b"\x02synthetic linked file\xfd"),
    ("clip.mp4", "video", "video/mp4", 4, CLIP),
)
LATE = ("late.bin", "document", "application/octet-stream", 5, b"\x03synthetic late file\xfc")

CASES = {
    "interrupt": "SIGKILL inside insert_messages_batch with spilled, uncommitted WAL frames",
    "checkpoint": "SIGKILL during a backup run: rows past the sync checkpoint, WAL never checkpointed",
    "checkpoint-noshm": "the checkpoint archive with its -shm file lost",
    "media": "clean archive with a missing file, a broken _shared link, a cut-short MP4 and a late file",
    "readonly": "the checkpoint archive migrated in place on read-only copies",
}
KILLED = {"interrupt", "checkpoint", "checkpoint-noshm", "readonly"}


# ---------------------------------------------------------------------------
# Processes


def environment(root: Path) -> dict[str, str]:
    """A private home, an explicit SQLite path, no dotenv and no inherited account settings."""
    return {
        "HOME": str(root),
        "PATH": os.defpath,
        "PYTHONPATH": str(ROOT),
        "PYTHON_DOTENV_DISABLED": "1",
        "PYTHONNOUSERSITE": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
        "TZ": "UTC",
        "DATABASE_PATH": str(root / DB),
    }


def invoke(root: Path, command: list[str], args: tuple[str, ...]) -> subprocess.CompletedProcess:
    return subprocess.run(
        [*command, "--data-dir", "data", *args],
        cwd=root,
        env=environment(root),
        capture_output=True,
        timeout=TIMEOUT,
    )


def migrate_blank(root: Path) -> Path:
    """One reference migration, copied into every case."""
    (root / DB.parent).mkdir(parents=True)
    result = invoke(root, PYTHON, ("migrate",))
    if result.returncode:
        raise RuntimeError(
            f"Reference migration failed ({result.returncode}): {result.stderr.decode(errors='replace')}"
        )
    return root / DB


def run_writer(source: Path, case: str) -> dict:
    """Run the real Python writer. Kill it once it reports that it holds its state."""
    report_path = source.parent / f"{source.name}-writer.json"
    log_path = source.parent / f"{source.name}-writer.log"
    with open(log_path, "wb") as log:
        process = subprocess.Popen(
            [*SELF, "--writer", case, "--report", str(report_path)],
            cwd=source,
            env=environment(source),
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        try:
            deadline = time.monotonic() + TIMEOUT
            while time.monotonic() < deadline:
                status = process.poll()
                if case in KILLED and report_path.exists():
                    process.kill()
                    process.wait(timeout=TIMEOUT)
                    break
                if status is not None:
                    if case in KILLED or status or not report_path.exists():
                        raise ValueError(
                            f"writer for {case} exited {status} before holding its state:\n"
                            + log_path.read_text(errors="replace")
                        )
                    break
                time.sleep(0.05)
            else:
                raise ValueError(f"writer for {case} did not reach its hold point in {TIMEOUT}s")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=TIMEOUT)
    return json.loads(report_path.read_bytes())


# ---------------------------------------------------------------------------
# Writer (runs in its own process with the reference interpreter)


def message(chat: int, number: int, fill: str = "") -> dict:
    return {
        "id": number,
        "chat_id": chat,
        "sender_id": PEER,
        "sender_name": "Peer",
        "date": DATE + timedelta(minutes=number),
        "text": f"{chat}:{number} – 🌍 {fill}",
        "raw_data": {},
        "is_outgoing": 0,
    }


def publish(path: Path, report: dict) -> None:
    partial = path.with_name(path.name + ".tmp")
    partial.write_text(json.dumps(report), encoding="utf-8")
    os.replace(partial, path)


async def write(case: str, report_path: Path) -> None:
    """Build the case archive through the 9.14.2 adapter, then hold or exit."""
    from sqlalchemy import event
    from sqlalchemy.ext.asyncio import AsyncSession

    from telegram_archive.db import DatabaseAdapter, close_database, init_database

    path = Path(os.environ["DATABASE_PATH"])
    wal = path.with_name(path.name + "-wal")
    media = path.parent / "media"
    manager = await init_database()
    holder = None
    if case in KILLED:
        # A second, idle connection stops SQLite from checkpointing and
        # deleting the WAL when the adapter's NullPool connections close.
        holder = sqlite3.connect(path, isolation_level=None)
        holder.execute("PRAGMA wal_autocheckpoint=0")
        holder.execute("SELECT count(*) FROM sqlite_schema").fetchall()

    @event.listens_for(manager.engine.sync_engine, "connect")
    def pressure(dbapi_connection, _record):
        # Registered after the package's own listener, so this runs last on
        # every new connection: no automatic checkpoints, and a page cache
        # small enough that an open transaction spills frames into the WAL.
        cursor = dbapi_connection.cursor()
        cursor.execute("PRAGMA wal_autocheckpoint=0")
        cursor.execute("PRAGMA cache_size=16")
        cursor.execute("PRAGMA cache_spill=16")
        cursor.close()

    def wal_size() -> int:
        return wal.stat().st_size if wal.exists() else 0

    db = DatabaseAdapter(manager)
    await db.upsert_user({"id": PEER, "first_name": "Peer", "is_bot": False})
    await db.upsert_chat({"id": PRIVATE, "type": "private", "first_name": "Nova"}, account_id=ACCOUNT)
    await db.upsert_chat({"id": GROUP, "type": "group", "title": "Group"}, account_id=ACCOUNT)
    await db.insert_messages_batch([message(PRIVATE, n) for n in range(1, 6)], account_id=ACCOUNT)
    files = (*FILES, LATE) if case == "media" else FILES
    for name, kind, mime, number, data in files:
        file = media / str(PRIVATE) / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(data)
        await db.insert_media(
            {
                "id": f"upgrade_{PRIVATE}_{number}",
                "message_id": number,
                "chat_id": PRIVATE,
                "type": kind,
                "file_name": name,
                "file_path": f"{PRIVATE}/{name}",
                "file_size": len(data),
                "mime_type": mime,
                "content_hash": hashlib.sha256(data).hexdigest(),
                # The late file is on disk but the row was never marked.
                "downloaded": name != LATE[0],
                "download_date": DATE,
            },
            account_id=ACCOUNT,
        )
    await db.update_sync_status(PRIVATE, 5, 5, account_id=ACCOUNT)
    await db.set_metadata("last_backup_time", "2024-03-04T12:30:00Z")
    await db.set_metadata("backup_in_progress", "0")
    report: dict = {"case": case}

    if case == "media":
        await close_database()
        publish(report_path, report)
        return

    if case == "interrupt":
        group = [message(GROUP, n) for n in range(1, COMMITTED_GROUP + 1)]
        await db.insert_messages_batch(group, account_id=ACCOUNT)
        await db.update_sync_status(GROUP, COMMITTED_GROUP, COMMITTED_GROUP, account_id=ACCOUNT)
        report["wal_at_commit"] = wal_size()

        async def hold(session):
            # Every statement of the batch has run on the session's open
            # transaction. Report, then never commit.
            report["wal_at_hold"] = wal_size()
            report["held"] = [COMMITTED_GROUP + 1, COMMITTED_GROUP + HELD]
            publish(report_path, report)
            await asyncio.Event().wait()

        AsyncSession.commit = hold
        held = [message(GROUP, n, FILL) for n in range(COMMITTED_GROUP + 1, COMMITTED_GROUP + HELD + 1)]
        await db.insert_messages_batch(held, account_id=ACCOUNT)
        raise RuntimeError("the held transaction returned")

    # A backup run as telegram_backup.py records it: the run start, the
    # in-progress flag, committed batches and a lagging sync checkpoint.
    await db.set_metadata("last_backup_time", "2024-03-05T08:00:00Z")
    await db.set_metadata("backup_in_progress", "1")
    for index in range(BATCHES):
        first = index * BATCH + 1
        await db.insert_messages_batch([message(GROUP, n) for n in range(first, first + BATCH)], account_id=ACCOUNT)
        if index + 1 == CHECKPOINTED:
            done = CHECKPOINTED * BATCH
            await db.update_sync_status(GROUP, done, done, account_id=ACCOUNT)
    report["wal_at_hold"] = wal_size()
    publish(report_path, report)
    # The open ``holder`` stays referenced in this frame until SIGKILL.
    await asyncio.Event().wait()
    holder.close()


# ---------------------------------------------------------------------------
# Archive trees


def entries(root: Path):
    for child in root.iterdir():
        yield child
        if not child.is_symlink() and child.is_dir():
            yield from entries(child)


def fingerprint(root: Path, *, archive: bool = True, metadata: bool = False) -> list[str]:
    """Every entry with its bytes. ``archive=False`` leaves out the SQLite files."""
    lines = []
    for path in sorted(entries(root)):
        name = path.relative_to(root).as_posix()
        if not archive and name in SIDECARS:
            continue
        info = path.lstat()
        extra = f" mode={stat.S_IMODE(info.st_mode):o} mtime={info.st_mtime_ns}" if metadata else ""
        if stat.S_ISLNK(info.st_mode):
            lines.append(f"link {name} -> {os.readlink(path)!r}{extra}")
        elif stat.S_ISDIR(info.st_mode):
            lines.append(f"directory {name}{extra}")
        elif stat.S_ISREG(info.st_mode):
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            lines.append(f"file {name} {info.st_size} {digest}{extra}")
        else:
            raise ValueError(f"unexpected file type at {name}")
    return lines


def clone(source: Path, target: Path) -> None:
    """Copy bytes, directories and literal link targets. New entries are writable."""
    target.mkdir()
    for path in sorted(entries(source)):
        copy = target / path.relative_to(source)
        if path.is_symlink():
            copy.symlink_to(os.readlink(path))
        elif path.is_dir():
            copy.mkdir()
        else:
            shutil.copyfile(path, copy, follow_symlinks=False)


def lock(root: Path) -> None:
    """Files 0444 and directories 0555, deepest first. Links are left alone."""
    paths = sorted(entries(root), key=lambda p: len(p.parts), reverse=True)
    for path in paths:
        if not path.is_symlink():
            path.chmod(0o555 if path.is_dir() else 0o444)
    root.chmod(0o555)
    if os.access(root, os.W_OK) or any(os.access(p, os.W_OK) for p in paths if not p.is_symlink()):
        raise ValueError(f"cannot make {root} read-only for this user")


def unlock(root: Path) -> None:
    root.chmod(0o755)
    for path in sorted(entries(root), key=lambda p: len(p.parts)):
        if not path.is_symlink():
            path.chmod(0o755 if path.is_dir() else 0o644)


def disturb_media(source: Path) -> None:
    folder = source / MEDIA / str(PRIVATE)
    (folder / "gone.bin").unlink()
    shared = source / MEDIA / "_shared"
    shared.mkdir()
    (shared / "other.bin").write_bytes(b"\x04unrelated shared file\xfb")
    (folder / "linked.bin").unlink()
    (folder / "linked.bin").symlink_to("../_shared/linked.bin")
    (folder / "clip.mp4").write_bytes(CLIP[:GRAIN])


# ---------------------------------------------------------------------------
# Reading committed state


def dump(path: Path) -> list[str]:
    """Committed schema and rows. Runs inside the reference interpreter (``--dump``)."""
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"expected regular database {path}")
    lines = []
    with closing(sqlite3.connect(path)) as db:
        lines.append(f"journal_mode {db.execute('PRAGMA journal_mode').fetchone()[0]}")
        lines.append(f"integrity {db.execute('PRAGMA integrity_check').fetchall()!r}")
        for row in db.execute(
            "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name"
        ):
            lines.append(f"schema {row!r}")
        tables = db.execute(
            "SELECT name FROM pragma_table_list WHERE schema='main' AND type='table' AND name NOT GLOB 'sqlite_*'"
        ).fetchall()
        for (table,) in sorted(tables):
            escaped = table.replace('"', '""')
            cursor = db.execute(f'SELECT * FROM "{escaped}"')
            columns = [column[0] for column in cursor.description]
            lines.append(f"{table} columns {columns!r}")
            lines.extend(sorted(f"{table} {dict(zip(columns, values, strict=True))!r}" for values in cursor))
    return lines


def reopen(root: Path, label: str) -> list[str]:
    """Reopen one side with the original Python package. Exit statuses and output are state."""
    state = []
    result = subprocess.run(
        [*SELF, "--dump", str(root / DB)], cwd=root, env=environment(root), capture_output=True, timeout=TIMEOUT
    )
    if result.returncode:
        raise ValueError(f"{label}: dump failed: {result.stderr.decode(errors='replace')}")
    state.extend(f"after-migrate {line}" for line in result.stdout.decode().splitlines())
    for args in (("migrate",), ("check-media",), ("status", "--json")):
        result = invoke(root, PYTHON, args)
        state.append(f"python {' '.join(args)} exit {result.returncode}")
        output = result.stdout.decode(errors="replace")
        if args[0] == "status" and result.stdout.strip():
            try:
                payload = json.loads(output)
            except ValueError:
                payload = None
            if isinstance(payload, dict):
                # The file size follows checkpoints and page reuse, not committed state.
                payload.get("database", {}).pop("size_bytes", None)
                output = json.dumps(payload, indent=1, sort_keys=True)
            # The schedule problem names the latest expected fire time, which
            # follows the wall clock. The two sides can straddle a boundary.
            output = re.sub(r"expected at [0-9T:.+-]+", "expected at <schedule fire>", output)
        state.extend(f"python {args[0]} | {line}" for line in output.splitlines())
    result = subprocess.run(
        [*SELF, "--dump", str(root / DB)], cwd=root, env=environment(root), capture_output=True, timeout=TIMEOUT
    )
    if result.returncode:
        raise ValueError(f"{label}: dump after reopen failed: {result.stderr.decode(errors='replace')}")
    state.extend(f"after-reopen {line}" for line in result.stdout.decode().splitlines())
    state.extend(f"tree {line}" for line in fingerprint(root, archive=False))
    return state


def check_reference(case: str, path: Path, report: dict) -> None:
    """Reject a setup that did not produce the state the case claims to test."""
    with closing(sqlite3.connect(path)) as db:

        def expect(query, expected):
            actual = db.execute(query).fetchall()
            if actual != expected:
                raise ValueError(f"{case}: {query} expected {expected!r}, found {actual!r}")

        expect("PRAGMA integrity_check", [("ok",)])
        expect("SELECT version_num FROM alembic_version", [(HEAD,)])
        group = {"interrupt": COMMITTED_GROUP, "media": 0}.get(case, BATCH * BATCHES)
        counts = [(PRIVATE, 5, 1, 5)] + ([(GROUP, group, 1, group)] if group else [])
        expect(
            "SELECT chat_id,count(*),min(id),max(id) FROM messages GROUP BY chat_id ORDER BY chat_id", sorted(counts)
        )
        sync = [(PRIVATE, 5, 5)]
        if case == "interrupt":
            sync.append((GROUP, COMMITTED_GROUP, COMMITTED_GROUP))
        elif case != "media":
            sync.append((GROUP, CHECKPOINTED * BATCH, CHECKPOINTED * BATCH))
        expect("SELECT chat_id,last_message_id,message_count FROM sync_status ORDER BY chat_id", sorted(sync))
        running = "0" if case in ("interrupt", "media") else "1"
        expect("SELECT value FROM metadata WHERE key='backup_in_progress'", [(running,)])
        files = sorted((name, int(name != LATE[0])) for name, *_ in ((*FILES, LATE) if case == "media" else FILES))
        expect("SELECT file_name,downloaded FROM media ORDER BY file_name", files)
    if case == "interrupt":
        if report.get("held") != [COMMITTED_GROUP + 1, COMMITTED_GROUP + HELD]:
            raise ValueError(f"interrupt: writer did not reach the held commit: {report!r}")
        if not report["wal_at_hold"] > report["wal_at_commit"]:
            raise ValueError(f"interrupt: the open transaction spilled no frames into the WAL: {report!r}")


def check_wal_only(case: str, source: Path, scratch: Path) -> None:
    """Prove the committed rows live only in the WAL: the main file alone holds none."""
    wal = source / f"{DB}-wal"
    shm = source / f"{DB}-shm"
    if not wal.is_file() or wal.stat().st_size == 0:
        raise ValueError(f"{case}: no WAL left behind by the killed writer")
    if shm.exists() != (case != "checkpoint-noshm"):
        raise ValueError(f"{case}: unexpected -shm state")
    scratch.mkdir()
    shutil.copyfile(source / DB, scratch / "main.db")
    with closing(sqlite3.connect(scratch / "main.db")) as db:
        count = db.execute("SELECT count(*) FROM messages").fetchone()[0]
    if count:
        raise ValueError(f"{case}: {count} messages were checkpointed into the main file")


def check_media_reference(case: str, lines: list[str]) -> None:
    """The reference check-media must see the damage the case planted, and nothing else."""
    text = "\n".join(lines)
    status = next(line for line in lines if line.startswith("python check-media exit"))
    expected = {
        "Files in place": 1 if case == "media" else 4,
        "Missing files": int(case == "media"),
        "Broken links": int(case == "media"),
    }
    if case == "media":
        expected |= {"Cut short": 1, "File back at its path": 1}
    for label, count in expected.items():
        if not re.search(rf"python check-media \| \s*{label}:\s+{count}\b", text):
            raise ValueError(f"{case}: reference check-media did not report {label} = {count}")
    if status != f"python check-media exit {int(case == 'media')}":
        raise ValueError(f"{case}: reference {status}")


# ---------------------------------------------------------------------------
# One case


def compare(base: Path, blank: Path, case: str, candidate: list[str]) -> int:
    source = base / "source"
    (source / DB.parent).mkdir(parents=True)
    # Both CLIs create this empty sibling during --data-dir setup.
    (source / "data/session").mkdir()
    shutil.copyfile(blank, source / DB)
    report = run_writer(source, case)
    if case == "checkpoint-noshm":
        (source / f"{DB}-shm").unlink()
    if case == "media":
        disturb_media(source)
    try:
        lock(source)
        return run_case(base, source, case, candidate, report)
    finally:
        unlock(source)


def run_case(base: Path, source: Path, case: str, candidate: list[str], report: dict) -> int:
    original = fingerprint(source, metadata=True)
    media = fingerprint(source, archive=False)
    if case in KILLED:
        check_wal_only(case, source, base / "main-only")
    baseline = base / "baseline"
    clone(source, baseline)
    result = subprocess.run(
        [*SELF, "--dump", str(baseline / DB)],
        cwd=baseline,
        env=environment(baseline),
        capture_output=True,
        timeout=TIMEOUT,
    )
    if result.returncode:
        raise ValueError(f"{case}: baseline dump failed: {result.stderr.decode(errors='replace')}")
    committed = result.stdout.decode().splitlines()
    check_reference(case, baseline / DB, report)

    failures = 0
    states = []
    for label, command in (("python", PYTHON), ("candidate", candidate)):
        root = base / label
        clone(source, root)
        if case == "readonly":
            lock(root)
            before = fingerprint(root, metadata=True)
        result = invoke(root, command, ("migrate",))
        state = [f"migrate exit {result.returncode}"]
        if result.returncode and case != "readonly":
            print(f"{label} migrate returned {result.returncode}")
            print((result.stdout + result.stderr).decode(errors="replace"))
            failures += 1
        if case == "readonly":
            after = fingerprint(root, metadata=True)
            unlock(root)
            if after != before:
                print(f"{label} changed its read-only copy:")
                print(*difflib.unified_diff(before, after, "before", "after", n=0, lineterm=""), sep="\n")
                failures += 1
        tree = fingerprint(root, archive=False)
        if label != "python":
            tree = [line for line in tree if not is_v10_marker(line)]
        if tree != media:
            print(f"{label} migrate changed media:")
            print(*difflib.unified_diff(media, tree, "source", label, n=0, lineterm=""), sep="\n")
            failures += 1
        state.extend(reopen(root, label))
        if label == "python":
            check_media_reference(case, state)
            rows = [line.removeprefix("after-migrate ") for line in state if line.startswith("after-migrate ")]
            if rows != committed:
                # Alembic at head is a no-op. Anything else is a reference problem.
                print("python migrate changed committed state:")
                print(*difflib.unified_diff(committed, rows, "baseline", "python", n=0, lineterm=""), sep="\n")
                failures += 1
        states.append(state if label == "python" else without_v10_indexes(state))
    if states[0] != states[1]:
        print(*difflib.unified_diff(*states, "python", "candidate", n=0, lineterm=""), sep="\n")
        failures += 1
    if fingerprint(source, metadata=True) != original:
        print(f"{case}: the original archive changed")
        print(
            *difflib.unified_diff(original, fingerprint(source, metadata=True), "before", "after", n=0, lineterm=""),
            sep="\n",
        )
        failures += 1
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--candidate", type=Path, help="trusted local Rust telegram-archive executable")
    parser.add_argument("--case", choices=CASES, action="append", help="repeat to select cases (default all)")
    parser.add_argument("--writer", choices=CASES, help=argparse.SUPPRESS)
    parser.add_argument("--report", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--dump", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.writer:
        asyncio.run(write(args.writer, args.report))
        return 0
    if args.dump:
        print(*dump(args.dump), sep="\n")
        return 0
    if args.candidate is None:
        parser.error("--candidate is required")
    if hasattr(os, "geteuid") and os.geteuid() == 0:
        parser.error("run as an ordinary user: root ignores the read-only permissions this matrix tests")
    binary = str(args.candidate.resolve(strict=True))
    failures = 0
    with TemporaryDirectory(prefix="upgrade-interrupt-") as tmp:
        root = Path(tmp).resolve()
        blank = migrate_blank(root / "blank")
        for case in args.case or CASES:
            print(f"{case}: {CASES[case]}", flush=True)
            with TemporaryDirectory(dir=root) as base:
                try:
                    failed = compare(Path(base), blank, case, [binary])
                except (OSError, sqlite3.Error, ValueError, KeyError, subprocess.TimeoutExpired) as error:
                    print(f"{case} failed: {error}")
                    failed = 1
                if failed:
                    print(
                        "Reproduce:",
                        shlex.join(
                            [*SELF[:1], "-m", "rust.parity.upgrade.interrupt", "--candidate", binary, "--case", case]
                        ),
                    )
                    failures += 1
    print(f"{failures} case(s) failed")
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main())
