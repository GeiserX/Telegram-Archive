# SPDX-License-Identifier: GPL-3.0-or-later
"""Upgrade parity: Python Alembic against the Rust CLI on identical copies of one old archive.

For each backend the driver takes one old archive, makes two identical copies,
upgrades the first with ``python -m telegram_archive migrate`` and the second
with ``<rust> migrate``, and then requires that

* every table, column and row agrees, including viewer ACLs (viewer_accounts,
  viewer_sessions, push_subscriptions) and share links (viewer_tokens), with
  generated chat references bound to their account and chat;
* every file under the backup directory keeps its path, kind, mode, SHA-256 and
  literal symlink target, and every ``*_path`` value resolves to the same file;
* a second Rust migration changes nothing;
* Python opens the Rust result: its own ``migrate`` changes nothing, Alembic
  reports the Python head and every ORM model loads every row;
* with ``--viewer``, the Python and native viewers answer the same HTTP questions
  identically on disposable clones of both copies, after the migrations and
  again after Python reopened the Rust copy (``answers.py``);
* with ``--published-9``, the published Python 9.14.2 image, started with its own
  entrypoint and command on a fresh Rust-upgraded copy, refuses or changes
  nothing: every row, schema object and backup file stays as Rust left it.

The old archive is either built here from synthetic rows at an old Alembic
revision, or passed in: an already-populated SQLite file, or a template database
in a disposable PostgreSQL cluster that listens only on a Unix socket. Nothing
here opens a network connection, reads credentials or contacts any service.

Usage and the meaning of each check: see ``main`` and the notes beside this file.
"""

import argparse
import ast
import hashlib
import json
import os
import re
import runpy
import shlex
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
from collections import Counter
from contextlib import closing, contextmanager
from dataclasses import dataclass, field, replace
from datetime import UTC, date, datetime, time, timedelta
from decimal import Decimal
from pathlib import Path, PurePosixPath
from unittest.mock import patch
from urllib.parse import quote, urlencode
from uuid import UUID

ROOT = Path(__file__).resolve().parents[3]
DATABASE = "telegram_backup.db"
SIDECARS = ("", "-wal", "-shm", "-journal")
EXPECTED_VERSION = "9.14.2"
DEFAULT_REVISION = "021"
# 010 is the first revision with share tokens; 022 adds chat references, which
# a synthetic seed cannot generate the way the application does.
FIXTURE_REVISIONS = tuple(f"{rev:03}" for rev in range(10, 22))
DEFAULT_PREFIXES = ("/data/backups/media",)
PG_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,62}")
REF = re.compile(r"[A-Za-z0-9_-]{22}")
REF_TOKEN = re.compile(r"(?<![A-Za-z0-9_-])[A-Za-z0-9_-]{22}(?![A-Za-z0-9_-])")
TIMESTAMP = re.compile(r"\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?")
SAMPLES = 5
CLIP = 300
PUBLISHED_9 = "published-9-start"
# v10's migrate publishes the database identity in BACKUP_PATH under this name
# (rust/crates/ta-db/src/identity.rs, MARKER). 9.x never writes it, so only the
# Rust copy holds it. The name is matched, never the contents: those belong to
# ta_db::identity and change with it.
V10_MARKER = ".telegram-archive-database.json"
# Columns v10 adds to a 9.14.2 table. 9.x has no value to compare with, so every
# Rust value must be an opaque 22-character reference, unique in its table.
# chat_folders.ref is the account-qualified folder reference of issue #719,
# filled by v10's migrate (rust/crates/ta-db/src/migrate.rs). The list is read
# from the one ta-db's schema test keeps, as rust.parity.upgrade.interrupt does,
# so it cannot drift. images.py ships that file with this one (REFERENCE_FILES).
V10_COLUMN_LIST = ROOT / "rust/crates/ta-db/tests/parity.py"


def v10_columns(path: Path = V10_COLUMN_LIST) -> tuple[tuple[str, str], ...]:
    for node in ast.parse(path.read_text(encoding="utf-8")).body:
        if isinstance(node, ast.Assign) and [getattr(t, "id", None) for t in node.targets] == ["V10_COLUMNS"]:
            return tuple(ast.literal_eval(node.value))
    raise ValueError(f"{path}: no V10_COLUMNS list")


V10_COLUMNS = v10_columns()
# Lines the 9.14.2 entrypoint prints once it has reached the archive. Without
# one of them the image never ran against the copy, and an unchanged archive
# proves nothing.
PUBLISHED_9_REACHED = ("SQLite database found at ", "Connecting to PostgreSQL at ")
# docker run's own failures: no image, no entrypoint, no command.
DOCKER_RUN_FAILED = (125, 126, 127)


class SetupError(Exception):
    """The comparison could not start: bad arguments, fixture or environment."""


class StepFailed(Exception):
    """A migration or helper process exited nonzero or timed out."""


# ---------------------------------------------------------------------------
# Targets: one archive on one backend
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Cluster:
    socket: Path
    user: str = "synthetic"
    port: int = 5432

    def url(self, dbname: str) -> str:
        query = urlencode({"host": str(self.socket), "port": self.port})
        return f"postgresql://{quote(self.user, safe='')}@/{quote(dbname, safe='')}?{query}"


@contextmanager
def pg_connect(cluster: Cluster, dbname: str, *, autocommit: bool = False):
    import psycopg2

    # libpq reads PGHOST, PGHOSTADDR, PGSERVICE, PGPASSFILE and friends. Inherit none.
    with patch.dict(os.environ, {"HOME": str(cluster.socket)}, clear=True):
        db = psycopg2.connect(host=str(cluster.socket), port=cluster.port, user=cluster.user, dbname=dbname)
    db.autocommit = autocommit
    with closing(db):
        yield db


@dataclass(frozen=True)
class Target:
    """One archive: a directory whose ``backups/`` holds media and, for SQLite, the database."""

    backend: str
    root: Path
    dbname: str | None = None
    cluster: Cluster | None = None
    database: Path | None = None

    @property
    def backups(self) -> Path:
        return self.root / "backups"

    @property
    def media(self) -> Path:
        return self.backups / "media"

    @property
    def sqlite_file(self) -> Path:
        return self.database or self.backups / DATABASE

    def url(self) -> str:
        if self.backend == "sqlite":
            return f"sqlite:///{self.sqlite_file}"
        return self.cluster.url(self.dbname)

    def excluded(self) -> set[str]:
        """Backup-tree entries represented by committed rows instead of bytes."""
        if self.backend != "sqlite" or self.sqlite_file.parent != self.backups:
            return set()
        return {self.sqlite_file.name + suffix for suffix in SIDECARS}


# ---------------------------------------------------------------------------
# Processes
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Window:
    """Wall-clock interval (naive UTC) of one migration process."""

    start: datetime
    end: datetime

    def contains(self, value: datetime) -> bool:
        # SQLite CURRENT_TIMESTAMP truncates to whole seconds.
        return self.start.replace(microsecond=0) <= value <= self.end + timedelta(seconds=1)


def utc_now() -> datetime:
    return datetime.now(UTC).replace(tzinfo=None)


def clean_env(target: Target, *, python: bool, repo: Path) -> dict[str, str]:
    env = {
        "HOME": str(target.root),
        "PATH": os.defpath,
        "TZ": "UTC",
        "LC_ALL": "C.UTF-8",
        "PYTHON_DOTENV_DISABLED": "1",
        "DATABASE_URL": target.url(),
        "BACKUP_PATH": str(target.backups),
    }
    if python:
        env["PYTHONPATH"] = os.pathsep.join(filter(None, (str(repo), os.environ.get("PYTHONPATH"))))
    return env


