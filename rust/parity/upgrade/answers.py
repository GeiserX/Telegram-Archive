# SPDX-License-Identifier: GPL-3.0-or-later
"""Viewer answers on upgraded archives: the Python viewer against the native viewer, over HTTP.

``compare.py --viewer PATH`` calls ``Viewers.check`` twice per backend: once after
both migrations, and once after Python reopened the Rust copy. Each time, for
each archive copy (the one Python migrated and the one Rust migrated) and for
each viewer (the Python reference process and the native executable), a fresh
disposable clone of the copy is served on loopback and asked the same
questions. Then

* the Python and native answers on one copy must be identical, raw;
* the answers on the Python copy and on the Rust copy must be identical once
  each generated chat ref is bound to its account and chat, and timestamps
  written inside that copy's own migration window are masked;
* every answer set must hold the known synthetic fixture: its chat, its
  messages, word search hits and a word search miss, attachment bytes and a
  missing attachment;
* the copies themselves must not change. Only clones are served, so viewer
  startup writes (stats, sessions) never reach the migration idempotence checks.

Findings name the stage, the copy, the viewer, a check and a ref-free URL. They
never carry response bodies or message text.
"""

import copy
import hashlib
import json
import os
import re
import secrets
import shutil
import socket
import sqlite3
import stat
import subprocess
from contextlib import ExitStack, closing, contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from unittest.mock import patch
from urllib.parse import quote, urlencode

from rust.parity.viewer import __main__ as driver
from rust.parity.viewer.scenarios import EPOCH, get, post
from rust.parity.viewer.v10_shapes import expected_response
from rust.parity.viewer.wire import Peer

ADMIN = "sample-admin"
SIDES = ("python", "rust")  # archive copies, named by the engine that migrated them
VIEWERS = ("python", "native")
DISCOVERY = "/api/chats?limit=1000"
LOGIN = "login"
MISS = "zqxjvw"  # a word no fixture holds
MEDIA_CAP = 200
CLIP = 300
PG_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,62}")
REF = re.compile(r"[A-Za-z0-9_-]{22}")
REF_TOKEN = re.compile(r"(?<![A-Za-z0-9_-])[A-Za-z0-9_-]{22}(?![A-Za-z0-9_-])")
STAMP = re.compile(r"\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?(?:Z|[+-]\d{2}:?\d{2})?")


# ---------------------------------------------------------------------------
# Known synthetic fixtures
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Fixture:
    name: str
    chat: tuple[int, int]  # (account_id, chat_id) every answer set must hold
    messages: dict[int, str]  # message id -> text in that chat
    exact: bool  # the chat holds exactly these messages
    word: str  # word search: hits exactly ``hits`` in that chat and nothing elsewhere
    hits: frozenset[int]
    chats: int | None  # exact chat count, when the fixture fixes it
    attachments: dict[str, bytes]  # media key in that chat -> exact bytes
    absent: str  # a media key in that chat with no row


# The release fixture includes a private document and a group reaction.
# Archives older than 022 get account 1 from 022.
SEED = Fixture(
    name="seed",
    chat=(1, 7),
    messages={1: "Sample orchard 1", 2: "Sample orchard 2"},
    exact=True,
    word="orchard",
    hits=frozenset({1, 2}),
    chats=2,
    attachments={"1_document": b"sample archive\n"},
    absent="2_document",
)
# compare.fixture_rows: the private chat, its big-id message and the media row
# stored with a relative path. Absolute-path rows depend on the archive's own
# location, so they are compared between viewers but not pinned here.
BIG_ID = 9007199254740993
BUILTIN = Fixture(
    name="builtin",
    chat=(1, 1001),
    messages={1: "orchard plain", BIG_ID: "big identifier"},
    exact=False,
    word="orchard",
    hits=frozenset({1}),
    chats=None,
    attachments={f"{BIG_ID}_document": b"synthetic photo one\n"},
    absent="3_photo",
)
FIXTURES = {fixture.name: fixture for fixture in (SEED, BUILTIN)}


# ---------------------------------------------------------------------------
# Refs, URLs and normalization
# ---------------------------------------------------------------------------


def chat_url(ref: str) -> str:
    return "/api/chats/" + quote(ref, safe="")


def media_url(ref: str, key: str) -> str:
    return f"/media/{quote(ref, safe='')}/{quote(key, safe='')}"


