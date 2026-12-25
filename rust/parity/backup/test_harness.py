# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the real archive, then prove the comparator rejects drift."""

import hashlib
import json
import shutil
import sqlite3
import subprocess
import sys
from collections import Counter
from contextlib import closing, nullcontext
from datetime import datetime
from pathlib import Path
from tempfile import TemporaryDirectory

import pytest

from rust.parity.backup import __main__ as harness


def test_all_requires_readable_nonempty_fixture_directory(tmp_path, monkeypatch, capsys):
    directory = tmp_path / "fixtures"
    monkeypatch.setattr(harness, "DEFAULT_FIXTURE", directory / "history.json")
    monkeypatch.setattr(sys, "argv", ["backup", "--candidate", "replay", "--all", "--backend", "both"])
    with pytest.raises(FileNotFoundError):
        harness.main()
    directory.mkdir()
    (directory / "README.md").touch()
    with pytest.raises(SystemExit) as exc:
        harness.main()
    assert exc.value.code == 2
    assert "no bundled replay fixtures" in capsys.readouterr().err


def test_all_replays_every_checkpoint_on_both_databases(tmp_path, monkeypatch):
    # Freeze the required stories independently of the directory scan. Losing
    # the final step of a fixture must fail even if the remaining rows match.
    stories = {
        "anonymous": ["anonymous-history", "anonymous-live", "anonymous-resume"],
        "accounts": ["first-owner", "second-owner", "second-only", "first-resumes", "second-resumes"],
        "channel": ["broadcast", "channel-updates"],
        "forum": ["thread-history", "live-reply", "thread-overlap"],
        "group": ["group-history", "group-resume"],
        "history": ["interrupted", "resumed", "listener", "overlap", "caught-up"],
        "replacement": ["original", "media-only", "caption-and-media", "stale-and-duplicate", "restart"],
        "restart": ["before-first-commit", "at-commit", "buffered-file", "recover-file", "no-repeats"],
        "rich": ["blocks-and-spans", "live-formatting", "same-second-edits", "rich-overlap"],
        "shared_document": ["shared-file", "reuse-on-delivery", "overlap"],
        "short_live": ["before-attachment", "short-live-download", "recover-on-overlap"],
    }
    candidate = tmp_path.resolve() / "replay"
    monkeypatch.setattr(sys, "argv", ["backup", "--candidate", str(candidate), "--all", "--backend", "both"])
    monkeypatch.setattr(harness.postgres, "cluster", lambda root: nullcontext(root))
    calls = Counter()

    def record(command, fixture, index, root, refs, socket):
        step = json.loads(fixture.read_bytes())["steps"][index]["name"]
        assert command in (harness.REFERENCE, [str(candidate)])
        calls[fixture.stem, step, socket is not None, root.name, command == harness.REFERENCE] += 1
        return []

    monkeypatch.setattr(harness, "run", record)
    assert harness.main() == 0
    expected = Counter()
    for story, steps in stories.items():
        for step in steps:
            for pg in (False, True):
                expected[story, step, pg, "reference", True] += 1
                expected[story, step, pg, "candidate", False] += 1
                if story in {"anonymous", "channel", "forum", "group"}:
                    expected[story, step, pg, "reference", True] += 1
                    expected[story, step, pg, "candidate", True] += 1
    assert calls == expected