@dataclass
class Runner:
    repo: Path
    rust: Path
    timeout: float
    steps: list = field(default_factory=list)

    def run(self, label: str, argv: list[str], *, cwd: Path, env: dict[str, str]) -> tuple[Window, str]:
        start = utc_now()
        try:
            proc = subprocess.run(
                argv,
                cwd=cwd,
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                errors="replace",
                timeout=self.timeout,
            )
        except subprocess.TimeoutExpired as error:
            self.steps.append({"label": label, "argv": argv, "returncode": None, "timeout": self.timeout})
            raise StepFailed(f"{label}: timed out after {self.timeout} s") from error
        end = utc_now()
        self.steps.append(
            {
                "label": label,
                "argv": argv,
                "cwd": str(cwd),
                "returncode": proc.returncode,
                "seconds": round((end - start).total_seconds(), 3),
                "stdout": proc.stdout[-2000:],
                "stderr": proc.stderr[-4000:],
            }
        )
        if proc.returncode:
            raise StepFailed(f"{label}: exit {proc.returncode}: {proc.stderr.strip()[-CLIP:]}")
        return Window(start, end), proc.stdout

    def helper(self, label: str, target: Target, *args: str) -> str:
        argv = [sys.executable, str(Path(__file__).resolve()), "--helper", *args]
        return self.run(label, argv, cwd=self.repo, env=clean_env(target, python=True, repo=self.repo))[1]

    def python_migrate(self, label: str, target: Target) -> Window:
        argv = [sys.executable, "-m", "telegram_archive", "migrate"]
        return self.run(label, argv, cwd=self.repo, env=clean_env(target, python=True, repo=self.repo))[0]

    def python_unstamped(self, label: str, target: Target) -> Window:
        """Use the Python image's revision detector for pre-Alembic archives."""
        env = clean_env(target, python=True, repo=self.repo)
        # Extract just the image's revision detection. Its launcher needs
        # GNU realpath and its URL parser ignores PostgreSQL socket options.
        # Use the same private connections as the comparison for this step.
        script = (self.repo / "scripts/entrypoint.sh").read_text()
        if target.cluster is None:
            snippet = script.split("conn = sqlite3.connect(db_path)", 1)[1]
            connect = "import sqlite3; conn = sqlite3.connect(os.environ['DATABASE_PATH'])"
            env["DATABASE_PATH"] = str(target.sqlite_file)
        else:
            snippet = script.split("cur = conn.cursor()", 1)[1]
            connect = "import psycopg2; conn = psycopg2.connect(os.environ['DATABASE_URL']); cur = conn.cursor()"
        stamp = snippet.split("# Now run normal Alembic upgrade", 1)[0].replace(r"\"", '"')
        if "stamp_version" not in stamp or "conn.close()" not in stamp:
            raise SetupError("unrecognized 9.x image revision detector")
        self.run(
            label + " (stamp)", [sys.executable, "-c", "import os\n" + connect + "\n" + stamp], cwd=self.repo, env=env
        )
        return self.python_migrate(label, target)

    def rust_migrate(self, label: str, target: Target) -> Window:
        # cwd is the copy, so no project .env is in reach even if dotenv were on.
        argv = [str(self.rust), "migrate"]
        return self.run(label, argv, cwd=target.root, env=clean_env(target, python=False, repo=self.repo))[0]

    def published_start(self, label: str, target: Target, args) -> dict:
        """Start the published 9.14.2 image on one copy with its own entrypoint, as a deployment would.

        No network, a read-only root and only the copy (and the cluster socket)
        mounted. The credentials are synthetic: the scheduler cannot reach
        Telegram, so it either stops or keeps retrying until the time limit.
        """
        name = f"ta-published9-{os.getpid()}-{target.backend}"
        env = {
            "HOME": "/tmp",
            "TZ": "UTC",
            "PYTHON_DOTENV_DISABLED": "1",
            "SESSION_DIR": "/tmp/session",
            "BACKUP_PATH": str(target.backups),
            "TELEGRAM_API_ID": "12345",
            "TELEGRAM_API_HASH": "x",
            "TELEGRAM_PHONE": "+1",
        }
        mounts = [target.root]
        if target.cluster is None:
            env.update(DB_TYPE="sqlite", DATABASE_PATH=str(target.sqlite_file))
        else:
            # The entrypoint's URL parser drops socket options; a socket directory as the host works.
            env.update(
                DB_TYPE="postgresql",
                POSTGRES_HOST=str(target.cluster.socket),
                POSTGRES_PORT=str(target.cluster.port),
                POSTGRES_USER=target.cluster.user,
                POSTGRES_DB=target.dbname,
            )
            mounts.append(target.cluster.socket)
        argv = [
            str(args.docker),
            "run",
            "--rm",
            "--name",
            name,
            "--pull",
            "never",
            "--network",
            "none",
            "--user",
            f"{os.getuid()}:{os.getgid()}",
            "--read-only",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,size=64m",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--pids-limit",
            "512",
            "--label",
            "ta-upgrade-images=1",
        ]
        for path in mounts:
            argv += ["--mount", f"type=bind,source={path},target={path}"]
        for key, value in sorted(env.items()):
            argv += ["--env", f"{key}={value}"]
        argv += [args.published_9, *args.published_9_command]
        docker_env = {"PATH": os.environ.get("PATH", os.defpath), "HOME": str(args.docker_home)}
        for key in ("DOCKER_HOST", "DOCKER_CONFIG", "DOCKER_CONTEXT"):
            if key in os.environ:
                docker_env[key] = os.environ[key]
        record = {"label": label, "argv": argv, "seconds_allowed": args.published_9_seconds}
        try:
            proc = subprocess.run(
                argv,
                env=docker_env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                errors="replace",
                timeout=args.published_9_seconds,
            )
            record.update(returncode=proc.returncode, stdout=proc.stdout, stderr=proc.stderr)
            record["outcome"] = "refused" if proc.returncode else "exited"
        except subprocess.TimeoutExpired as error:
            # Still running at the limit: it neither refused nor stopped. Remove it, then judge the data.
            record.update(
                returncode=None,
                stdout=text_of(error.stdout),
                stderr=text_of(error.stderr),
                outcome="running",
            )
            removed = subprocess.run(
                [str(args.docker), "rm", "--force", "--volumes", name],
                env=docker_env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                errors="replace",
                timeout=self.timeout,
            )
            record["removed"] = removed.returncode
            if removed.returncode != 0:
                inspect = subprocess.run(
                    [str(args.docker), "inspect", "--format", "{{.State.Running}}", name],
                    env=docker_env,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    errors="replace",
                    timeout=self.timeout,
                )
                if inspect.returncode == 0 or "no such" not in inspect.stderr.lower():
                    self.steps.append(
                        {**record, "stdout": record["stdout"][-2000:], "stderr": record["stderr"][-4000:]}
                    )
                    raise StepFailed(f"{label}: could not stop timed-out container {name} (rm={removed.returncode})")
        output = record["stdout"] + record["stderr"]
        record["reached_archive"] = any(line in output for line in PUBLISHED_9_REACHED)
        self.steps.append({**record, "stdout": record["stdout"][-2000:], "stderr": record["stderr"][-4000:]})
        return record


# ---------------------------------------------------------------------------
# Values
# ---------------------------------------------------------------------------


def encode(value):
    """A JSON value that keeps the database type and the exact value."""
    match value:
        case None:
            return None
        case bool():
            return ["bool", value]
        case int():
            return ["int", str(value)]
        case float():
            return ["float", repr(value)]
        case Decimal():
            return ["decimal", str(value)]
        case str():
            return ["text", value]
        case bytes() | bytearray() | memoryview():
            return ["bytes", bytes(value).hex()]
        case datetime():
            return ["datetime", value.isoformat()]
        case date():
            return ["date", value.isoformat()]
        case time():
            return ["time", value.isoformat()]
        case timedelta():
            return ["interval", repr(value.total_seconds())]
        case UUID():
            return ["uuid", str(value)]
        case dict() | list():
            return ["json", json.dumps(value, sort_keys=True, ensure_ascii=False)]
    raise TypeError(f"unsupported column value type {type(value).__name__}")


def as_timestamp(cell) -> datetime | None:
    if not cell or cell[0] not in {"text", "datetime"}:
        return None
    if cell[0] == "text" and not TIMESTAMP.fullmatch(cell[1]):
        return None
    try:
        value = datetime.fromisoformat(cell[1])
    except ValueError:
        return None
    if value.tzinfo is not None:
        value = value.astimezone(UTC).replace(tzinfo=None)
    return value


def mask_time(cell, windows: tuple[Window, ...]):
    """Mask a timestamp the migration itself wrote, keeping its storage format."""
    value = as_timestamp(cell)
    if value is None or not any(window.contains(value) for window in windows):
        return cell
    shape = re.sub(r"\d", "9", cell[1]) if cell[0] == "text" else "datetime"
    return ["migration-time", shape]


def bind_refs(chats: list[dict]) -> tuple[dict[str, str], list[str]]:
    """Map each generated chats.ref to a placeholder for its account and chat, plus any errors."""
    found: dict[str, str] = {}
    errors: list[str] = []
    keys = set()
    for row in chats:
        ref = row.get("ref")
        key = (row.get("account_id"), row.get("id"))
        if not isinstance(ref, str) or not REF.fullmatch(ref):
            errors.append(f"malformed chats.ref for {key!r}")
        elif ref in found or key in keys:
            errors.append(f"duplicate chats.ref or chat key {key!r}")
        else:
            keys.add(key)
            found[ref] = f"<ref:{key[0]}:{key[1]}>"
    return found, sorted(errors)


def unbind(cell, refs: dict[str, str]):
    if not refs or not cell or cell[0] not in {"text", "json"}:
        return cell
    replaced = REF_TOKEN.sub(lambda m: refs.get(m.group(0), m.group(0)), cell[1])
    return cell if replaced == cell[1] else [cell[0], replaced]


# ---------------------------------------------------------------------------
# Files
# ---------------------------------------------------------------------------


def sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def manifest(root: Path, excluded: set[str] = frozenset()) -> dict[str, list]:
    """Every entry below root, without following links: kind, mode, hash or link target."""
    found: dict[str, list] = {}

    def walk(directory: Path) -> None:
        with os.scandir(directory) as entries:
            for entry in sorted(entries, key=lambda e: e.name):
                path = Path(entry.path)
                name = path.relative_to(root).as_posix()
                if directory == root and entry.name in excluded:
                    continue
                info = path.lstat()
                mode = stat.S_IMODE(info.st_mode)
                if stat.S_ISLNK(info.st_mode):
                    found[name] = ["symlink", os.readlink(path)]
                elif stat.S_ISDIR(info.st_mode):
                    found[name] = ["dir", oct(mode)]
                    walk(path)
                elif stat.S_ISREG(info.st_mode):
                    found[name] = ["file", oct(mode), info.st_size, sha256(path)]
                else:
                    found[name] = ["other", stat.filemode(info.st_mode)]

    if root.is_symlink() or root.exists():
        walk(root)
    return found


