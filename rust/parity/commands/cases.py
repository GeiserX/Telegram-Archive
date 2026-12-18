"""Fixed CLI inputs. Only the read-only archive commands run past argument parsing."""

import os
import sqlite3
from contextlib import closing
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path

# Exercise local options before the help action. No credentials, sessions or live dispatch.
COMMANDS = {
    "auth": "--qr",
    "backup": "",
    "schedule": "",
    "export": "-o out.json -c -42 -s 2020-01-01 -e 2020-02-01 --changed-since 2020-01-02",
    "export-chat": "--chat=-fixture --account 2 --format html --media photo,file --max-file-mb 50 "
    "--no-players --from 2020-01-01 --to 2020-01-31 --changed-since 2020-01-02 -o out.zip --force",
    "stats": "",
    "status": "--json",
    "check-media": "--repair -c -42",
    "list-chats": "",
    "import": "-p fixture --chat-id -42 --dry-run --skip-media --merge",
    "fill-gaps": "--chat-id -42 -t 0",
    "backfill-topics": "-c -42",
    "migrate": "",
    "merge": "--source other.db --source-media media --account fixture --add-missing-parents --dry-run",
    "reclassify-round-videos": "-c -42 --dry-run",
    "backfill-details": "-c -42 --apply",
}

DB = "backups/telegram_backup.db"


@dataclass(frozen=True)
class Case:
    name: str
    args: tuple[str, ...]
    code: int = 0  # Pin the Python oracle so setup errors cannot produce a false match.
    fixture: str = ""
    database: str = DB
    env: dict[str, str] = field(default_factory=dict)


def cases():
    yield Case("root", ())
    yield Case("help", ("--help",))
    for command, flags in COMMANDS.items():
        args = (command, *flags.split())
        yield Case(f"help-{command}", (*args, "--help"))
        yield Case(f"reject-{command}", (*args, "--unknown-option"), 2)
    for command in ("export", "export-chat", "backfill-topics", "import", "merge"):
        yield Case(f"required-{command}", (command,), 2)
    yield Case("unknown", ("unknown-command",), 2)
    yield Case("missing-value", ("--data-dir",), 2)
    yield Case("misplaced-global", ("stats", "--data-dir", "late"), 2)
    yield Case("bad-int", ("fill-gaps", "-t", "1.5"), 2)
    yield Case("bad-int-before-missing", ("fill-gaps", "-t", "1.5", "-c"), 2)
    yield Case("bad-choice-before-missing", ("export-chat", "--format", "csv", "--chat"), 2)
    yield Case("bad-choice", ("export-chat", "--chat", "fixture", "--format", "csv"), 2)
    yield Case("ambiguous", ("export-chat", "--ch", "fixture", "--help"), 2)
    yield Case("help-before-startup", ("--data-dir", "unused", "status", "-h"))
    yield Case("data-only", ("--data-dir", "new home"))
    yield Case("stats-fresh", ("stats",))
    yield Case("stats-empty", ("stats",), 0, "empty")
    yield Case("stats-cached", ("stats",), 0, "archive")
    yield Case("stats-zero-float", ("stats",), 0, "zero")
    yield Case("stats-integer", ("stats",), 0, "integer")
    yield Case("stats-invalid-cache", ("stats",), 0, "malformed")
    yield Case("list-fresh", ("list-chats",))
    yield Case("list-empty", ("list-chats",), 0, "empty")
    yield Case("list-populated", ("list-chats",), 0, "archive")
    # Both diagnostics include the previous scheduled fire. Keep the next
    # daily tick well outside the two command timeouts, even across midnight.
    schedule = f"0 {(datetime.now(UTC).hour + 12) % 24} * * *"
    for suffix, args in [("text", ("status",)), ("json", ("status", "--json"))]:
        yield Case(f"status-empty-{suffix}", args, 1, "empty")
        yield Case(f"status-healthy-{suffix}", args, 0, "archive")
        yield Case(f"status-stale-{suffix}", args, 1, "stale", env={"SCHEDULE": schedule})
    yield Case("status-fresh", ("status", "--json"), 1)
    yield Case("status-running", ("status",), 0, "running")
    yield Case("status-attempts", ("status",), 0, "archive", env={"MEDIA_MAX_DOWNLOAD_ATTEMPTS": "1"})
    yield Case("status-abbrev", ("status", "--js", "--json"), 0, "archive")
    yield Case("bad-cron", ("status",), 1, "empty", env={"SCHEDULE": "invalid"})
    yield Case("bad-config", ("stats",), 1, env={"TELEGRAM_API_ID": "invalid"})
    yield Case("bad-database", ("status", "--json"), 1, "broken")
    yield Case("check-fresh", ("check-media",), 1)
    yield Case("check-empty", ("check-media",), 1, "empty")
    yield Case("check-visible", ("check-media",), 0, "archive")
    yield Case("check-missing", ("check-media",), 1, "missing")
    yield Case("check-filter", ("check-media", "-c", "-42", "--chat-id=7"), 0, "missing")
    yield Case("check-unicode-int", ("check-media", "-c", "７"), 0, "missing")
    for state in ("fresh", "stale", "absent"):
        yield Case(f"heartbeat-{state}", ("check-health",), int(state != "fresh"), state)
    yield Case("path-new-parent", ("stats",), env={"DATABASE_PATH": "new/archive.db"})
    yield Case("path-empty", ("--data-dir=", "stats"), 0, "archive")
    yield Case("path-repeat", ("--data-dir", "unused", "--data-dir=sp ace", "stats"), 0, "archive", f"sp ace/{DB}")
    args = ("--data-dir", "elsewhere", "stats")
    paths = {"DB_PATH": "short.db", "DATABASE_DIR": "folder", "DATABASE_PATH": "long.db"}
    yield Case("path-url", args, 0, "archive", "url.db", {**paths, "DATABASE_URL": "sqlite:///url.db"})
    yield Case("path-long", args, 0, "archive", "long.db", paths)
    yield Case(
        "path-dir", args, 0, "archive", "folder/telegram_backup.db", {"DATABASE_DIR": "folder", "DB_PATH": "short.db"}
    )
    yield Case("path-short", args, 0, "archive", "short.db", {"DB_PATH": "short.db"})