def test_restart_and_listener(tmp_path):
    root = tmp_path.resolve()
    refs = {}
    fixture = json.loads(harness.DEFAULT_FIXTURE.read_bytes())
    cursors = []
    requests = []
    for index, count in enumerate([2, 4, 5, 6, 6]):
        result = harness.run(harness.REFERENCE, harness.DEFAULT_FIXTURE, index, root, refs)
        requests.extend(entry[1] for entry in map(json.loads, result) if entry[0] == "traffic")
        with closing(sqlite3.connect(root / harness.DATABASE)) as db:
            assert db.execute("SELECT count(*) FROM messages").fetchone() == (count,)
            created = db.execute("SELECT created_at FROM messages WHERE id=1").fetchone()
            assert created == ("2025-01-02 01:00:00.000000",)
            cursors.append(db.execute("SELECT last_message_id FROM sync_status").fetchone()[0])
            if index >= 2:
                assert db.execute("SELECT text FROM messages WHERE id=1").fetchone() == ("Revised ✓",)
                assert db.execute("SELECT text, source FROM message_versions").fetchall() == [
                    ("First draft", "listener")
                ]
                assert db.execute("SELECT is_deleted FROM messages WHERE id=4").fetchone() == (1,)
                assert db.execute("SELECT reply_to_msg_id FROM messages WHERE id=5").fetchone() == (1,)
                # The listener gets ahead of cursor 4. The next complete history
                # read omits reactions on 5, so it must tombstone the live row.
                removed = "2025-01-02 04:00:00.000000" if index >= 3 else None
                assert db.execute(
                    "SELECT message_id, emoji, count, removed_at FROM reactions ORDER BY message_id"
                ).fetchall() == [(1, "👍", 2, None), (5, "✨", 3, removed)]
                history = [(3, None, "listener", "2025-01-02 03:00:00.000000")]
                if index >= 3:
                    history.append((0, 3, "backup", removed))
                assert (
                    db.execute(
                        "SELECT count, previous_count, source, observed_at FROM reaction_history "
                        "WHERE message_id=5 ORDER BY id"
                    ).fetchall()
                    == history
                )
            path, digest, downloaded = db.execute("SELECT file_path, content_hash, downloaded FROM media").fetchone()
            data = bytes.fromhex(fixture["history"][1]["document"]["hex"])
            assert downloaded == 1
            assert Path(path).is_symlink() and Path(path).read_bytes() == data
            assert digest == hashlib.sha256(data).hexdigest()
            assert not list(root.rglob("*.part"))
    assert cursors == [2, 4, 4, 6, 6]
    assert [req[2] for req in requests if req[0] == "history"] == [0, 2, 4, 6]
    assert [req[-1] for req in requests if req[0] == "download"] == [5, 6]


def test_planted_differences_in_external_executable(tmp_path, capsys):
    # Limit this negative control to the first durable checkpoint.
    data = json.loads(harness.DEFAULT_FIXTURE.read_bytes())
    data["steps"] = data["steps"][:1]
    fixture = tmp_path / "first.json"
    fixture.write_text(json.dumps(data))
    # The temporary filesystem can be mounted noexec. Launch the interpreter directly.
    script = tmp_path / "candidate.py"
    script.write_text(f"""
import runpy, sqlite3, sys
from pathlib import Path
root = Path(sys.argv[sys.argv.index("--root") + 1])
sys.path[:0] = {sys.path!r}
sys.dont_write_bytecode = True
runpy.run_module("rust.parity.backup.reference", run_name="__main__")
with sqlite3.connect(root / "archive.sqlite") as db:
    db.execute("UPDATE messages SET text='planted' WHERE id=1")
    path = Path(db.execute("SELECT file_path FROM media").fetchone()[0])
    path.write_bytes(b"xxxxxx")
    path.unlink()
    path.symlink_to("../missing")
""")
    assert harness.compare(fixture, [sys.executable, str(script)]) == 1
    diff = capsys.readouterr().out
    assert '+["row", "messages"' in diff and "planted" in diff
    assert '+["sha256", "backup/media/_shared/' in diff
    assert '+["symlink", "backup/media/' in diff and "../missing" in diff


def test_reference_binding_survives_restart(tmp_path):
    with closing(sqlite3.connect(tmp_path / harness.DATABASE)) as db:
        db.execute("CREATE TABLE chats (account_id, id, ref)")
        db.execute("INSERT INTO chats VALUES (1, 2, ?)", ("a" * 22,))
        db.commit()
        refs = {}
        harness.snapshot(tmp_path, [], refs)
        db.execute("UPDATE chats SET ref=?", ("b" * 22,))
        db.commit()
        with pytest.raises(ValueError, match="changed or reused"):
            harness.snapshot(tmp_path, [], refs)


def test_only_a_bound_v10_folder_ref_is_left_out(tmp_path):
    def folders(path, *extra):
        with closing(sqlite3.connect(path / harness.DATABASE)) as db:
            db.execute(f"CREATE TABLE chat_folders (account_id, id, title{''.join(f', {c}' for c in extra)})")
            db.execute(f"INSERT INTO chat_folders VALUES (1, 2, 'Work'{', NULL' * len(extra)})")
            db.commit()

    python, rust = tmp_path / "python", tmp_path / "rust"
    python.mkdir()
    rust.mkdir()
    folders(python)
    folders(rust, "ref")
    expected = harness.snapshot(python, [], {})
    # 9.x wrote the row since v10 last ran: no ref yet.
    assert harness.snapshot(rust, [], {}) == expected
    with pytest.raises(ValueError, match="malformed chat_folders.ref"):
        harness.snapshot(rust, [], {}, rust=True)
    refs = {}
    with closing(sqlite3.connect(rust / harness.DATABASE)) as db:
        db.execute("UPDATE chat_folders SET ref=?", ("a" * 22,))
        db.commit()
        assert harness.snapshot(rust, [], refs, rust=True) == expected
        for bad in ("short", "a" * 21 + "!"):
            db.execute("UPDATE chat_folders SET ref=?", (bad,))
            db.commit()
            with pytest.raises(ValueError, match="malformed chat_folders.ref"):
                harness.snapshot(rust, [], {})
        db.execute("UPDATE chat_folders SET ref=?", ("b" * 22,))
        db.commit()
        with pytest.raises(ValueError, match="changed or reused chat_folders.ref"):
            harness.snapshot(rust, [], refs)
    # Any other column 9.x lacks still differs.
    other = tmp_path / "other"
    other.mkdir()
    folders(other, "color")
    assert harness.snapshot(other, [], {}) != expected