def resolve_path(value: str, media: Path, prefixes: tuple[str, ...]) -> list:
    """Where a stored media path lands inside one archive copy, and what it holds."""
    for prefix in prefixes:
        prefix = prefix.rstrip("/")
        if value == prefix or value.startswith(prefix + "/"):
            relative = value[len(prefix) :].lstrip("/")
            break
    else:
        if value.startswith("/"):
            return ["external"]
        relative = value
    if ".." in PurePosixPath(relative).parts:
        return ["escapes"]
    lexical = media / relative
    link = os.readlink(lexical) if lexical.is_symlink() else None
    real = lexical.resolve()
    if not real.is_relative_to(media.resolve()):
        return ["escapes", link]
    if real.is_file():
        return ["file", sha256(real), link]
    if real.is_dir():
        return ["dir", link]
    return ["dangling", link] if link is not None else ["missing"]


def path_columns(columns: list[str]) -> list[str]:
    return [name for name in columns if name == "file_path" or name.endswith("_path")]


# ---------------------------------------------------------------------------
# Dumps
# ---------------------------------------------------------------------------


@dataclass
class Dump:
    tables: dict[str, list[str]] = field(default_factory=dict)
    rows: dict[str, Counter] = field(default_factory=dict)
    paths: Counter = field(default_factory=Counter)
    files: dict[str, list] = field(default_factory=dict)
    checks: dict[str, object] = field(default_factory=dict)  # must agree
    notes: dict[str, object] = field(default_factory=dict)  # reported when they differ
    baselines: dict[tuple, str] = field(default_factory=dict)  # verified clocks for the viewer comparison


def sqlite_open(path: Path) -> sqlite3.Connection:
    if not path.is_file():
        raise SetupError(f"SQLite archive not found: {path}")
    return sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)


def sqlite_read(target: Target):
    """(tables, reader, checks, notes) for one SQLite archive, read-only."""
    conn = sqlite_open(target.sqlite_file)
    with closing(conn):
        schema = conn.execute("SELECT type, name, tbl_name, sql FROM sqlite_schema").fetchall()
        virtual = {
            name for kind, name, _, sql in schema if kind == "table" and (sql or "").startswith("CREATE VIRTUAL")
        }
        shadow = {f"{name}_{suffix}" for name in virtual for suffix in ("data", "idx", "content", "docsize", "config")}
        names = sorted(
            name
            for kind, name, _, _ in schema
            if kind == "table" and not name.startswith("sqlite_") and name not in virtual | shadow
        )
        data = {}
        for name in names:
            cursor = conn.execute(f'SELECT * FROM "{name}"')
            data[name] = ([d[0] for d in cursor.description], cursor.fetchall())
        objects = sorted(
            (kind, name, table, normalize_sql(sql))
            for kind, name, table, sql in schema
            if kind in {"trigger", "view"} or name in virtual
        )
        fk = Counter(json.dumps([t, p, i]) for t, _, p, i in conn.execute("PRAGMA foreign_key_check"))
        checks = {
            "integrity": [row[0] for row in conn.execute("PRAGMA integrity_check")],
            "foreign_key_violations": sorted(fk.items()),
            "objects": [list(entry[:3]) for entry in objects],
        }
        pragmas = {
            name: conn.execute(f"PRAGMA {name}").fetchone()[0]
            for name in ("journal_mode", "user_version", "application_id", "auto_vacuum", "page_size", "encoding")
        }
        sequence = []
        if conn.execute("SELECT 1 FROM sqlite_schema WHERE name='sqlite_sequence'").fetchone():
            sequence = sorted(conn.execute("SELECT name, seq FROM sqlite_sequence").fetchall())
        notes = {"object_sql": [list(e) for e in objects], "pragmas": pragmas, "sqlite_sequence": sequence}
    return data, checks, notes


def pg_read(target: Target):
    from psycopg2 import sql

    with pg_connect(target.cluster, target.dbname) as db:
        db.set_session(readonly=True)
        with db.cursor() as cursor:
            cursor.execute("SELECT tablename FROM pg_tables WHERE schemaname='public' ORDER BY 1")
            names = [name for (name,) in cursor.fetchall()]
            data = {}
            for name in names:
                cursor.execute(sql.SQL("SELECT * FROM public.{}").format(sql.Identifier(name)))
                data[name] = ([d[0] for d in cursor.description], cursor.fetchall())
            cursor.execute(
                """SELECT c.relname, t.tgname, pg_get_triggerdef(t.oid) FROM pg_trigger t
                   JOIN pg_class c ON c.oid=t.tgrelid JOIN pg_namespace n ON n.oid=c.relnamespace
                   WHERE n.nspname='public' AND NOT t.tgisinternal"""
            )
            triggers = sorted(("trigger", name, table, normalize_sql(text)) for table, name, text in cursor.fetchall())
            cursor.execute("SELECT viewname, definition FROM pg_views WHERE schemaname='public'")
            views = sorted(("view", name, name, normalize_sql(text)) for name, text in cursor.fetchall())
            cursor.execute(
                """SELECT p.proname, pg_get_function_identity_arguments(p.oid), p.prosrc FROM pg_proc p
                   JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname='public' AND p.prokind='f'"""
            )
            functions = sorted(
                ("function", f"{name}({args})", "", normalize_sql(src)) for name, args, src in cursor.fetchall()
            )
            cursor.execute("SELECT extname FROM pg_extension ORDER BY 1")
            extensions = [name for (name,) in cursor.fetchall()]
            cursor.execute(
                """SELECT s.relname, t.relname, a.attname FROM pg_class s
                   JOIN pg_namespace n ON n.oid=s.relnamespace AND n.nspname='public'
                   LEFT JOIN pg_depend d ON d.objid=s.oid AND d.classid='pg_class'::regclass
                        AND d.refclassid='pg_class'::regclass AND d.deptype IN ('a','i')
                   LEFT JOIN pg_class t ON t.oid=d.refobjid
                   LEFT JOIN pg_attribute a ON a.attrelid=t.oid AND a.attnum=d.refobjsubid
                   WHERE s.relkind='S' ORDER BY 1"""
            )
            sequences, unsafe = {}, []
            for seq, table, column in cursor.fetchall():
                cursor.execute(sql.SQL("SELECT last_value, is_called FROM public.{}").format(sql.Identifier(seq)))
                last, called = cursor.fetchone()
                following = last + 1 if called else last
                sequences[seq] = [table, column, following]
                if table and column:
                    cursor.execute(
                        sql.SQL("SELECT max({}) FROM public.{}").format(sql.Identifier(column), sql.Identifier(table))
                    )
                    (top,) = cursor.fetchone()
                    if top is not None and following <= top:
                        unsafe.append([seq, table, column, following, top])
            cursor.execute("SHOW TimeZone")
            (zone,) = cursor.fetchone()
        db.rollback()
    objects = triggers + views + functions
    checks = {
        "objects": [list(entry[:3]) for entry in objects],
        "extensions": extensions,
        "sequences_behind_rows": unsafe,
    }
    notes = {"object_sql": [list(e) for e in objects], "sequences_next": sequences, "server_timezone": zone}
    return data, checks, notes


def normalize_sql(text: str | None) -> str:
    return " ".join((text or "").replace('"', "").split()).rstrip(";").lower()


def reaction_key(row: dict) -> tuple:
    # The multi-account migration assigns legacy rows to account 1.
    return (row.get("account_id", ["int", "1"])[1], row["chat_id"][1], row["message_id"][1], row["emoji"][1])


def undated_baselines(original: Dump) -> set[tuple]:
    """Only 037 groups without history or any source date need the clock."""
    undated, dated = set(), set()
    for encoded in original.rows.get("reactions", {}):
        row = json.loads(encoded)
        key = reaction_key(row)
        if row.get("created_at") is None and row.get("removed_at") is None:
            undated.add(key)
        else:
            dated.add(key)
    undated.difference_update(dated)
    for encoded in original.rows.get("reaction_history", {}):
        undated.discard(reaction_key(json.loads(encoded)))
    return undated


def baseline_clock(cell, windows: tuple[Window, ...]) -> str | None:
    value = as_timestamp(cell)
    if value is None:
        return None
    # Only SQLite CURRENT_TIMESTAMP loses the fractional part of the start.
    truncated = cell[0] == "text" and len(cell[1]) == 19
    if any((w.start.replace(microsecond=0) if truncated else w.start) <= value <= w.end for w in windows):
        return value.isoformat()
    return None