def seed(case: Case, root: Path, template: Path):
    if case.args == ("check-health",):
        if case.fixture != "absent":
            beat = root / "heartbeat"
            beat.touch()
            if case.fixture == "stale":
                os.utime(beat, (1, 1))
        return
    if not case.fixture:
        return
    path = root / case.database
    path.parent.mkdir(parents=True, exist_ok=True)
    if case.fixture == "broken":
        path.write_bytes(b"invalid SQLite fixture")
        return
    path.write_bytes(template.read_bytes())
    if case.fixture == "empty":
        return
    # Message order intentionally disagrees with chat update order. Two accounts
    # share a private chat ID. Neither the name nor the last message can be folded.
    if case.args[0] == "check-media":
        media = root / "backups/media"
        media.mkdir(parents=True)
        if case.fixture != "missing":
            (media / "note.txt").write_bytes(b"test")
        (media / "marker").touch()
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript("""
            PRAGMA foreign_keys=ON;
            INSERT INTO accounts(id) VALUES (1), (2);
            INSERT INTO chats(account_id,id,ref,type,title,first_name,last_name,last_synced_message_id,updated_at) VALUES
              (1,-42,'fixtureA','group','Café 北',NULL,NULL,0,'2020-01-03 09:00:00.123456'),
              (1,7,'fixtureB','private',NULL,'First','One',0,'2020-01-02 09:00:00'),
              (2,7,'fixtureC','private',NULL,'Second',NULL,0,'2020-01-01 09:00:00');
            INSERT INTO messages(account_id,chat_id,id,date,is_pinned,is_outgoing) VALUES
              (1,-42,1,'2020-01-01 09:00:00',0,0),
              (2,7,1,'2020-01-03 09:00:00',0,0);
            INSERT INTO media(id,chat_id,message_id,type,file_path,file_size,downloaded,download_attempts,skip_reason) VALUES
              ('one',-42,1,'document','note.txt',4,1,0,NULL),
              ('two',-42,1,'video',NULL,NULL,0,1,NULL),
              ('three',-42,1,'photo',NULL,NULL,0,5,NULL),
              ('four',-42,1,'audio',NULL,NULL,0,0,'filtered'),
              ('five',-42,1,'poll',NULL,NULL,0,0,NULL);
        """)
        metadata = {
            "cached_stats": '{"chats":3,"messages":2,"media_files":1,"total_size_mb":12.25}',
            "last_backup_time": "2099-01-01T00:00:00Z",
            "stats_calculated_at": "2099-01-01T00:01:00Z",
            "listener_active_since_account_2": "2020-01-01T00:00:00Z",
            "listener_heartbeat_account_2": "2020-01-01T00:01:00Z",
            "listener_deletions_blocked_account_2": "13",
        }
        if case.fixture == "stale":
            metadata.update(last_backup_time="2020-01-01T00:00:00Z", stats_calculated_at="2019-12-31T00:00:00Z")
        else:
            metadata.update(listener_active_since="2099-01-01T00:00:00Z", listener_heartbeat="2099-01-01T00:00:00Z")
        if case.fixture == "running":
            metadata["backup_in_progress"] = "1"
            del metadata["stats_calculated_at"]
        if case.fixture == "integer":
            metadata["cached_stats"] = '{"total_size_mb":12}'
        if case.fixture == "zero":
            metadata["cached_stats"] = '{"total_size_mb":0.0}'
        if case.fixture == "malformed":
            metadata["cached_stats"] = "{"
        db.executemany("INSERT INTO metadata(key,value) VALUES (?,?)", metadata.items())