def chats_of(answer: dict | None) -> list[tuple[object, tuple]]:
    """(ref, (account_id, chat_id)) for every row of a chat-list answer, in answer order."""
    if not answer or answer.get("status") != 200 or not isinstance(answer.get("body"), dict):
        return []
    rows = answer["body"].get("chats")
    if not isinstance(rows, list):
        return []
    return [(row.get("ref"), (row.get("account_id"), row.get("id"))) for row in rows if isinstance(row, dict)]


def bind(chats: list[tuple[object, tuple]]) -> tuple[dict[str, str], list[str]]:
    """Map each ref to ``<ref:account:chat>``, plus errors for malformed or duplicate refs."""
    refs: dict[str, str] = {}
    keys = set()
    errors = []
    for ref, key in chats:
        if not isinstance(ref, str) or not REF.fullmatch(ref):
            errors.append(f"malformed ref for chat {key!r}")
        elif ref in refs or key in keys:
            errors.append(f"duplicate ref or chat {key!r}")
        else:
            keys.add(key)
            refs[ref] = f"<ref:{key[0]}:{key[1]}>"
    return refs, errors


def unref(text: str, refs: dict[str, str]) -> str:
    return REF_TOKEN.sub(lambda m: refs.get(m.group(0), m.group(0)), text) if refs else text


def migration_time(text: str, windows) -> bool:
    if not STAMP.fullmatch(text):
        return False
    try:
        value = datetime.fromisoformat(text)
    except ValueError:
        return False
    if value.tzinfo is not None:
        value = value.astimezone(UTC).replace(tzinfo=None)
    return any(window.contains(value) for window in windows)


def normalize(value, refs: dict[str, str], windows=()):
    """Bind refs everywhere and mask stamps a migration wrote, keeping their shape."""
    if isinstance(value, str):
        if migration_time(value, windows):
            return "<migration-time " + re.sub(r"\d", "9", value) + ">"
        return unref(value, refs)
    if isinstance(value, list):
        return [normalize(item, refs, windows) for item in value]
    if isinstance(value, dict):
        return {key: normalize(item, refs, windows) for key, item in value.items()}
    return value


def clip(text: str) -> str:
    return text if len(text) <= CLIP else text[:CLIP] + "..."


def first_diff(left, right, path: str = "$") -> str | None:
    """First difference as response path and mismatch kind, never carrying values."""
    if type(left) is not type(right):
        return f"{path}: {type(left).__name__} != {type(right).__name__}"
    if isinstance(left, dict):
        if left.keys() != right.keys():
            return f"{path}: different fields {sorted(left.keys() ^ right.keys())}"
        for key in left:
            diff = first_diff(left[key], right[key], f"{path}.{key}")
            if diff is not None:
                return diff
        return None
    if isinstance(left, list):
        if len(left) != len(right):
            return f"{path}: length {len(left)} != {len(right)}"
        for index, (a, b) in enumerate(zip(left, right, strict=True)):
            diff = first_diff(a, b, f"{path}[{index}]")
            if diff is not None:
                return diff
        return None
    if left != right:
        return f"{path}: different {type(left).__name__} values"
    return None


# ---------------------------------------------------------------------------
# Fields v10 adds to a 9.14.2 answer
# ---------------------------------------------------------------------------


def listed_account(value, accounts: set[int]) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value in accounts


def opaque_ref(value, accounts: set[int]) -> bool:
    return isinstance(value, str) and REF.fullmatch(value) is not None


# Route -> (list field, {key each row gains in v10: the check its native value must
# pass}). 9.14.2 cannot say the value, so a native value that passes is expected; the
# Python-copy against Rust-copy comparison still compares it. Ledger row 103: each
# folder names its account so two accounts' folder 2 stay apart, first as account_id
# (F047), then as an opaque ref (#882). Add a key here when the folder shape changes.
V10_ADDED = {"/api/folders": ("folders", {"account_id": listed_account, "ref": opaque_ref})}


def _empty_folders(answer: dict | None) -> dict | None:
    """Return a folder response with the v10 viewer's pre-migrate empty list."""
    if not isinstance(answer, dict):
        return answer
    body = answer.get("body")
    if answer.get("status") != 200 or not isinstance(body, dict) or not isinstance(body.get("folders"), list):
        return answer
    updated = copy.deepcopy(body)
    updated["folders"] = []
    result = {**answer, "body": updated}
    headers = answer.get("headers", {})
    if "content-length" in headers:
        (length,) = headers["content-length"]
        result["headers"] = {**headers, "content-length": [str(int(length) + json_size(updated) - json_size(body))]}
    return result