def dump(
    target: Target, prefixes: tuple[str, ...], windows: tuple[Window, ...] = (), *, original: Dump | None = None
) -> Dump:
    """Read one archive copy completely. With windows, mask migration-time stamps."""
    data, checks, notes = sqlite_read(target) if target.backend == "sqlite" else pg_read(target)
    result = Dump(checks=checks, notes=notes)
    refs, result.checks["chat_ref_errors"] = {}, []
    if "chats" in data and "ref" in data["chats"][0]:
        columns, rows = data["chats"]
        refs, result.checks["chat_ref_errors"] = bind_refs([dict(zip(columns, row, strict=True)) for row in rows])
    fallbacks = undated_baselines(original) if original is not None and windows else set()
    for table, (columns, rows) in sorted(data.items()):
        result.tables[table] = sorted(columns)
        counter = Counter()
        paths = path_columns(columns)
        # Some adapters set wall-clock defaults while seeding. Source cells
        # must survive exactly even if a migration starts in the same second.
        existing = set()
        if original is not None:
            for encoded in original.rows.get(table, {}):
                for field_name, old in json.loads(encoded).items():
                    if as_timestamp(old) is not None:
                        existing.add((field_name, old[1]))
        for row in rows:
            record = {}
            for column, value in zip(columns, row, strict=True):
                cell = unbind(encode(value), refs)
                record[column] = (
                    mask_time(cell, windows)
                    if windows
                    and (table, column) != ("reaction_history", "observed_at")
                    and as_timestamp(cell) is not None
                    and (column, cell[1]) not in existing
                    else cell
                )
                if column in paths and isinstance(value, str):
                    resolved = resolve_path(value, target.media, prefixes)
                    result.paths[json.dumps([table, column, value, resolved])] += 1
            # A copied created_at or removed_at can land inside just one
            # migration window. Compare it literally, even in the seed second.
            if (
                table == "reaction_history"
                and fallbacks
                and record["source"] == ["text", "baseline"]
                and record["count"] != ["int", "0"]
                and reaction_key(record) in fallbacks
            ):
                if stamp := baseline_clock(record["observed_at"], windows):
                    result.baselines[reaction_key(record)] = stamp
                    record["observed_at"] = ["migration-time", "037-baseline"]
                else:
                    result.checks["invalid_baseline_time"] = True
            counter[json.dumps(record, sort_keys=True, ensure_ascii=False)] += 1
        result.rows[table] = counter
    result.files = manifest(target.backups, target.excluded())
    return result


# ---------------------------------------------------------------------------
# Comparison
# ---------------------------------------------------------------------------


def clip(text: str) -> str:
    return text if len(text) <= CLIP else text[:CLIP] + f"...(+{len(text) - CLIP} chars)"


def counter_diff(left: Counter, right: Counter) -> tuple[Counter, Counter]:
    return left - right, right - left


def diff(left: Dump, right: Dump, names: tuple[str, str]) -> tuple[list[dict], list[dict]]:
    """(findings, notes) between two dumps. Any finding fails the comparison."""
    a, b = names
    findings, notes = [], []

    def finding(kind, **detail):
        findings.append({"kind": kind, **detail})

    for table in sorted(set(left.tables) ^ set(right.tables)):
        finding("table-only-in", table=table, side=a if table in left.tables else b)
    for table in sorted(set(left.tables) & set(right.tables)):
        if left.tables[table] != right.tables[table]:
            finding(
                "columns",
                table=table,
                **{
                    f"only_{a}": sorted(set(left.tables[table]) - set(right.tables[table])),
                    f"only_{b}": sorted(set(right.tables[table]) - set(left.tables[table])),
                },
            )
            continue
        extra, missing = counter_diff(left.rows[table], right.rows[table])
        if extra or missing:
            finding(
                "rows",
                table=table,
                **{
                    f"count_{a}": left.rows[table].total(),
                    f"count_{b}": right.rows[table].total(),
                    f"only_{a}": extra.total(),
                    f"only_{b}": missing.total(),
                    f"sample_{a}": [clip(row) for row in sorted(extra)[:SAMPLES]],
                    f"sample_{b}": [clip(row) for row in sorted(missing)[:SAMPLES]],
                },
            )
    extra, missing = counter_diff(left.paths, right.paths)
    if extra or missing:
        finding(
            "media-paths",
            **{
                f"sample_{a}": [clip(p) for p in sorted(extra)[:SAMPLES]],
                f"sample_{b}": [clip(p) for p in sorted(missing)[:SAMPLES]],
            },
        )
    for name in sorted(set(left.files) | set(right.files)):
        if left.files.get(name) != right.files.get(name):
            finding("file", path=name, **{a: left.files.get(name), b: right.files.get(name)})
    for key in sorted(set(left.checks) | set(right.checks)):
        if left.checks.get(key) != right.checks.get(key):
            finding("check", check=key, **{a: left.checks.get(key), b: right.checks.get(key)})
    for key in sorted(set(left.notes) | set(right.notes)):
        if left.notes.get(key) != right.notes.get(key):
            notes.append({"kind": "note", "note": key, a: left.notes.get(key), b: right.notes.get(key)})
    return findings, notes


def expect_v10_marker(found: tuple[list[dict], list[dict]]) -> tuple[list[dict], list[dict]]:
    """Python against Rust: the identity record Rust alone added at the backup root is a note.

    The record counts only as a regular file at the root, absent on the Python side.
    Any other extra file, or the record anywhere else or as another kind, stays a finding.
    """
    findings, notes = [], list(found[1])
    for item in found[0]:
        rust = item.get("rust")
        if (
            item["kind"] == "file"
            and item["path"] == V10_MARKER
            and item.get("python") is None
            and isinstance(rust, list)
            and rust[:1] == ["file"]
        ):
            notes.append({"kind": "note", "note": "v10-identity-record", "path": V10_MARKER})
        else:
            findings.append(item)
    return findings, notes


def expect_v10_columns(python: Dump, rust: Dump) -> tuple[Dump, list[dict], list[dict]]:
    """(Rust dump without the v10 columns Python lacks, findings for their values, notes).

    A finding counts NULL, malformed and repeated values; it never carries a value.
    """
    findings, notes = [], []
    tables, rows = dict(rust.tables), dict(rust.rows)
    for table, column in V10_COLUMNS:
        if column not in tables.get(table, ()) or column in python.tables.get(table, ()):
            continue
        tables[table] = [name for name in tables[table] if name != column]
        kept, seen, bad = Counter(), Counter(), Counter()
        for encoded, count in rust.rows[table].items():
            record = json.loads(encoded)
            cell = record.pop(column)
            if cell is None:
                bad["null"] += count
            elif cell[0] != "text" or not REF.fullmatch(cell[1]):
                bad["malformed"] += count
            else:
                seen[cell[1]] += count
            kept[json.dumps(record, sort_keys=True, ensure_ascii=False)] += count
        bad["repeated"] = sum(count for count in seen.values() if count > 1)
        rows[table] = kept
        if +bad:
            findings.append({"kind": "v10-column", "table": table, "column": column, **+bad})
        notes.append({"kind": "note", "note": "v10-column", "table": table, "column": column})
    return replace(rust, tables=tables, rows=rows), findings, notes


def expect_v10_schema(found: list[dict], notes: list[dict]) -> list[dict]:
    """Schema findings without the v10 columns ``expect_v10_columns`` accepted."""
    accepted = {f"column-only-in-alembic:{n['table']}.{n['column']}" for n in notes if n.get("note") == "v10-column"}
    return [item for item in found if item.get("key") not in accepted]


def own_checks(result: Dump, side: str) -> list[dict]:
    """Findings that hold for a single archive regardless of the other side."""
    findings = []
    if result.checks.get("integrity", ["ok"]) != ["ok"]:
        findings.append({"kind": "integrity", "side": side, "detail": result.checks["integrity"][:SAMPLES]})
    if result.checks.get("invalid_baseline_time"):
        findings.append({"kind": "invalid-baseline-time", "side": side})
    if result.checks.get("chat_ref_errors"):
        findings.append({"kind": "chat-refs", "side": side, "detail": result.checks["chat_ref_errors"][:SAMPLES]})
    if result.checks.get("sequences_behind_rows"):
        findings.append(
            {"kind": "sequence-behind-rows", "side": side, "detail": result.checks["sequences_behind_rows"]}
        )
    return findings


def schema_diff(repo: Path, left: Target, right: Target) -> list[dict]:
    """The project's own reflected-schema comparison (tests/test_schema_parity.py)."""
    if str(repo) not in sys.path:
        sys.path.insert(0, str(repo))
    # Same isolation as the subprocesses: no dotenv, no inherited libpq settings.
    env = {"HOME": str(left.root), "PATH": os.defpath, "TZ": "UTC", "PYTHON_DOTENV_DISABLED": "1"}
    with patch.dict(os.environ, env, clear=True):
        parity = runpy.run_path(str(repo / "tests" / "test_schema_parity.py"))
        before, after = parity["_snapshot"](left.url()), parity["_snapshot"](right.url())
    if right.backend == "postgres":
        # 9.x has no completion-time index. Keep checking the exact keys
        # and uniqueness, and still flag changes to any existing index.
        name = "ix_media_transcripts_event_at"
        indexes = after.get("media_transcripts", {}).get("indexes", {})
        if name not in before.get("media_transcripts", {}).get("indexes", {}) and indexes.get(name) == {
            "columns": ["completed_at", "id"],
            "unique": False,
        }:
            del indexes[name]
    found = parity["_diff"](before, after)
    return [{"kind": "schema", "key": key, "detail": text} for key, text in sorted(found.items())]


# ---------------------------------------------------------------------------
# Synthetic fixture
# ---------------------------------------------------------------------------

T0 = "2020-01-02 03:04:05"
T1 = "2020-02-03 04:05:06.123456"
T2 = "2021-03-04 05:06:07"
PRIVATE, GROUP, FORUM, BROADCAST = 1001, -2002, -1000000003003, -1000000004004
BIG_ID = 9007199254740993  # above the exact integer range of an IEEE 754 double