def test_request_order_and_types(tmp_path):
    sqlite3.connect(tmp_path / harness.DATABASE).close()
    trace = [["history", 202, 2, True], ["pinned", 202, 100]]
    original = harness.snapshot(tmp_path, trace, {})
    assert harness.snapshot(tmp_path, trace[::-1], {}) != original
    trace[0][-1] = 1
    assert harness.snapshot(tmp_path, trace, {}) != original


@pytest.mark.parametrize("name", ["accounts", "replacement", "restart", "rich"])
def test_durable_checkpoints(tmp_path, name):
    root = tmp_path.resolve()
    fixture = harness.DEFAULT_FIXTURE.with_name(name + ".json")
    refs = {}
    downloads = []
    for index, _ in enumerate(json.loads(fixture.read_bytes())["steps"]):
        snapshot = harness.run(harness.REFERENCE, fixture, index, root, refs)
        requests = [entry[1] for entry in map(json.loads, snapshot) if entry[0] == "traffic"]
        downloads.extend(req[2:] for req in requests if req[0] == "download")
        with closing(sqlite3.connect(root / harness.DATABASE)) as db:
            if name == "restart":
                assert db.execute("SELECT count(*) FROM messages").fetchone()[0] == [0, 2, 2, 4, 4][index]
                assert db.execute("SELECT count(*) FROM media").fetchone()[0] == [0, 1, 1, 2, 2][index]
                assert db.execute("SELECT value FROM metadata WHERE key='backup_in_progress'").fetchone() == ("0",)
                assert [req[2] for req in requests if req[0] == "history"] == [[0], [0], [5], [5], [11]][index]
                assert not list(root.rglob("*.part"))
            if name == "replacement":
                assert db.execute("SELECT telegram_file_id FROM media").fetchone() == (str(min(503 + index, 505)),)
                files = db.execute("SELECT file_path FROM media_versions ORDER BY id").fetchall()
                assert [Path(p).read_bytes().hex() for (p,) in files] == ["0001", "0002"][:index]
                assert db.execute("SELECT COUNT(*) FROM message_versions").fetchone() == (len(files),)
            if name == "accounts" and index >= 2:
                assert db.execute("SELECT text FROM messages WHERE id=1 ORDER BY account_id").fetchall() == [
                    ("Shared peer",),
                    ("Second copy",),
                ]
                assert db.execute("SELECT is_deleted FROM messages WHERE id=2 ORDER BY account_id").fetchall() == [
                    (0,),
                    (1,),
                ]
                assert db.execute("SELECT account_id FROM reactions").fetchall() == [(2,)]
                assert len(refs) == 2
            if name == "rich" and index >= 2:
                versions = db.execute("SELECT text,entities,rich_message FROM message_versions ORDER BY id").fetchall()
                assert versions[0][0] == "Plan\n🚀 go\nx = 1"
                assert json.loads(versions[0][1])[1] == {"type": "italic", "offset": 8, "length": 2}
                assert len(json.loads(versions[0][2])["blocks"]) == 3
                assert [json.loads(v[1])[0]["type"] for v in versions[1:]] == ["spoiler", "italic", "bold"]
    if name == "restart":
        assert downloads == [[500, 3], [501, 3], [501, 4]]
    if name == "replacement":
        assert downloads == [[503, 2], [504, 2], [505, 4]]


