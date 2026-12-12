# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the real archive, then prove the comparator rejects drift."""

import hashlib
import json
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

import pytest

from rust.parity.backup import __main__ as harness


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
    executable = tmp_path / "candidate"
    executable.write_text(f"""#!{sys.executable}
import runpy, sqlite3, sys
from pathlib import Path
root = Path(sys.argv[sys.argv.index("--root") + 1])
sys.path.insert(0, str(Path.cwd()))
sys.dont_write_bytecode = True
runpy.run_module("rust.parity.backup.reference", run_name="__main__")
with sqlite3.connect(root / "archive.sqlite") as db:
    db.execute("UPDATE messages SET text='planted' WHERE id=1")
    path = Path(db.execute("SELECT file_path FROM media").fetchone()[0])
    path.write_bytes(b"xxxxxx")
    path.unlink()
    path.symlink_to("../missing")
""")
    executable.chmod(0o700)
    assert harness.compare(fixture, [str(executable)]) == 1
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


def test_request_order_and_types(tmp_path):
    sqlite3.connect(tmp_path / harness.DATABASE).close()
    trace = [["history", 202, 2, True], ["pinned", 202, 100]]
    original = harness.snapshot(tmp_path, trace, {})
    assert harness.snapshot(tmp_path, trace[::-1], {}) != original
    trace[0][-1] = 1
    assert harness.snapshot(tmp_path, trace, {}) != original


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