FILES = {
    "1001/photo_1.jpg": b"synthetic photo one\n",
    "-2002/report.bin": bytes(range(256)),
    "-1000000003003/a_sticker.webm": b"synthetic webm sticker",
    "4004/123456789012_legacy.jpg": b"synthetic file in a stale positive folder",
    "avatars/chats/-2002_55.jpg": b"synthetic avatar without a row",
}
LINKS = {"shared/photo_1.jpg": "../1001/photo_1.jpg", "shared/dangling.jpg": "../gone/none.jpg"}


def stamp(**row):
    return {"created_at": T0, "updated_at": T0, **row}


def fixture_rows(media: Path, *, orphans: bool) -> list[tuple[str, dict]]:
    """Synthetic rows in insertion order. Keys a revision lacks are dropped on insert."""
    digest = {name: hashlib.sha256(data).hexdigest() for name, data in FILES.items()}

    def media_row(media_id, chat, message, kind, path, name=None, mime=None, downloaded=1, **extra):
        data = FILES.get(path) if path else None
        stored = str(media / path) if path and not path.startswith(("/", "rel:")) else path
        if stored and stored.startswith("rel:"):
            stored = stored[4:]
        return (
            "media",
            {
                "id": media_id,
                "message_id": message,
                "chat_id": chat,
                "type": kind,
                "file_path": stored,
                "file_name": name,
                "file_size": len(data) if data is not None else None,
                "mime_type": mime,
                "content_hash": digest.get(path),
                "downloaded": downloaded,
                "download_date": T1 if downloaded else None,
                "download_attempts": 1 if downloaded else 2,
                "created_at": T0,
                **extra,
            },
        )

    def message(chat, mid, text, sender=None, **extra):
        row = {
            "id": mid,
            "chat_id": chat,
            "sender_id": sender,
            "date": T0,
            "text": text,
            "raw_data": json.dumps({"synthetic": True, "id": mid}),
            "is_outgoing": 0,
            "is_pinned": 0,
            "is_deleted": 0,
            "created_at": T0,
            **extra,
        }
        return ("messages", row)

    rows = [
        ("users", stamp(id=1001, first_name="Synthetic", last_name="Peer", username="synthetic_peer", is_bot=0)),
        ("users", stamp(id=1002, first_name="Second", is_bot=0)),
        ("users", stamp(id=1003, first_name="Robot", username="synthetic_bot", is_bot=1)),
        (
            "chats",
            stamp(id=PRIVATE, type="private", first_name="Synthetic", last_name="Peer", last_synced_message_id=3),
        ),
        (
            "chats",
            stamp(id=GROUP, type="group", title="Synthetic group", participants_count=3, last_synced_message_id=5),
        ),
        (
            "chats",
            stamp(
                id=FORUM,
                type="channel",
                title="Synthetic forum",
                username="synthetic_forum",
                last_synced_message_id=11,
                is_forum=1,
            ),
        ),
        (
            "chats",
            stamp(
                id=BROADCAST,
                type="channel",
                title="Synthetic broadcast",
                last_synced_message_id=100,
                is_archived=1,
                updated_at=T2,
            ),
        ),
        message(PRIVATE, 1, "orchard plain", 1001, sender_name="Synthetic Peer"),
        message(PRIVATE, 2, "astral \U0001d11e text", None, is_outgoing=1, reply_to_msg_id=1, edit_date=T1),
        message(PRIVATE, 3, "deleted later", 1001, is_deleted=1, deleted_at=T2),
        message(PRIVATE, BIG_ID, "big identifier", 1001),
        message(GROUP, 1, "garden", 1002),
        message(GROUP, 2, "bot reply", 1003, reply_to_msg_id=1, reply_to_text="garden"),
        message(GROUP, 5, None, 1002, raw_data='{"action_type": "user_left"}'),
        message(GROUP, 6, "broken raw data", 1002, raw_data="broken"),
        message(FORUM, 10, "topic root", 1001, is_pinned=1),
        message(FORUM, 11, "topic reply", 1002, reply_to_msg_id=10, reply_to_top_id=10),
        message(BROADCAST, 100, "broadcast post", None, is_pinned=1, forward_from_id=1002),
        media_row("m-photo", PRIVATE, 1, "photo", "1001/photo_1.jpg", "photo_1.jpg", "image/jpeg", width=4, height=3),
        media_row("m-doc", GROUP, 1, "document", "-2002/report.bin", "report.bin", "application/octet-stream"),
        media_row("m-sticker", FORUM, 10, "video", "-1000000003003/a_sticker.webm", "a_sticker.webm", "video/webm"),
        media_row("m-legacy", BROADCAST, 100, "photo", "4004/123456789012_legacy.jpg", "legacy.jpg", "image/jpeg"),
        media_row("m-shared", PRIVATE, 2, "photo", "shared/photo_1.jpg", "photo_1.jpg", "image/jpeg"),
        media_row("m-dangling", GROUP, 2, "photo", "shared/dangling.jpg", "dangling.jpg", "image/jpeg"),
        media_row("m-relative", PRIVATE, BIG_ID, "document", "rel:1001/photo_1.jpg", "photo_1.jpg"),
        media_row("m-docker", GROUP, 6, "document", "/data/backups/media/-2002/report.bin", "report.bin"),
        media_row("m-pending", FORUM, 11, "document", None, "pending.bin", downloaded=0, skip_reason="too_large"),
        (
            "reactions",
            {"message_id": 1, "chat_id": PRIVATE, "emoji": "\U0001f44d", "count": 2, "user_id": 1002, "created_at": T0},
        ),
        ("reactions", {"message_id": 1, "chat_id": GROUP, "emoji": "custom_73", "count": 1, "created_at": T1}),
        (
            "reactions",
            {"message_id": 1, "chat_id": GROUP, "emoji": "❤", "count": 3, "created_at": T0, "removed_at": T2},
        ),
        ("reactions", {"message_id": 100, "chat_id": BROADCAST, "emoji": "\U0001f525", "count": 5, "created_at": T0}),
        (
            "message_versions",
            {
                "message_id": 2,
                "chat_id": PRIVATE,
                "date": T0,
                "text": "old text",
                "change_hash": "h1",
                "captured_at": T1,
            },
        ),
        ("forum_topics", stamp(id=10, chat_id=FORUM, title="Synthetic topic", icon_color=7, is_pinned=1, date=T0)),
        ("chat_folders", stamp(id=3, title="Synthetic folder", emoticon="\U0001f4c1", sort_order=1)),
        ("chat_folder_members", {"folder_id": 3, "chat_id": GROUP}),
        ("chat_folder_members", {"folder_id": 3, "chat_id": PRIVATE}),
        ("sync_status", {"chat_id": PRIVATE, "last_message_id": 3, "last_sync_date": T1, "message_count": 4}),
        ("sync_status", {"chat_id": GROUP, "last_message_id": 6, "last_sync_date": T1, "message_count": 4}),
        ("metadata", {"key": "cached_stats", "value": '{"chats": 4}'}),
        ("metadata", {"key": "stats_calculated_at", "value": T1}),
        ("metadata", {"key": "keep", "value": "synthetic"}),
        # ACL: explicit chats, all chats, an unknown chat, and malformed JSON.
        (
            "viewer_accounts",
            stamp(
                username="reader",
                password_hash="h1",
                salt="s1",
                allowed_chat_ids=f"[{PRIVATE}, {GROUP}]",
                created_by="master",
            ),
        ),
        (
            "viewer_accounts",
            stamp(username="everything", password_hash="h2", salt="s2", allowed_chat_ids=None, no_download=1),
        ),
        (
            "viewer_accounts",
            stamp(username="stale", password_hash="h3", salt="s3", allowed_chat_ids=f"[{BROADCAST}, 77]", is_active=0),
        ),
        ("viewer_accounts", stamp(username="malformed", password_hash="h4", salt="s4", allowed_chat_ids="malformed")),
        # Share links: scoped, revoked, empty, expired.
        (
            "viewer_tokens",
            {
                "label": "share one",
                "token_hash": "th1",
                "token_salt": "ts1",
                "created_by": "master",
                "allowed_chat_ids": f"[{GROUP}]",
                "no_download": 1,
                "expires_at": "2030-01-01 00:00:00",
                "last_used_at": T1,
                "use_count": 3,
                "is_revoked": 0,
                "created_at": T0,
            },
        ),
        (
            "viewer_tokens",
            {
                "label": "revoked",
                "token_hash": "th2",
                "token_salt": "ts2",
                "created_by": "master",
                "allowed_chat_ids": f"[{PRIVATE}, {FORUM}]",
                "is_revoked": 1,
                "use_count": 0,
                "created_at": T0,
            },
        ),
        (
            "viewer_tokens",
            {
                "label": None,
                "token_hash": "th3",
                "token_salt": "ts3",
                "created_by": "reader",
                "allowed_chat_ids": "[]",
                "is_revoked": 0,
                "use_count": 0,
                "created_at": T0,
            },
        ),
        (
            "viewer_tokens",
            {
                "label": "expired",
                "token_hash": "th4",
                "token_salt": "ts4",
                "created_by": "master",
                "allowed_chat_ids": f"[{BROADCAST}]",
                "expires_at": "2020-06-01 00:00:00",
                "is_revoked": 0,
                "use_count": 9,
                "created_at": T0,
            },
        ),
        (
            "viewer_sessions",
            {
                "token": "session-viewer",
                "username": "reader",
                "role": "viewer",
                "allowed_chat_ids": f"[{PRIVATE}]",
                "no_download": 0,
                "created_at": 1577934245.25,
                "last_accessed": 1577934345.5,
            },
        ),
        (
            "viewer_sessions",
            {
                "token": "session-share",
                "username": "share one",
                "role": "token",
                "allowed_chat_ids": f"[{GROUP}]",
                "no_download": 1,
                "source_token_id": 1,
                "created_at": 1577934245.0,
                "last_accessed": 1577934246.0,
            },
        ),
        (
            "viewer_sessions",
            {
                "token": "session-master",
                "username": "master",
                "role": "master",
                "allowed_chat_ids": None,
                "created_at": 1577934245.0,
                "last_accessed": 1577934247.0,
            },
        ),
        (
            "viewer_audit_log",
            {
                "username": "reader",
                "role": "viewer",
                "action": "login",
                "endpoint": "/api/login",
                "chat_id": PRIVATE,
                "ip_address": "192.0.2.10",
                "user_agent": "synthetic",
                "created_at": T1,
            },
        ),
        (
            "push_subscriptions",
            {
                "endpoint": "https://push.invalid/synthetic/1",
                "p256dh": "k1",
                "auth": "a1",
                "chat_id": None,
                "username": "reader",
                "allowed_chat_ids": f"[{PRIVATE}]",
                "user_agent": "synthetic",
                "created_at": T0,
                "last_used_at": T1,
            },
        ),
        (
            "push_subscriptions",
            {
                "endpoint": "https://push.invalid/synthetic/2",
                "p256dh": "k2",
                "auth": "a2",
                "chat_id": GROUP,
                "username": None,
                "created_at": T0,
            },
        ),
        ("app_settings", {"key": "synthetic_setting", "value": '{"enabled": true}', "updated_at": T0}),
    ]
    if orphans:
        # Python never enforces SQLite keys, so real archives carry orphans forward.
        rows.append(("reactions", {"message_id": 404, "chat_id": GROUP, "emoji": "x", "count": 1, "created_at": T0}))
        rows.append(("chat_folder_members", {"folder_id": 99, "chat_id": GROUP}))
    return rows