@pytest.mark.parametrize("timeout", [False, True])
def test_postgres_start_failure_preserves_cause(monkeypatch, timeout):
    def fail_start(args, **kwargs):
        if args[0] == "pg_ctl":
            if timeout:
                args[args.index("-l") + 1].write_bytes(b"starting\xff")
                raise subprocess.TimeoutExpired(args, 90)
            raise subprocess.CalledProcessError(1, args)

    monkeypatch.setattr(subprocess, "run", fail_start)
    with (
        TemporaryDirectory(dir="/tmp") as tmp,
        pytest.raises(RuntimeError, match="pg_ctl start failed") as exc,
        harness.postgres.cluster(Path(tmp).resolve()),
    ):
        pytest.fail("unexpected PostgreSQL startup")
    assert isinstance(exc.value.__cause__, subprocess.TimeoutExpired if timeout else subprocess.CalledProcessError)
    assert ("starting" if timeout else "server log unavailable") in str(exc.value)


@pytest.mark.skipif(not shutil.which("initdb") or not shutil.which("pg_ctl"), reason="needs PostgreSQL tools")
def test_postgres_isolation_and_drift(monkeypatch):
    monkeypatch.setenv("PGHOST", "/missing")
    monkeypatch.setenv("PGHOSTADDR", "invalid")
    with TemporaryDirectory(dir="/tmp") as tmp:
        parent = Path(tmp).resolve()
        with harness.postgres.cluster(parent) as socket:
            roots = [parent / name for name in ("reference", "candidate")]
            for root in roots:
                root.mkdir()
            left, right = [
                harness.run(harness.REFERENCE, harness.DEFAULT_FIXTURE, 0, root, {}, socket) for root in roots
            ]
            assert left == right
            with harness.postgres.connect(socket, "candidate") as db:
                with db.cursor() as cursor:
                    cursor.execute("SHOW listen_addresses")
                    assert cursor.fetchone() == ("",)
                    cursor.execute("SHOW server_encoding")
                    assert cursor.fetchone() == ("UTF8",)
                    cursor.execute("SELECT datcollate FROM pg_database WHERE datname = current_database()")
                    assert cursor.fetchone() == ("C",)
                    cursor.execute("SELECT created_at FROM messages WHERE id=1")
                    assert cursor.fetchone() == (datetime(2025, 1, 2, 1),)
                    cursor.execute("UPDATE messages SET text='planted' WHERE id=1")
                db.commit()
            assert sorted(harness.rows(roots[0], {}, socket)) != sorted(harness.rows(roots[1], {}, socket))
            assert any("planted" in row for row in harness.rows(roots[1], {}, socket))
            assert all("planted" not in row for row in harness.rows(roots[0], {}, socket))
        assert not (socket / ".s.PGSQL.5432").exists()


def test_unreadable_directory_is_not_an_empty_directory(tmp_path, monkeypatch):
    hidden = tmp_path / "session"
    hidden.mkdir()
    original = Path.iterdir

    def scan(path):
        if path == hidden:
            raise PermissionError(path)
        return original(path)

    monkeypatch.setattr(Path, "iterdir", scan)
    with pytest.raises(PermissionError):
        list(harness.disk(tmp_path))