def expect_unmigrated_folders(expected: dict, native: dict) -> dict:
    """Accept only the empty native folder list on a Python-migrated archive."""
    body = native.get("body")
    if native.get("status") != 200 or not isinstance(body, dict) or body.get("folders") != []:
        return expected
    return _empty_folders(expected)


def account_ids(answers: dict) -> set[int]:
    """The account ids the ``/api/accounts`` answer lists (``{"accounts": [...]}``)."""
    rows = answers.get("/api/accounts", {}).get("body")
    if isinstance(rows, dict):
        rows = rows.get("accounts")
    if not isinstance(rows, list):
        return set()
    return {
        row["id"]
        for row in rows
        if isinstance(row, dict) and isinstance(row.get("id"), int) and not isinstance(row["id"], bool)
    }


def json_size(data) -> int:
    return len(json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


def expect_v10_added(url: str, expected: dict, native: dict, accounts: set[int]) -> dict:
    """``expected`` with each v10-added key whose native value passes its check."""
    route = V10_ADDED.get(url.partition("?")[0])
    if route is None or expected.get("status") != 200 or native.get("status") != 200:
        return expected
    field_name, keys = route
    body, theirs = expected.get("body"), native.get("body")
    if not isinstance(body, dict) or not isinstance(theirs, dict):
        return expected
    rows, native_rows = body.get(field_name), theirs.get(field_name)
    if not isinstance(rows, list) or not isinstance(native_rows, list) or len(rows) != len(native_rows):
        return expected
    updated = copy.deepcopy(body)
    for row, native_row in zip(updated[field_name], native_rows, strict=True):
        if not isinstance(row, dict) or not isinstance(native_row, dict):
            continue
        for key, valid in keys.items():
            if key not in row and key in native_row and valid(native_row[key], accounts):
                row[key] = native_row[key]
    result = {**expected, "body": updated}
    headers = expected.get("headers", {})
    if "content-length" in headers:
        (length,) = headers["content-length"]
        result["headers"] = {**headers, "content-length": [str(int(length) + json_size(updated) - json_size(body))]}
    return result


# ---------------------------------------------------------------------------
# Questions
# ---------------------------------------------------------------------------


def global_urls(word: str) -> list[str]:
    return [
        "/api/accounts",
        "/api/folders",
        "/api/archived/count",
        "/api/search/messages?" + urlencode({"q": word, "limit": 100}),
        "/api/search/messages?" + urlencode({"q": MISS}),
    ]


def chat_urls(ref: str, word: str) -> list[str]:
    chat = chat_url(ref)
    return [
        chat,
        chat + "/messages?limit=500",
        chat + "/messages?" + urlencode({"search": word, "limit": 500}),
        chat + "/messages/search-count?" + urlencode({"q": word}),
        chat + "/pinned",
        chat + "/topics",
        chat + "/media?limit=200",
        chat + "/media/counts",
    ]


def media_urls(answers: dict, chats: list, fixture: Fixture | None) -> tuple[list[str], int]:
    """Attachment URLs the answers name, plus the fixture's own; and how many were dropped by the cap."""
    found: dict[str, None] = {}
    for ref, key in chats:
        if not isinstance(ref, str):
            continue
        chat = chat_url(ref)
        listing = answers.get(chat + "/media?limit=200", {}).get("body")
        for item in listing.get("items", []) if isinstance(listing, dict) else []:
            if isinstance(item, dict) and isinstance(item.get("id"), str):
                found[media_url(ref, item["id"])] = None
            if isinstance(item, dict) and isinstance(item.get("media_url"), str):
                found[item["media_url"]] = None
        messages = answers.get(chat + "/messages?limit=500", {}).get("body")
        for message in messages if isinstance(messages, list) else []:
            media = message.get("media") if isinstance(message, dict) else None
            if isinstance(media, dict) and isinstance(media.get("url"), str):
                found[media["url"]] = None
        if fixture is not None and key == fixture.chat:
            for name in fixture.attachments:
                found[media_url(ref, name)] = None
                found[media_url(ref, name) + "?download=1"] = None
            found[media_url(ref, fixture.absent)] = None
    urls = [url for url in found if url.startswith("/media/")]
    return urls[:MEDIA_CAP], max(0, len(urls) - MEDIA_CAP)


def fetch(peer: Peer, url: str) -> dict:
    """One GET with no status expectation. Non-JSON bodies are kept as SHA-256 and size."""
    response = peer.client.request("GET", url)
    body = None
    if response.content and response.headers.get("content-type", "").split(";")[0] == "application/json":
        try:
            body = response.json()
        except ValueError:
            body = None
    if body is None:
        body = {"sha256": hashlib.sha256(response.content).hexdigest(), "size": len(response.content)}
    return {"status": response.status_code, "body": body, "headers": peer.headers(response, get(url))}


def ask(peer: Peer, password: str, plan: list[str] | None, fixture: Fixture | None) -> tuple[list[str], dict, int]:
    """Log in and answer ``plan``; without a plan, discover one from this viewer's answers."""
    answers = {LOGIN: peer.step(post("/api/login", body={"username": ADMIN, "password": password}))}

    def run(urls):
        for url in urls:
            if url not in answers:
                answers[url] = fetch(peer, url)

    if plan is not None:
        run(plan)
        return plan, answers, 0
    run([DISCOVERY])
    chats = chats_of(answers[DISCOVERY])
    word = fixture.word if fixture else "sample"
    plan = [DISCOVERY, *global_urls(word)]
    for ref, _ in chats:
        if isinstance(ref, str):
            plan += chat_urls(ref, word)
    run(plan)
    extra, dropped = media_urls(answers, chats, fixture)
    run(extra)
    return plan + extra, answers, dropped


# ---------------------------------------------------------------------------
# Expected outcomes for the known fixture
# ---------------------------------------------------------------------------


def verify(fixture: Fixture | None, answers: dict) -> list[dict]:
    """Problems of one answer set against the fixture. An empty set of answers is a problem, never a pass."""
    problems = []

    def fail(check: str, detail: str = "") -> None:
        problems.append({"check": check, "detail": detail})

    login = answers.get(LOGIN)
    if not login or login.get("status") != 200:
        fail("login")
    listing = answers.get(DISCOVERY)
    if not listing or listing.get("status") != 200:
        fail("chat-list", f"status {listing and listing.get('status')}")
        return problems
    chats = chats_of(listing)
    if not chats:
        fail("chat-list", "no chats")
        return problems
    _, errors = bind(chats)
    for error in errors:
        fail("chat-ref", error)
    body = listing["body"]
    if body.get("total") != len(chats) or body.get("has_more") is not False:
        fail("chat-list", "list is not complete in one page")
    if fixture is None:
        return problems
    if fixture.chats is not None and len(chats) != fixture.chats:
        fail("chat-count", f"{len(chats)} != {fixture.chats}")
    refs = {key: ref for ref, key in chats}
    ref = refs.get(fixture.chat)
    if not isinstance(ref, str):
        fail("fixture-chat", f"chat {fixture.chat!r} absent")
        return problems
    chat = chat_url(ref)

    one = answers.get(chat, {})
    if one.get("status") != 200 or not isinstance(one.get("body"), dict):
        fail("chat", f"status {one.get('status')}")
    elif (one["body"].get("account_id"), one["body"].get("id")) != fixture.chat:
        fail("chat", "answer names another chat")

    def message_map(url):
        answer = answers.get(url, {})
        rows = answer.get("body")
        if isinstance(rows, dict):
            rows = rows.get("messages")
        if answer.get("status") != 200 or not isinstance(rows, list):
            return None
        return {row.get("id"): row for row in rows if isinstance(row, dict)}

    if fixture == SEED:
        group = refs.get((1, -42))
        rows = message_map(chat_url(group) + "/messages?limit=500") if group else None
        if not rows or set(rows) != {1} or rows[1].get("text") != "Mañana 雨":
            fail("group-message")
        else:
            if rows[1].get("media") is not None:
                fail("group-media")
            reactions = rows[1].get("reactions") or []
            if [(r.get("emoji"), r.get("count")) for r in reactions] != [("🎉", 3)]:
                fail("group-reactions")

    listed = message_map(chat + "/messages?limit=500")
    if fixture == SEED and listed and listed.get(1, {}).get("reactions"):
        fail("private-reactions")
    if listed is None:
        fail("messages", "no message list")
    else:
        for mid, text in fixture.messages.items():
            if mid not in listed:
                fail("message", f"id {mid} missing")
            elif listed[mid].get("text") != text:
                fail("message-text", f"id {mid}")
        if fixture.exact and set(listed) != set(fixture.messages):
            fail("message-set", f"{len(listed)} messages, expected {len(fixture.messages)}")
        for key in fixture.attachments:
            mid = int(key.partition("_")[0])
            media = listed.get(mid, {}).get("media")
            if not isinstance(media, dict) or media.get("id") != key:
                fail("message-media", f"message {mid} does not carry {key}")

    searched = message_map(chat + "/messages?" + urlencode({"search": fixture.word, "limit": 500}))
    if searched is None or set(searched) != set(fixture.hits):
        fail("chat-search", f"{None if searched is None else len(searched)} hits, expected {len(fixture.hits)}")
    count = answers.get(chat + "/messages/search-count?" + urlencode({"q": fixture.word}), {})
    if count.get("status") != 200 or count.get("body") != {"count": len(fixture.hits)}:
        fail("chat-search-count")

    hits = answers.get("/api/search/messages?" + urlencode({"q": fixture.word, "limit": 100}), {})
    body = hits.get("body") if isinstance(hits.get("body"), dict) else {}
    found = {
        (row.get("chat", {}).get("ref"), row.get("id"))
        for row in (body.get("results") if isinstance(body.get("results"), list) else [])
        if isinstance(row, dict) and isinstance(row.get("chat"), dict)
    }
    if hits.get("status") != 200 or body.get("indexed") is not True:
        fail("search", "not answered from the index")
    if found != {(ref, mid) for mid in fixture.hits}:
        fail("search", f"{len(found)} hits, expected {len(fixture.hits)}")
    miss = answers.get("/api/search/messages?" + urlencode({"q": MISS}), {})
    if miss.get("status") != 200 or not isinstance(miss.get("body"), dict) or miss["body"].get("results") != []:
        fail("search-miss", "a word no message holds found something")

    for key, data in fixture.attachments.items():
        want = {"sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}
        for suffix in ("", "?download=1"):
            answer = answers.get(media_url(ref, key) + suffix, {})
            if answer.get("status") != 200 or answer.get("body") != want:
                fail("attachment", f"{key}{suffix} status {answer.get('status')}")
    if answers.get(media_url(ref, fixture.absent), {}).get("status") != 404:
        fail("attachment-absent", fixture.absent)
    return problems


# ---------------------------------------------------------------------------
# Disposable clones and the source fingerprint
# ---------------------------------------------------------------------------


def tree(root: Path) -> dict[str, list]:
    """Every entry below root, links not followed: kind, mode, size, SHA-256 or link target."""
    found: dict[str, list] = {}

    def walk(directory: Path) -> None:
        with os.scandir(directory) as entries:
            for entry in sorted(entries, key=lambda e: e.name):
                path = Path(entry.path)
                name = path.relative_to(root).as_posix()
                info = path.lstat()
                if stat.S_ISLNK(info.st_mode):
                    found[name] = ["symlink", os.readlink(path)]
                elif stat.S_ISDIR(info.st_mode):
                    found[name] = ["dir", oct(stat.S_IMODE(info.st_mode))]
                    walk(path)
                else:
                    with path.open("rb") as stream:
                        digest = hashlib.file_digest(stream, "sha256").hexdigest()
                    found[name] = ["file", oct(stat.S_IMODE(info.st_mode)), info.st_size, digest]

    if root.is_dir():
        walk(root)
    return found


@contextmanager
def pg_connect(cluster, dbname: str):
    import psycopg2

    # Same isolation as compare.py: no PGHOST, service file or password file.
    with patch.dict(os.environ, {"HOME": str(cluster.socket)}, clear=True):
        db = psycopg2.connect(host=str(cluster.socket), port=cluster.port, user=cluster.user, dbname=dbname)
    with closing(db):
        yield db


def pg_rows(cluster, dbname: str) -> dict:
    """Per-table row count and digest, and every sequence position."""
    from psycopg2 import sql

    with pg_connect(cluster, dbname) as db:
        db.set_session(readonly=True)
        with db.cursor() as cursor:
            cursor.execute("SELECT tablename FROM pg_tables WHERE schemaname='public' ORDER BY 1")
            tables = {}
            for (name,) in cursor.fetchall():
                cursor.execute(
                    sql.SQL(
                        "SELECT count(*), md5(coalesce(string_agg(t::text, E'\\n' ORDER BY t::text), ''))"
                        " FROM public.{} t"
                    ).format(sql.Identifier(name))
                )
                tables[name] = list(cursor.fetchone())
            cursor.execute("SELECT sequencename, last_value FROM pg_sequences WHERE schemaname='public' ORDER BY 1")
            sequences = [list(row) for row in cursor.fetchall()]
        db.rollback()
    return {"tables": tables, "sequences": sequences}


def folder_ref_missing(target) -> bool:
    """Whether the current archive schema has chat folders without their v10 ref column."""
    if target.backend == "sqlite":
        with closing(sqlite3.connect(target.sqlite_file.resolve().as_uri() + "?mode=ro", uri=True)) as db:
            columns = db.execute("PRAGMA table_info(chat_folders)").fetchall()
        return bool(columns) and not any(row[1] == "ref" for row in columns)
    with pg_connect(target.cluster, target.dbname) as db, db.cursor() as cursor:
        cursor.execute(
            "SELECT column_name FROM information_schema.columns "
            "WHERE table_schema = 'public' AND table_name = 'chat_folders'"
        )
        columns = {row[0] for row in cursor.fetchall()}
    return bool(columns) and "ref" not in columns


def fingerprint(target) -> dict:
    """What must not change while viewers run: the copy's whole backup tree, and its PostgreSQL rows."""
    found = {"files": tree(target.backups)}
    if target.backend == "postgres":
        found["rows"] = pg_rows(target.cluster, target.dbname)
    return found


def pg_admin(cluster, *statements: str) -> None:
    with pg_connect(cluster, "postgres") as db:
        db.autocommit = True
        with db.cursor() as cursor:
            for statement in statements:
                cursor.execute(statement)


def database_name(prefix: str, stage: str, side: str, viewer: str) -> str:
    name = f"{prefix}_v{stage[0]}_{side[0]}{viewer[0]}"
    if not PG_NAME.fullmatch(name):
        raise ValueError(f"unsafe PostgreSQL name {name!r}")
    return name


def clone(target, data: Path, dbname: str | None) -> dict[str, str]:
    """A disposable copy of one archive copy for one viewer. Returns its database settings."""
    # Symlinks stay links, dangling ones included, exactly as in the copy.
    shutil.copytree(target.backups, data, symlinks=True)
    if target.backend == "sqlite":
        return {"DATABASE_PATH": str(data / target.sqlite_file.relative_to(target.backups))}
    pg_admin(
        target.cluster,
        f'DROP DATABASE IF EXISTS "{dbname}"',
        f'CREATE DATABASE "{dbname}" TEMPLATE "{target.dbname}"',
    )
    return {"DATABASE_URL": target.cluster.url(dbname)}


# ---------------------------------------------------------------------------
# Serving
# ---------------------------------------------------------------------------


@contextmanager
def running(child: subprocess.Popen):
    """Stop the viewer when the stack closes, and fail if it died before then."""
    try:
        yield
        if child.poll() is not None:
            raise RuntimeError(f"viewer exited before teardown ({child.returncode})")
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def launch(stack: ExitStack, command: list[str], cwd: Path, home: Path, data: Path, settings: dict, secret) -> int:
    """Start one viewer on loopback with the viewer harness's environment and wait for it to bind."""
    password, key = secret
    with socket.socket() as sock:
        sock.bind((driver.HOST, 0))
        port = sock.getsockname()[1]
    env = driver.environment(home) | {
        "BACKUP_PATH": str(data),
        "SESSION_DIR": str(home / "sessions"),
        "VIEWER_HOST": driver.HOST,
        "VIEWER_PORT": str(port),
        "VIEWER_USERNAME": ADMIN,
        "VIEWER_PASSWORD": password,
        "VIEWER_TIMEZONE": "UTC",
        "PARITY_EPOCH": str(EPOCH),
        "INTERNAL_PUSH_SECRET": key.hex(),
        "TRANSCRIPTION_ENABLED": "false",
        "PUSH_NOTIFICATIONS": "off",
        **settings,
    }
    # The log stays in the work directory; nothing from it is printed.
    log = stack.enter_context((home / "server.log").open("wb"))
    child = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
    # Registered before anything else can fail, so no viewer outlives its comparison.
    stack.enter_context(running(child))
    driver.ready(child, port)
    return port


@dataclass
class Viewers:
    """The native viewer executable and the checkout whose Python viewer is the reference."""

    native: Path
    repo: Path
    prefix: str = "upgrade_cmp"
    keep: bool = False
    created: list = field(default_factory=list)
    baselines: dict[str, dict[tuple, str]] = field(default_factory=dict)

    def command(self, viewer: str) -> tuple[list[str], Path | None]:
        # The reference runs as a module from the checkout root, as in rust.parity.viewer.
        return (list(driver.PYTHON), self.repo) if viewer == "python" else ([str(self.native)], None)

    def collect(self, stage, side, viewer, target, home: Path, plan, fixture, secret):
        """(plan, answers, dropped) of one viewer serving a fresh clone of one copy."""
        home.mkdir(parents=True)
        dbname = None
        if target.backend == "postgres":
            dbname = database_name(self.prefix, stage, side, viewer)
            self.created.append((target.cluster, dbname))
        settings = clone(target, home / "data", dbname)
        command, cwd = self.command(viewer)
        with ExitStack() as stack:
            port = launch(stack, command, cwd or home, home, home / "data", settings, secret)
            peer = Peer(f"http://{driver.HOST}:{port}", secret[1])
            stack.callback(peer.close)
            return ask(peer, secret[0], plan, fixture)

    def check(self, stage: str, copies: dict, windows: dict, work: Path, fixture_name: str | None):
        """(findings, notes) for one stage. ``windows[side]`` hold objects with ``contains(datetime)``."""
        fixture = FIXTURES.get(fixture_name) if fixture_name else None
        python_folder_ref_missing = folder_ref_missing(copies["python"])
        findings, notes = [], []

        def finding(kind, **detail):
            findings.append({"kind": kind, "stage": stage, **detail})

        secret = (secrets.token_hex(16), secrets.token_bytes(32))
        before = {side: fingerprint(copies[side]) for side in SIDES}
        sets: dict[tuple[str, str], tuple[list[str], dict]] = {}
        completed = False
        try:
            for side in SIDES:
                plan = None
                for viewer in VIEWERS:
                    if viewer == "native" and plan is None:
                        finding("viewer-skipped", side=side, viewer=viewer, detail="no reference plan")
                        continue
                    try:
                        home = work / stage / side / viewer
                        plan, answers, dropped = self.collect(
                            stage, side, viewer, copies[side], home, plan, fixture, secret
                        )
                    except Exception as error:  # a viewer that cannot serve the archive is the finding
                        # The type only: an error's text can carry a response body or message text.
                        finding("viewer-failed", side=side, viewer=viewer, detail=type(error).__name__)
                        continue
                    if dropped:
                        notes.append(
                            {"kind": "note", "note": "media-cap", "stage": stage, "side": side, "dropped": dropped}
                        )
                    sets[side, viewer] = (plan, answers)
            for side in SIDES:
                after = fingerprint(copies[side])
                for part in sorted(set(before[side]) | set(after)):
                    if before[side].get(part) != after.get(part):
                        finding("viewer-wrote-source", side=side, part=part)
            for (side, viewer), (_, answers) in sets.items():
                for problem in verify(fixture, answers):
                    finding("viewer-expectation", side=side, viewer=viewer, **problem)
            for side in SIDES:
                if (side, "python") in sets and (side, "native") in sets:
                    plan, left = sets[side, "python"]
                    right = sets[side, "native"][1]
                    refs, _ = bind(chats_of(left.get(DISCOVERY)))
                    accounts = account_ids(left)
                    for url in [LOGIN, *plan]:
                        expected = left[url] if url == LOGIN else expected_response("GET", url, left[url])
                        if url != LOGIN:
                            expected = expect_v10_added(url, expected, right[url], accounts)
                            if python_folder_ref_missing and side == "python" and url == "/api/folders":
                                expected = expect_unmigrated_folders(expected, right[url])
                        detail = first_diff(expected, right[url])
                        if detail is not None:
                            finding("viewer-differs", side=side, url=unref(url, refs), detail=clip(detail))
            if python_folder_ref_missing and _empty_native_folders(
                sets.get(("python", "native"), (None, {}))[1].get("/api/folders")
            ):
                notes.append(
                    {
                        "kind": "note",
                        "note": "unmigrated-folders",
                        "stage": stage,
                        "side": "python",
                        "viewer": "native",
                        "url": "/api/folders",
                    }
                )
            for viewer in VIEWERS:
                if all((side, viewer) in sets for side in SIDES):
                    for item in across(
                        viewer,
                        sets,
                        windows,
                        python_folder_ref_missing=python_folder_ref_missing,
                        baselines=self.baselines,
                    ):
                        finding("viewer-copies-differ", viewer=viewer, **item)
            notes.append(
                {
                    "kind": "note",
                    "note": "viewer-answers",
                    "stage": stage,
                    "fixture": fixture.name if fixture else None,
                    "answers": {f"{side}/{viewer}": len(answers) for (side, viewer), (_, answers) in sets.items()},
                }
            )
            completed = True
        finally:
            # Clone databases go only after a clean stage, like compare.py's own databases.
            if findings or self.keep or not completed:
                notes.extend(
                    {"kind": "note", "note": "viewer-database-kept", "database": name} for _, name in self.created
                )
            else:
                for cluster, name in self.created:
                    pg_admin(cluster, f'DROP DATABASE IF EXISTS "{name}"')
            self.created.clear()
        return findings, notes


def align_stamps(left, right, windows, key=""):
    """Never mask one side of an equal historical timestamp, or any message text."""
    if key == "reaction_history":
        # Only the database check knows which baselines used the clock.
        return left, right
    if isinstance(left, dict) and isinstance(right, dict):
        for name in left.keys() & right.keys():
            left[name], right[name] = align_stamps(left[name], right[name], windows, name)
    elif isinstance(left, list) and isinstance(right, list):
        for i in range(min(len(left), len(right))):
            left[i], right[i] = align_stamps(left[i], right[i], windows, key)
    elif (
        isinstance(left, str)
        and isinstance(right, str)
        and left != right
        and key.endswith(("_at", "_date"))
        and migration_time(left, windows.get("python", ()))
        and migration_time(right, windows.get("rust", ()))
    ):
        return normalize(left, {}, windows["python"]), normalize(right, {}, windows["rust"])
    return left, right


def _empty_native_folders(answer: dict | None) -> bool:
    """The exact native response that #906 produces before backup migration."""
    if not isinstance(answer, dict):
        return False
    body = answer.get("body")
    return answer.get("status") == 200 and isinstance(body, dict) and body.get("folders") == []


def mask_baselines(url: str, answer: dict, viewer: str, clocks: dict[tuple, str]) -> None:
    """Match the exact per-copy API rendering of a clock verified by dump()."""
    match = re.fullmatch(r"/api/chats/<ref:(-?\d+):(-?\d+)>/(?:messages|pinned)(?:\?.*)?", url)
    messages = answer.get("body")
    if not match or not isinstance(messages, list):
        return
    delta = 0
    for message in messages:
        if not isinstance(message, dict) or not isinstance(message.get("reaction_history"), list):
            continue
        for state in message["reaction_history"]:
            if not isinstance(state, dict) or state.get("source") != "baseline" or not state.get("count"):
                continue
            key = (*match.groups(), str(message.get("id")), str(state.get("emoji")))
            stamp = clocks.get(key)
            if stamp and state.get("observed_at") == stamp + ("Z" if viewer == "native" else ""):
                # Both strings are ASCII. Preserve any unrelated length discrepancy.
                delta += len("<037-baseline>") - len(state["observed_at"])
                state["observed_at"] = "<037-baseline>"
    headers = answer.get("headers", {})
    if delta and "content-length" in headers:
        (length,) = headers["content-length"]
        headers["content-length"] = [str(int(length) + delta)]


def across(
    viewer: str,
    sets: dict,
    windows: dict,
    *,
    python_folder_ref_missing: bool = False,
    baselines: dict[str, dict[tuple, str]] | None = None,
) -> list[dict]:
    """One viewer's answers on the Python copy against its answers on the Rust copy, refs bound."""
    found = []
    normalized = {}
    for side in SIDES:
        plan, answers = sets[side, viewer]
        refs, _ = bind(chats_of(answers.get(DISCOVERY)))
        normalized[side] = {unref(url, refs): normalize(answers[url], refs) for url in [LOGIN, *plan]}
        if baselines and baselines.get(side):
            for url, answer in normalized[side].items():
                mask_baselines(url, answer, viewer, baselines[side])
    left, right = normalized["python"], normalized["rust"]
    only = {side: sorted(set(normalized[side]) - set(normalized[other])) for side, other in (SIDES, SIDES[::-1])}
    if only["python"] or only["rust"]:
        found.append({"url": None, "detail": "different questions", **{f"only_{s}": u[:5] for s, u in only.items()}})
    for url in left:
        if (
            python_folder_ref_missing
            and viewer == "native"
            and url == "/api/folders"
            and _empty_native_folders(sets["python", "native"][1].get("/api/folders"))
        ):
            continue
        if url in right:
            detail = first_diff(*align_stamps(left[url], right[url], windows))
            if detail is not None:
                found.append({"url": url, "detail": clip(detail)})
    return found