def write_media(media: Path) -> None:
    for name, data in FILES.items():
        path = media / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    for name, link in LINKS.items():
        path = media / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.symlink_to(link)


def live_columns(conn, backend: str, table: str) -> dict[str, bool] | None:
    """{column: required} for a live table, or None when the table does not exist."""
    if backend == "sqlite":
        info = conn.execute(f'PRAGMA table_info("{table}")').fetchall()
        if not info:
            return None
        single = sum(1 for row in info if row[5]) == 1
        return {
            name: bool(notnull) and default is None and not (pk and single and kind.upper() == "INTEGER")
            for _, name, kind, notnull, default, pk in info
        }
    with conn.cursor() as cursor:
        cursor.execute(
            """SELECT column_name, is_nullable='NO' AND column_default IS NULL AND is_identity='NO'
                      AND is_generated='NEVER'
               FROM information_schema.columns WHERE table_schema='public' AND table_name=%s""",
            (table,),
        )
        found = dict(cursor.fetchall())
    return found or None


def seed(conn, backend: str, rows: list[tuple[str, dict]]) -> dict[str, list]:
    """Insert rows with the columns this revision has. Returns what was skipped."""
    skipped: dict[str, list] = {"tables": [], "columns": []}
    cache: dict[str, dict | None] = {}
    marker = "?" if backend == "sqlite" else "%s"
    for table, row in rows:
        if table not in cache:
            cache[table] = live_columns(conn, backend, table)
        live = cache[table]
        if live is None:
            if table not in skipped["tables"]:
                skipped["tables"].append(table)
            continue
        missing = sorted(name for name, required in live.items() if required and name not in row)
        if missing:
            raise SetupError(f"fixture row for {table} lacks required columns {missing} at this revision")
        columns = [name for name in row if name in live]
        for name in row:
            if name not in live and [table, name] not in skipped["columns"]:
                skipped["columns"].append([table, name])
        statement = "INSERT INTO {} ({}) VALUES ({})".format(
            f'"{table}"', ", ".join(f'"{c}"' for c in columns), ", ".join([marker] * len(columns))
        )
        values = [row[c] for c in columns]
        if backend == "sqlite":
            conn.execute(statement, values)
        else:
            with conn.cursor() as cursor:
                cursor.execute(statement, values)
    return skipped


def build_fixture(runner: Runner, target: Target, revision: str) -> dict:
    """Create an old archive at revision with synthetic rows and media."""
    target.backups.mkdir(parents=True)
    write_media(target.media)
    runner.helper(f"{target.backend}: alembic upgrade {revision} (fixture)", target, "alembic", revision)
    rows = fixture_rows(target.media, orphans=target.backend == "sqlite")
    if target.backend == "sqlite":
        with closing(sqlite3.connect(target.sqlite_file)) as conn:
            skipped = seed(conn, "sqlite", rows)
            conn.commit()
    else:
        with pg_connect(target.cluster, target.dbname) as conn:
            skipped = seed(conn, "postgres", rows)
            conn.commit()
    return {"revision": revision, "skipped": skipped}


# ---------------------------------------------------------------------------
# Copies
# ---------------------------------------------------------------------------


def copy_sqlite(source: Path, destination: Path) -> str:
    journal = source.with_name(source.name + "-journal")
    if journal.exists() and journal.stat().st_size > 0:
        raise SetupError(
            f"SQLite source has a hot rollback journal ({journal}); "
            "close the writer or recover the archive before comparing"
        )
    destination.parent.mkdir(parents=True, exist_ok=True)
    wal = source.with_name(source.name + "-wal")
    if not wal.exists() or wal.stat().st_size == 0:
        shutil.copyfile(source, destination)
        return "byte copy"
    # Committed WAL frames live outside the main file; the backup API folds them in.
    with closing(sqlite_open(source)) as src, closing(sqlite3.connect(destination)) as dst:
        src.backup(dst)
    return "sqlite backup API (source has a WAL)"


def pg_recreate(cluster: Cluster, name: str, template: str) -> None:
    with pg_connect(cluster, "postgres", autocommit=True) as db, db.cursor() as cursor:
        cursor.execute(f'DROP DATABASE IF EXISTS "{name}"')
        cursor.execute(f'CREATE DATABASE "{name}" TEMPLATE "{template}"')


def pg_drop(cluster: Cluster, *names: str) -> None:
    with pg_connect(cluster, "postgres", autocommit=True) as db, db.cursor() as cursor:
        for name in names:
            cursor.execute(f'DROP DATABASE IF EXISTS "{name}"')


PG_MAX_IDENT_BYTES = 63


def pg_destination_names(prefix: str, *, built_fixture: bool, published_9: bool, viewer: bool) -> list[str]:
    """Every PostgreSQL database name this run can DROP or CREATE."""
    names = [f"{prefix}_python", f"{prefix}_rust"]
    if built_fixture:
        names.append(f"{prefix}_fixture")
    if published_9:
        names.append(f"{prefix}_published")
    if viewer:
        for stage in ("migrated", "reopened"):
            for side in ("python", "rust"):
                for engine in ("python", "native"):
                    names.append(f"{prefix}_v{stage[0]}_{side[0]}{engine[0]}")
    return names


def validate_pg_names(prefix: str, template: str | None, *, published_9: bool, viewer: bool) -> list[str]:
    """Reject overlong (>63-byte) or colliding PostgreSQL database names before any DDL."""
    destinations = pg_destination_names(prefix, built_fixture=template is None, published_9=published_9, viewer=viewer)
    for name in destinations:
        if len(name.encode("utf-8")) > PG_MAX_IDENT_BYTES or not PG_NAME.fullmatch(name):
            raise ValueError(
                f"derived PostgreSQL database name exceeds {PG_MAX_IDENT_BYTES} bytes or is unsafe: {name!r}"
            )
    if len(set(destinations)) != len(destinations):
        raise ValueError(f"derived PostgreSQL database names are not distinct for prefix {prefix!r}")
    if template is not None:
        if len(template.encode("utf-8")) > PG_MAX_IDENT_BYTES or not PG_NAME.fullmatch(template):
            raise ValueError(f"unsafe PostgreSQL template name {template!r}")
        if template in destinations:
            raise ValueError(
                f"--pg-template {template!r} collides with a destination database for --pg-prefix {prefix!r}"
            )
    return destinations


def make_copy(source: Target, root: Path, dbname: str | None, media: Path | None) -> Target:
    copy = Target(source.backend, root, dbname, source.cluster)
    copy.backups.mkdir(parents=True)
    if media is not None and (media.exists() or media.is_symlink()):
        shutil.copytree(media, copy.media, symlinks=True)
    if source.backend == "sqlite":
        copy_sqlite(source.sqlite_file, copy.sqlite_file)
    else:
        pg_recreate(source.cluster, dbname, source.dbname)
    return copy


# ---------------------------------------------------------------------------
# One backend
# ---------------------------------------------------------------------------