@pytest.mark.parametrize(
    "name,chat,kind,title,username,participants,cursors",
    [
        ("group", -303, "group", "Workshop", None, 3, [9, 12]),
        ("forum", -1000000000505, "group", "Design forum", "fixture_forum", None, [15, 15, 16]),
        ("channel", -1000000000707, "channel", "Bulletins", "fixture_news", None, [6, 6]),
    ],
)
def test_shared_dialog_controls(tmp_path, name, chat, kind, title, username, participants, cursors):
    fixture = harness.DEFAULT_FIXTURE.with_name(name + ".json")
    roots = [tmp_path.resolve() / side for side in ("reference", "candidate")]
    for root in roots:
        root.mkdir()
    refs = [{}, {}]
    steps = json.loads(fixture.read_bytes())["steps"]
    for index, (step, cursor) in enumerate(zip(steps, cursors, strict=True)):
        left, right = [
            harness.run(harness.REFERENCE, fixture, index, root, tokens)
            for root, tokens in zip(roots, refs, strict=True)
        ]
        assert left == right
        requests = [entry[1] for entry in map(json.loads, left) if entry[0] == "traffic"]
        if "through" in step:
            topics = [["topics", chat, 0, 0, 100]] if name == "forum" else []
            assert requests == [
                ["dialogs", 0],
                ["dialogs", 1],
                *topics,
                ["history", chat, cursors[index - 1] if index else 0, True],
                ["pinned", chat, 100],
                *topics,
                ["folders"],
            ]
        else:
            assert requests == []
        assert (roots[0] / "backup/media/avatars/chats").is_dir()
        with closing(sqlite3.connect(roots[0] / harness.DATABASE)) as db:
            assert db.execute(
                "SELECT id, type, title, username, participants_count, is_forum FROM chats"
            ).fetchall() == [(chat, kind, title, username, participants, int(name == "forum"))]
            assert db.execute("SELECT chat_id, last_message_id FROM sync_status").fetchall() == [(chat, cursor)]
            messages = db.execute(
                "SELECT id, sender_id, sender_name, is_outgoing, reply_to_msg_id, reply_to_top_id "
                "FROM messages WHERE chat_id=? ORDER BY id",
                (chat,),
            ).fetchall()
            users = db.execute("SELECT id, first_name, last_name, username, is_bot FROM users ORDER BY id").fetchall()
            if name == "group":
                assert users == ([(101, "Owner", None, None, 0)] if index else []) + [
                    (303, "Ada", "Example", "fixture_ada", 0),
                    (404, "Helper", None, "fixture_helper_bot", 1),
                ]
                assert (
                    messages
                    == [
                        (7, 303, "Ada Example", 0, None, None),
                        (9, 404, "Helper", 0, 7, None),
                        (12, 101, "Owner", 1, 9, None),
                    ][: 2 + index]
                )
            elif name == "forum":
                assert users == [(101, "Owner", None, None, 0), (606, "Kai", "Sample", "fixture_kai", 0)]
                assert db.execute("SELECT chat_id, id, title, icon_color, is_pinned FROM forum_topics").fetchall() == [
                    (chat, 11, "Sketches", 7322096, 1)
                ]
                assert (
                    messages
                    == [
                        (12, 606, "Kai Sample", 0, 11, 11),
                        (15, 101, "Owner", 1, 12, 11),
                        (16, 606, "Kai Sample", 0, 15, 11),
                    ][: 2 + index]
                )
            else:
                assert users == []
                assert messages == [(4, chat, title, 0, None, None), (6, chat, title, 0, 4, None)]
                assert db.execute("SELECT id FROM messages WHERE is_deleted=1").fetchall() == ([(4,)] if index else [])
                assert db.execute("SELECT chat_id, message_id, emoji, count FROM reactions").fetchall() == (
                    [(chat, 6, "👍", 3)] if index else []
                )


def test_anonymous_admin_is_archived_as_the_group(tmp_path):
    """9.15.1 stores an anonymous admin's message with the group as its sender (#862)."""
    fixture = harness.DEFAULT_FIXTURE.with_name("anonymous.json")
    root = tmp_path.resolve() / "reference"
    root.mkdir()
    refs = {}
    chat = -1000000000808
    history = [
        (3, 606, "Member", 0, None),
        (5, chat, "Commons", 0, "Moderator"),
        (8, chat, "Commons", 1, None),
    ]
    live = (10, chat, "Commons", 0, "Moderator")
    for index, _ in enumerate(json.loads(fixture.read_bytes())["steps"]):
        harness.run(harness.REFERENCE, fixture, index, root, refs)
        with closing(sqlite3.connect(root / harness.DATABASE)) as db:
            rows = db.execute(
                "SELECT id, sender_id, sender_name, is_outgoing, json_extract(raw_data, '$.post_author') "
                "FROM messages ORDER BY id"
            ).fetchall()
            assert db.execute("SELECT id FROM users").fetchall() == [(606,)]
        assert rows == history + ([live] if index else [])


def test_unstable_shared_dialog_stops_before_candidate(monkeypatch):
    fixture = harness.DEFAULT_FIXTURE.with_name("forum.json")
    calls = []

    def compare(path, command, backend):
        calls.append((path, command, backend))
        return int(backend == "postgres")

    monkeypatch.setattr(harness, "compare", compare)
    monkeypatch.setattr(
        sys, "argv", ["backup", "--fixture", str(fixture), "--backend", "both", "--candidate", "replay"]
    )
    assert harness.main() == 1
    assert calls == [(fixture.resolve(), harness.REFERENCE, backend) for backend in ("sqlite", "postgres")]