@dataclass
class Section:
    name: str
    findings: list = field(default_factory=list)
    notes: list = field(default_factory=list)

    def add(self, found: tuple[list, list]) -> None:
        self.findings += found[0]
        self.notes += found[1]

    def report(self) -> dict:
        return {"passed": not self.findings, "findings": self.findings, "notes": self.notes}


def exercise(backend: str, args, runner: Runner, work: Path) -> dict:
    """Run both migrations on identical copies of one old archive and compare everything."""
    base = work / backend
    result: dict = {"backend": backend, "sections": {}}
    sections: dict[str, Section] = {}

    def section(name: str) -> Section:
        return sections.setdefault(name, Section(name))

    cluster = args.cluster if backend == "postgres" else None
    if backend == "postgres":
        try:
            validate_pg_names(
                args.pg_prefix,
                args.pg_template,
                published_9=bool(args.published_9),
                viewer=bool(args.viewer),
            )
        except ValueError as error:
            raise SetupError(str(error)) from error
    names = {side: f"{args.pg_prefix}_{side}" for side in ("fixture", "python", "rust")}
    built = []
    try:
        # 1. The old archive.
        if backend == "sqlite" and args.sqlite:
            source = Target("sqlite", args.sqlite.parent, database=args.sqlite)
            media = args.media
        elif backend == "postgres" and args.pg_template:
            source = Target("postgres", base / "template", args.pg_template, cluster)
            media = args.media
        else:
            source = Target(backend, base / "fixture", names["fixture"], cluster)
            if backend == "postgres":
                with pg_connect(cluster, "postgres", autocommit=True) as db, db.cursor() as cursor:
                    cursor.execute(f'DROP DATABASE IF EXISTS "{source.dbname}"')
                    cursor.execute(f'CREATE DATABASE "{source.dbname}"')
                built.append(source.dbname)
            result["fixture"] = build_fixture(runner, source, args.fixture_revision)
            media = source.media
        prefixes = tuple(args.media_prefix) + ((str(media),) if media is not None else ())
        result["source"] = {"url": source.url(), "media": str(media) if media else None, "prefixes": list(prefixes)}
        source_media = manifest(media) if media is not None else {}

        # 2. Two identical copies, proven identical before either migration runs.
        copies = {}
        for side in ("python", "rust"):
            copies[side] = make_copy(source, base / side, names[side], media)
            if backend == "postgres":
                built.append(names[side])
        before = {side: dump(copies[side], prefixes) for side in copies}
        setup = Section("identical-copies")
        setup.add(diff(before["python"], before["rust"], ("python", "rust")))
        if setup.findings:
            raise SetupError(f"copies differ before migration: {setup.findings[:SAMPLES]}")
        result["source"]["tables"] = {t: c.total() for t, c in before["python"].rows.items()}

        # 3. Migrate each copy with its own engine.
        failed = section("migrations")
        windows = {}
        oracle = runner.python_migrate if "alembic_version" in before["python"].tables else runner.python_unstamped
        for side, migrate in (("python", oracle), ("rust", runner.rust_migrate)):
            try:
                windows[side] = migrate(f"{backend}: {side} migrate", copies[side])
            except StepFailed as error:
                failed.findings.append({"kind": "migration-failed", "side": side, "detail": str(error)})
        if failed.findings:
            return finish(result, sections)

        # 4. Every table and row, every media path and file, schema objects and checks.
        python = dump(copies["python"], prefixes, (windows["python"],), original=before["python"])
        rust = dump(copies["rust"], prefixes, (windows["rust"],), original=before["rust"])
        compared = section("python-vs-rust")
        rust_view, column_findings, column_notes = expect_v10_columns(python, rust)
        compared.add(expect_v10_marker(diff(python, rust_view, ("python", "rust"))))
        compared.findings += column_findings
        compared.notes += column_notes
        compared.findings += own_checks(python, "python") + own_checks(rust, "rust")
        compared.findings += expect_v10_schema(schema_diff(args.repo, copies["python"], copies["rust"]), column_notes)
        files = section("media-unchanged")
        source_files = {f"media/{name}": entry for name, entry in source_media.items()}
        if media is not None and media.exists():
            # copytree makes a real directory and copies its mode, even for a linked root.
            source_files["media"] = ["dir", oct(stat.S_IMODE(media.stat().st_mode))]
        for side, data in (("python", python), ("rust", rust)):
            # The rest of the backup tree is compared Python against Rust above.
            media_files = {n for n in data.files if n == "media" or n.startswith("media/")}
            for name in sorted(set(source_files) | media_files):
                if source_files.get(name) != data.files.get(name):
                    files.findings.append(
                        {
                            "kind": "file",
                            "side": side,
                            "path": name,
                            "source": source_files.get(name),
                            side: data.files.get(name),
                        }
                    )

        # 5. Repeating the Rust migration changes nothing.
        settled = dump(copies["rust"], prefixes)
        viewers = None
        if args.viewer:
            # Viewers serve clones only. The repeat below also proves the Rust copy unchanged.
            from .answers import Viewers

            viewers = Viewers(
                args.viewer,
                args.repo,
                args.pg_prefix,
                args.keep,
                baselines={"python": python.baselines, "rust": rust.baselines},
            )
            if args.viewer_fixture == "none":
                fixture = None
            elif args.viewer_fixture is not None:
                fixture = args.viewer_fixture
            else:
                fixture = "builtin" if "fixture" in result else None
            section("viewer-after-migrations").add(
                viewers.check("migrated", copies, windows_of(windows), base / "viewer", fixture)
            )
        repeat = section("rust-repeat")
        try:
            runner.rust_migrate(f"{backend}: rust migrate (repeat)", copies["rust"])
            repeat.add(diff(settled, dump(copies["rust"], prefixes), ("first", "repeat")))
        except StepFailed as error:
            repeat.findings.append({"kind": "repeat-failed", "detail": str(error)})

        # 6. Python opens the Rust result: its migrate is a no-op and the ORM loads every row.
        reopen = section("python-opens-rust")
        try:
            windows["reopen"] = runner.python_migrate(f"{backend}: python migrate on rust copy", copies["rust"])
            reopen.add(diff(settled, dump(copies["rust"], prefixes), ("rust", "after-python")))
        except StepFailed as error:
            reopen.findings.append({"kind": "python-migrate-failed", "detail": str(error)})
        opened = {}
        for side in ("python", "rust"):
            try:
                text = runner.helper(
                    f"{backend}: python ORM open {side} copy", copies[side], "open", copies[side].url()
                )
                opened[side] = json.loads(text)
            except (StepFailed, ValueError) as error:
                reopen.findings.append({"kind": "orm-open-failed", "side": side, "detail": str(error)})
        for side, state in opened.items():
            if state["current"] != state["heads"] or len(state["heads"]) != 1:
                reopen.findings.append({"kind": "alembic-not-at-head", "side": side, **state})
        if len(opened) == 2 and opened["python"]["rows"] != opened["rust"]["rows"]:
            reopen.findings.append({"kind": "orm-row-counts", **{s: o["rows"] for s, o in opened.items()}})
        result["orm"] = opened
        if viewers is not None and "reopen" in windows:
            section("viewer-after-reopen").add(
                viewers.check("reopened", copies, windows_of(windows), base / "viewer", fixture)
            )

        # 7. The published 9.14.2 image started on a v10 archive refuses or changes nothing.
        if args.published_9:
            start = section(PUBLISHED_9)
            names["published"] = f"{args.pg_prefix}_published"
            copy = make_copy(source, base / "published", names["published"], media)
            if backend == "postgres":
                built.append(names["published"])
            try:
                runner.rust_migrate(f"{backend}: rust migrate (copy for 9.14.2)", copy)
                upgraded = dump(copy, prefixes)
                outcome = runner.published_start(f"{backend}: published 9.14.2 start", copy, args)
                result["published_9"] = {
                    key: outcome.get(key) for key in ("outcome", "returncode", "reached_archive", "removed")
                }
                start.add(diff(upgraded, dump(copy, prefixes), ("v10", "after-9.14.2")))
                if outcome["returncode"] in DOCKER_RUN_FAILED or not outcome["reached_archive"]:
                    start.findings.append(
                        {
                            "kind": "published-start-did-not-run",
                            "returncode": outcome["returncode"],
                            "detail": clip((outcome["stderr"] or outcome["stdout"]).strip()[-CLIP:]),
                        }
                    )
            except StepFailed as error:
                start.findings.append({"kind": "published-start-failed", "detail": str(error)})
        return finish(result, sections)
    finally:
        if backend == "postgres" and built and not args.keep and not result.get("failed", True):
            pg_drop(cluster, *built)


def text_of(data) -> str:
    if data is None:
        return ""
    return data.decode("utf-8", "replace") if isinstance(data, bytes) else data


def windows_of(windows: dict) -> dict[str, tuple[Window, ...]]:
    """Migration windows per copy: the Rust copy also carries Python's reopen."""
    return {"python": (windows["python"],), "rust": (windows["rust"], *filter(None, [windows.get("reopen")]))}


def finish(result: dict, sections: dict) -> dict:
    result["sections"] = {name: s.report() for name, s in sections.items()}
    result["failed"] = any(s.findings for s in sections.values())
    return result


# ---------------------------------------------------------------------------
# Helpers that run inside the project's Python, in a clean environment
# ---------------------------------------------------------------------------


def helper(argv: list[str]) -> int:
    name, *rest = argv
    if name == "version":
        from telegram_archive import __version__

        print(__version__)
        return 0
    if name == "alembic":
        from alembic import command

        from telegram_archive.db.migrations import alembic_config

        command.upgrade(alembic_config(), rest[0])
        return 0
    if name == "open":
        import sqlalchemy as sa
        from alembic.runtime.migration import MigrationContext
        from alembic.script import ScriptDirectory
        from sqlalchemy.orm import Session

        from telegram_archive.db.migrations import alembic_config
        from telegram_archive.db.models import Base

        engine = sa.create_engine(rest[0])
        try:
            heads = ScriptDirectory.from_config(alembic_config()).get_heads()
            counts = {}
            with engine.connect() as conn:
                current = MigrationContext.configure(conn).get_current_heads()
            with Session(engine) as session:
                for mapper in Base.registry.mappers:
                    objects = session.scalars(sa.select(mapper.class_)).all()
                    for obj in objects:
                        for attribute in mapper.column_attrs:
                            getattr(obj, attribute.key)
                    counts[mapper.local_table.name] = len(objects)
                session.rollback()
        finally:
            engine.dispose()
        print(json.dumps({"heads": sorted(heads), "current": sorted(current), "rows": dict(sorted(counts.items()))}))
        return 0
    raise SystemExit(f"unknown helper {name}")


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------


def parse(argv: list[str]):
    parser = argparse.ArgumentParser(
        prog="python -m rust.parity.upgrade.compare",
        description="Compare the Python and Rust upgrades of one old archive on identical copies.",
    )
    parser.add_argument("--rust", type=Path, required=True, help="Rust telegram-archive executable")
    parser.add_argument("--viewer", type=Path, help="native viewer executable: also compare viewer answers")
    parser.add_argument(
        "--viewer-fixture",
        choices=("none", "seed", "builtin"),
        help="synthetic viewer expectations to enforce (default: builtin for built fixture, none for passed-in archives)",
    )
    parser.add_argument("--backend", choices=("sqlite", "postgres", "both"), default="sqlite")
    parser.add_argument("--sqlite", type=Path, help="old, populated SQLite archive (never modified)")
    parser.add_argument("--media", type=Path, help="media tree belonging to --sqlite or --pg-template")
    parser.add_argument("--pg-socket", type=Path, help="Unix socket directory of a disposable cluster")
    parser.add_argument("--pg-template", help="old, populated template database in that cluster (never modified)")
    parser.add_argument("--pg-user", default="synthetic")
    parser.add_argument("--pg-port", type=int, default=5432)
    parser.add_argument("--pg-prefix", default="upgrade_cmp", help="prefix of the databases this driver creates")
    parser.add_argument(
        "--media-prefix",
        action="append",
        default=list(DEFAULT_PREFIXES),
        help="absolute media root stored in file_path values (repeatable)",
    )
    parser.add_argument("--fixture-revision", default=DEFAULT_REVISION, choices=FIXTURE_REVISIONS)
    parser.add_argument("--repo", type=Path, default=ROOT, help="checkout holding telegram_archive and tests/")
    parser.add_argument("--expect-version", default=EXPECTED_VERSION)
    parser.add_argument("--workdir", type=Path, help="empty or missing directory for the copies (kept)")
    parser.add_argument("--keep", action="store_true", help="keep the work directory and created databases")
    parser.add_argument("--report", type=Path, help="write the JSON report here")
    parser.add_argument("--timeout", type=float, default=600.0, help="seconds per process")
    parser.add_argument(
        "--published-9",
        metavar="IMAGE",
        help="local id of the published 9.14.2 image: start it on a fresh Rust-upgraded copy",
    )
    parser.add_argument("--docker", default="docker", help="docker client for --published-9")
    parser.add_argument("--docker-home", type=Path, default=Path.home(), help="HOME for the docker client")
    parser.add_argument("--published-9-seconds", type=float, default=120.0, help="how long the 9.14.2 start may run")
    parser.add_argument(
        "--published-9-command",
        default="",
        help="replace the image's command (red controls only); the image's entrypoint still runs",
    )
    args = parser.parse_args(argv)
    args.published_9_command = shlex.split(args.published_9_command)
    if args.published_9_command and not args.published_9:
        parser.error("--published-9-command needs --published-9")
    if args.viewer_fixture and not args.viewer:
        parser.error("--viewer-fixture needs --viewer")

    rust = args.rust.resolve()
    if not rust.is_file() or not os.access(rust, os.X_OK):
        parser.error("--rust must be an executable file")
    args.rust = rust
    if args.viewer is not None:
        args.viewer = args.viewer.resolve()
        if not args.viewer.is_file() or not os.access(args.viewer, os.X_OK):
            parser.error("--viewer must be an executable file")
    args.repo = args.repo.resolve()
    if not (args.repo / "telegram_archive" / "alembic.ini").is_file():
        parser.error("--repo must hold telegram_archive/alembic.ini")
    backends = ("sqlite", "postgres") if args.backend == "both" else (args.backend,)
    args.backends = backends
    if args.sqlite and "sqlite" not in backends:
        parser.error("--sqlite needs --backend sqlite or both")
    if args.sqlite:
        args.sqlite = args.sqlite.resolve()
        if not args.sqlite.is_file():
            parser.error("--sqlite must be an existing file")
    if (args.pg_socket or args.pg_template) and "postgres" not in backends:
        parser.error("--pg-socket and --pg-template need --backend postgres or both")
    args.cluster = None
    if "postgres" in backends:
        if not args.pg_socket:
            parser.error("PostgreSQL needs --pg-socket of a disposable cluster")
        socket = args.pg_socket.resolve()
        if not (socket / f".s.PGSQL.{args.pg_port}").exists():
            parser.error(f"no PostgreSQL socket .s.PGSQL.{args.pg_port} in --pg-socket")
        for value in (args.pg_template, args.pg_prefix, args.pg_user):
            if value is not None and not PG_NAME.fullmatch(value):
                parser.error(f"unsafe PostgreSQL name {value!r}")
        try:
            validate_pg_names(
                args.pg_prefix,
                args.pg_template,
                published_9=bool(args.published_9),
                viewer=bool(args.viewer),
            )
        except ValueError as error:
            parser.error(str(error))
        args.cluster = Cluster(socket, args.pg_user, args.pg_port)
    given = {"sqlite": bool(args.sqlite), "postgres": bool(args.pg_template)}
    if args.media is not None:
        args.media = args.media.resolve()
        if not args.media.is_dir():
            parser.error("--media must be a directory")
        if not any(given[b] for b in backends):
            parser.error("--media belongs to a passed-in archive; the built fixture makes its own")
    if args.workdir and args.workdir.exists() and any(args.workdir.iterdir()):
        parser.error("--workdir must be empty or missing")
    return args


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    if argv[:1] == ["--helper"]:
        return helper(argv[1:])
    args = parse(argv)
    os.environ["PYTHON_DOTENV_DISABLED"] = "1"  # importing the project must not read a .env
    work = (args.workdir or Path(tempfile.mkdtemp(prefix="ta-upgrade-", dir="/tmp"))).resolve()
    work.mkdir(parents=True, exist_ok=True)
    runner = Runner(args.repo, args.rust, args.timeout)
    report = {
        "rust": {"path": str(args.rust), "sha256": sha256(args.rust)},
        "viewer_sha256": sha256(args.viewer) if args.viewer else None,
        "sqlite_source_sha256": sha256(args.sqlite) if args.sqlite else None,
        "python": sys.version.split()[0],
        "workdir": str(work),
        "backends": {},
    }
    status = 0
    try:
        version = runner.helper("python version", Target("sqlite", work), "version").strip()
        report["telegram_archive"] = version
        if version != args.expect_version:
            raise SetupError(f"telegram_archive is {version}, expected {args.expect_version}")
        for backend in args.backends:
            outcome = exercise(backend, args, runner, work)
            report["backends"][backend] = outcome
            status = max(status, 1 if outcome["failed"] else 0)
    except (SetupError, StepFailed) as error:
        report["error"] = str(error)
        status = 2
    except Exception as error:  # report what broke instead of losing the evidence
        report["error"] = f"{type(error).__name__}: {error}"
        status = 2
    report["steps"] = runner.steps
    report["passed"] = status == 0
    text = json.dumps(report, indent=2, ensure_ascii=False, default=str)
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(text + "\n", encoding="utf-8")
    for backend, outcome in report["backends"].items():
        for name, part in outcome["sections"].items():
            state = "ok" if part["passed"] else f"FAILED ({len(part['findings'])} findings)"
            print(f"{backend} {name}: {state}")
            for item in part["findings"][:SAMPLES]:
                print("  " + clip(json.dumps(item, ensure_ascii=False, default=str)))
            if part["notes"]:
                print(f"  {len(part['notes'])} non-fatal notes in the report")
    if "error" in report:
        print(f"setup error: {report['error']}", file=sys.stderr)
    keep = args.keep or args.workdir is not None or status != 0
    if keep:
        print(f"work directory kept: {work}")
    else:
        shutil.rmtree(work)
    print("PASS" if status == 0 else ("FAIL" if status == 1 else "ERROR"))
    return status


if __name__ == "__main__":
    sys.exit(main())