def test_document_reused_by_live_message_survives_history_overlap(tmp_path):
    fixture = harness.DEFAULT_FIXTURE.with_name("shared_document.json")
    root = tmp_path.resolve()
    refs = {}
    digest = hashlib.sha256(bytes([1, 2, 3])).hexdigest()
    for index, expected_ids in enumerate(([1], [1, 2], [1, 2])):
        state = harness.run(harness.REFERENCE, fixture, index, root, refs)
        requests = [entry[1] for entry in map(json.loads, state) if entry[0] == "traffic"]
        downloads = [request for request in requests if request[0] == "download"]
        assert downloads == ([["download", 1, 12345, 3]] if index == 0 else [])
        with closing(sqlite3.connect(root / harness.DATABASE)) as db:
            rows = db.execute(
                "SELECT message_id, file_path, content_hash, downloaded, download_date "
                "FROM media WHERE account_id=1 AND chat_id=7 ORDER BY message_id"
            ).fetchall()
        assert [row[0] for row in rows] == expected_ids
        for mid, path, actual, downloaded, date in rows:
            assert Path(path).is_symlink()
            assert Path(path).read_bytes() == bytes([1, 2, 3])
            assert (actual, downloaded) == (digest, 1)
            assert date == f"2025-08-01 {8 + mid:02d}:01:00.000000"


def test_short_live_download_is_retried_by_overlapping_history(tmp_path):
    data = json.loads(harness.DEFAULT_FIXTURE.with_name("shared_document.json").read_bytes())
    del data["history"][0]["document"]
    data["history"][1]["document"]["short_once"] = True
    fixture = tmp_path / "short.json"
    fixture.write_text(json.dumps(data))
    root = tmp_path.resolve() / "reference"
    root.mkdir()
    refs = {}
    harness.run(harness.REFERENCE, fixture, 0, root, refs)
    live = harness.run(harness.REFERENCE, fixture, 1, root, refs)
    assert harness.encode(["traffic", ["download", 2, 12345, 2]]) in live
    with closing(sqlite3.connect(root / harness.DATABASE)) as db:
        assert db.execute("SELECT id FROM messages ORDER BY id").fetchall() == [(1,), (2,)]
        assert db.execute("SELECT last_message_id FROM sync_status").fetchone() == (1,)
        assert db.execute("SELECT count(*) FROM media WHERE downloaded=1").fetchone() == (0,)
        # A pending row would change retry eligibility and the later creation time.
        assert db.execute("SELECT count(*) FROM media WHERE message_id=2").fetchone() == (0,)
    # Matching listener snapshots alone cannot prove that the bytes survived.
    resumed = harness.run(harness.REFERENCE, fixture, 2, root, refs)
    with closing(sqlite3.connect(root / harness.DATABASE)) as db:
        assert db.execute("SELECT last_message_id FROM sync_status").fetchone() == (2,)
        rows = db.execute("SELECT file_path FROM media WHERE message_id=2 AND downloaded=1").fetchall()
    assert len(rows) == 1
    assert Path(rows[0][0]).read_bytes() == bytes.fromhex(data["history"][1]["document"]["hex"])
    assert harness.encode(["traffic", ["download", 2, 12345, 3]]) in resumed


@pytest.mark.parametrize("first", ["rust", "python"])
def test_handoff_reuses_the_same_archive_and_detects_drift(tmp_path, monkeypatch, first, capsys):
    fixture = tmp_path / "switch.json"
    fixture.write_text(json.dumps({"version": 1, "steps": [{"name": str(i)} for i in range(3)]}))
    candidate = ["candidate"]
    writers = []

    def run(command, path, index, root, refs, socket):
        del path, socket
        counter = root / "writes"
        assert (int(counter.read_text()) if counter.is_file() else 0) == index
        assert refs.setdefault("root", root) == root
        assert refs.setdefault("next", 0) == index
        refs["next"] += 1
        counter.write_text(str(index + 1))
        if root.name == "reference":
            assert command == harness.REFERENCE
        else:
            writers.append(command)
            if index == 1:
                return ["drift"]
        return ["stable"]

    monkeypatch.setattr(harness, "run", run)
    assert harness.compare(fixture, candidate, first=first) == 1
    assert "1 different, 0 skipped" in capsys.readouterr().out
    py = harness.REFERENCE
    assert writers == ([candidate, py, candidate] if first == "rust" else [py, candidate, py])


def test_handoff_cannot_pass_without_two_writers_and_a_restart(tmp_path, monkeypatch):
    monkeypatch.setattr(sys, "argv", ["backup", "--handoff"])
    with pytest.raises(SystemExit) as exc:
        harness.main()
    assert exc.value.code == 2
    fixture = tmp_path / "one.json"
    fixture.write_text(json.dumps({"version": 1, "steps": [{"name": "start"}]}))
    with pytest.raises(ValueError, match="two checkpoints"):
        harness.compare(fixture, ["candidate"], first="python")
