# SPDX-License-Identifier: GPL-3.0-or-later
"""Prove the upgrade comparator can fail: planted drift in rows, refs, files, paths and repeats."""

import json
import os
import shlex
import sqlite3
import sys
from contextlib import closing
from datetime import datetime, timedelta
from decimal import Decimal
from pathlib import Path

import pytest

from rust.parity.upgrade import answers, compare

# ---------------------------------------------------------------------------
# Pure pieces
# ---------------------------------------------------------------------------


def test_encode_keeps_type_and_exact_value():
    assert compare.encode(None) is None
    assert compare.encode(True) == ["bool", True]
    assert compare.encode(1) == ["int", "1"]
    assert compare.encode(9007199254740993) == ["int", "9007199254740993"]
    assert compare.encode("1") == ["text", "1"]
    assert compare.encode(1.5) == ["float", "1.5"]
    assert compare.encode(Decimal("1.50")) == ["decimal", "1.50"]
    assert compare.encode(b"\x00\xff") == ["bytes", "00ff"]
    assert compare.encode(memoryview(b"a")) == ["bytes", "61"]
    assert compare.encode(datetime(2020, 1, 2, 3, 4, 5)) == ["datetime", "2020-01-02T03:04:05"]
    assert compare.encode({"b": 1, "a": [2]}) == ["json", '{"a": [2], "b": 1}']
    assert compare.encode(1) != compare.encode("1") != compare.encode(True)
    with pytest.raises(TypeError):
        compare.encode(object())


def test_mask_time_only_inside_its_own_window_and_keeps_the_format():
    window = compare.Window(datetime(2026, 1, 1, 10, 0, 0, 500000), datetime(2026, 1, 1, 10, 0, 3))
    inside = ["text", "2026-01-01 10:00:00"]  # truncated to the second by SQLite
    assert compare.mask_time(inside, (window,)) == ["migration-time", "9999-99-99 99:99:99"]
    micro = ["text", "2026-01-01 10:00:02.123456"]
    assert compare.mask_time(micro, (window,)) == ["migration-time", "9999-99-99 99:99:99.999999"]
    assert compare.mask_time(["datetime", "2026-01-01T10:00:01"], (window,)) == ["migration-time", "datetime"]
    for cell in (
        ["text", "2020-01-02 03:04:05"],
        ["text", "2026-01-01 10:00:05"],
        ["text", "not a time"],
        ["int", "5"],
        None,
    ):
        assert compare.mask_time(cell, (window,)) == cell
    # Same instant, different storage format: still visible after masking.
    assert compare.mask_time(inside, (window,)) != compare.mask_time(["text", "2026-01-01T10:00:00"], (window,))


def test_refs_bind_to_account_and_chat_and_reject_bad_values():
    good = "A" * 21 + "b"
    other = "c" * 22
    refs, errors = compare.bind_refs(
        [{"account_id": 1, "id": -5, "ref": good}, {"account_id": 2, "id": -5, "ref": other}]
    )
    assert errors == []
    assert compare.unbind(["text", good], refs) == ["text", "<ref:1:-5>"]
    assert compare.unbind(["text", f'["{good}", "{other}"]'], refs) == ["text", '["<ref:1:-5>", "<ref:2:-5>"]']
    # A 22-character token that is not a known ref, or a longer word, stays.
    assert compare.unbind(["text", "z" * 22], refs) == ["text", "z" * 22]
    assert compare.unbind(["text", good + "x"], refs) == ["text", good + "x"]
    assert compare.unbind(["int", "5"], refs) == ["int", "5"]
    _, errors = compare.bind_refs([{"account_id": 1, "id": 1, "ref": "short"}])
    assert errors and "malformed" in errors[0]
    _, errors = compare.bind_refs([{"account_id": 1, "id": 1, "ref": good}, {"account_id": 1, "id": 2, "ref": good}])
    assert errors and "duplicate" in errors[0]


def test_manifest_sees_bytes_modes_and_link_targets(tmp_path):
    root = tmp_path / "tree"
    (root / "a").mkdir(parents=True)
    (root / "a" / "f").write_bytes(b"abc")
    (root / "l").symlink_to("a/f")
    (root / "skip.db").write_bytes(b"x")
    first = compare.manifest(root, {"skip.db"})
    assert set(first) == {"a", "a/f", "l"}
    assert first["l"] == ["symlink", "a/f"]
    (root / "a" / "f").write_bytes(b"abd")  # same length, different bytes
    assert compare.manifest(root, {"skip.db"})["a/f"] != first["a/f"]
    (root / "a" / "f").write_bytes(b"abc")
    os.chmod(root / "a" / "f", 0o600)
    assert compare.manifest(root, {"skip.db"})["a/f"] != first["a/f"]
    (root / "l").unlink()
    (root / "l").symlink_to("./a/f")  # same file, different literal target
    assert compare.manifest(root, {"skip.db"})["l"] != first["l"]
    assert compare.manifest(tmp_path / "missing") == {}


def test_resolve_path_maps_prefixes_and_reports_what_is_there(tmp_path):
    media = tmp_path / "media"
    (media / "1").mkdir(parents=True)
    (media / "1" / "f").write_bytes(b"x")
    (media / "link").symlink_to("1/f")
    (media / "gone").symlink_to("1/none")
    (media / "out").symlink_to(str(tmp_path))
    digest = compare.sha256(media / "1" / "f")
    prefixes = ("/data/backups/media", "/old/root/")
    assert compare.resolve_path("/data/backups/media/1/f", media, prefixes) == ["file", digest, None]
    assert compare.resolve_path("/old/root/1/f", media, prefixes) == ["file", digest, None]
    assert compare.resolve_path("1/f", media, prefixes) == ["file", digest, None]
    assert compare.resolve_path("link", media, prefixes) == ["file", digest, "1/f"]
    assert compare.resolve_path("gone", media, prefixes) == ["dangling", "1/none"]
    assert compare.resolve_path("1/none", media, prefixes) == ["missing"]
    assert compare.resolve_path("1", media, prefixes) == ["dir", None]
    assert compare.resolve_path("/elsewhere/1/f", media, prefixes) == ["external"]
    assert compare.resolve_path("../media/1/f", media, prefixes) == ["escapes"]
    assert compare.resolve_path("out/x", media, prefixes)[0] == "escapes"
    assert compare.path_columns(["id", "file_path", "thumb_path", "pathology"]) == ["file_path", "thumb_path"]


# ---------------------------------------------------------------------------
# Dumps and diffs on real SQLite files
# ---------------------------------------------------------------------------

SCHEMA = """
CREATE TABLE chats (account_id INTEGER, id INTEGER, ref TEXT, PRIMARY KEY (account_id, id));
CREATE TABLE viewer_tokens (id INTEGER PRIMARY KEY, allowed_chat_refs TEXT, is_revoked INTEGER, created_at TEXT);
CREATE TABLE media (id TEXT PRIMARY KEY, file_path TEXT);
CREATE TABLE notes (v);
"""


def archive(tmp_path: Path, name: str, ref: str, *, revoked=0, note=1, file=b"x", extra="") -> compare.Target:
    target = compare.Target("sqlite", tmp_path / name)
    (target.media / "1").mkdir(parents=True)
    (target.media / "1" / "f").write_bytes(file)
    with closing(sqlite3.connect(target.sqlite_file)) as conn:
        conn.executescript(SCHEMA + extra)
        conn.execute("INSERT INTO chats VALUES (1, -5, ?)", (ref,))
        conn.execute("INSERT INTO viewer_tokens VALUES (1, ?, ?, '2020-01-01 00:00:00')", (json.dumps([ref]), revoked))
        conn.execute("INSERT INTO media VALUES ('m', '/srv/media/1/f')")
        conn.executemany("INSERT INTO notes VALUES (?)", [(note,), (1,)])
        conn.commit()
    return target


PREFIXES = ("/srv/media",)


def compared(left: compare.Target, right: compare.Target):
    prefixes = PREFIXES
    return compare.diff(compare.dump(left, prefixes), compare.dump(right, prefixes), ("left", "right"))


def reaction_dump(tmp_path, side, observed, *, created=None, removed=None, existing=False, mixed=False):
    target = archive(
        tmp_path,
        side,
        "a" * 22,
        extra="""
        CREATE TABLE reactions (account_id, chat_id, message_id, emoji, created_at, removed_at);
        CREATE TABLE reaction_history (account_id, chat_id, message_id, emoji, count, observed_at, source);
        """,
    )
    with closing(sqlite3.connect(target.sqlite_file)) as conn:
        conn.execute("INSERT INTO reactions VALUES (1, 2, 3, 'x', ?, ?)", (created, removed))
        if mixed:
            conn.execute("INSERT INTO reactions VALUES (1, 2, 3, 'x', NULL, NULL)")
        insert = "INSERT INTO reaction_history VALUES (1, 2, 3, 'x', 1, ?, 'baseline')"
        if existing:
            conn.execute(insert, (SEED_TIME,))
        conn.commit()
        original = compare.dump(target, PREFIXES)
        if existing:
            conn.execute("UPDATE reaction_history SET observed_at = ?", (observed,))
        else:
            conn.execute(insert, (observed,))
        conn.commit()
    # Only the Python migration starts in the second the seed was written.
    start = datetime(2026, 1, 1, 10, 0, 0 if side == "python" else 1, 500000)
    window = compare.Window(start, start + timedelta(milliseconds=400))
    return compare.dump(target, PREFIXES, (window,), original=original)


SEED_TIME = "2026-01-01 10:00:00.002298"


def test_baseline_copied_in_the_seed_second_compares_exactly(tmp_path):
    left = reaction_dump(tmp_path, "python", SEED_TIME, created=SEED_TIME)
    right = reaction_dump(tmp_path, "rust", SEED_TIME, created=SEED_TIME)
    assert compare.diff(left, right, ("python", "rust"))[0] == []


@pytest.mark.parametrize(
    "source",
    [{"created": SEED_TIME}, {"removed": SEED_TIME}, {"created": SEED_TIME, "mixed": True}, {"existing": True}],
)
def test_baseline_drift_inside_each_window_is_visible(tmp_path, source):
    left = reaction_dump(tmp_path, "python", SEED_TIME, **source)
    right = reaction_dump(tmp_path, "rust", "2026-01-01 10:00:01.600000", **source)
    findings, _ = compare.diff(left, right, ("python", "rust"))
    assert [(f["kind"], f["table"]) for f in findings] == [("rows", "reaction_history")]


def test_undated_baseline_accepts_each_migrations_clock(tmp_path):
    left = reaction_dump(tmp_path, "python", "2026-01-01 10:00:00.700000")
    right = reaction_dump(tmp_path, "rust", "2026-01-01 10:00:01")
    assert not compare.own_checks(left, "python") and not compare.own_checks(right, "rust")
    assert compare.diff(left, right, ("python", "rust"))[0] == []


@pytest.mark.parametrize("bad", [None, "invalid", "2026-01-01 10:00:00", "2026-01-01 10:00:02"])
def test_undated_baseline_must_be_valid_inside_its_own_window(tmp_path, bad):
    right = reaction_dump(tmp_path, "rust", bad)
    assert compare.own_checks(right, "rust")


def test_identical_archives_with_different_refs_agree(tmp_path):
    left = archive(tmp_path, "left", "a" * 22)
    right = archive(tmp_path, "right", "b" * 22)
    findings, _ = compared(left, right)
    assert findings == []
    dumped = compare.dump(left, PREFIXES)
    assert any("<ref:1:-5>" in row for row in dumped.rows["viewer_tokens"])
    assert any('"file"' in path for path in dumped.paths)
    assert dumped.files["media/1/f"][0] == "file" and "telegram_backup.db" not in dumped.files


@pytest.mark.parametrize(
    ("change", "kind"),
    [
        ({"revoked": 1}, "rows"),  # share link state
        ({"note": "1"}, "rows"),  # same text, different storage class
        ({"note": 2}, "rows"),  # duplicate row lost from a multiset
        ({"file": b"y"}, "file"),  # same-length media change
        ({"extra": "CREATE TABLE stray (x);"}, "table-only-in"),
        ({"extra": "CREATE TRIGGER t AFTER INSERT ON notes BEGIN SELECT 1; END;"}, "check"),
    ],
)
def test_planted_drift_is_reported(tmp_path, change, kind):
    left = archive(tmp_path, "left", "a" * 22)
    right = archive(tmp_path, "right", "b" * 22, **change)
    findings, _ = compared(left, right)
    assert kind in {f["kind"] for f in findings}, findings


def test_media_path_resolution_difference_is_reported(tmp_path):
    left = archive(tmp_path, "left", "a" * 22)
    right = archive(tmp_path, "right", "b" * 22)
    (right.media / "1" / "f").unlink()
    (right.media / "1" / "f").symlink_to("../1/g")
    (right.media / "1" / "g").write_bytes(b"x")
    findings, _ = compared(left, right)
    assert {"media-paths", "file"} <= {f["kind"] for f in findings}


def test_ref_bound_to_another_chat_is_reported(tmp_path):
    left = archive(tmp_path, "left", "a" * 22)
    right = archive(tmp_path, "right", "b" * 22)
    with closing(sqlite3.connect(right.sqlite_file)) as conn:
        # The share link now names another account's chat.
        conn.execute("INSERT INTO chats VALUES (2, -6, ?)", ("c" * 22,))
        conn.execute("UPDATE viewer_tokens SET allowed_chat_refs=?", (json.dumps(["c" * 22]),))
        conn.commit()
    findings, _ = compared(left, right)
    assert any(f["kind"] == "rows" and f["table"] == "viewer_tokens" for f in findings)
    with closing(sqlite3.connect(right.sqlite_file)) as conn:
        conn.execute("UPDATE chats SET ref='bad' WHERE id=-6")
        conn.commit()
    data = compare.dump(right, ())
    assert data.checks["chat_ref_errors"] and compare.own_checks(data, "right")


def python_vs_rust(python: compare.Target, rust: compare.Target):
    raw = compare.diff(compare.dump(python, PREFIXES), compare.dump(rust, PREFIXES), ("python", "rust"))
    return raw, compare.expect_v10_marker(raw)


def test_v10_identity_record_on_the_rust_side_is_expected(tmp_path):
    python = archive(tmp_path, "python", "a" * 22)
    rust = archive(tmp_path, "rust", "b" * 22)
    (rust.backups / compare.V10_MARKER).write_text('{"synthetic": true}\n')
    raw, (findings, notes) = python_vs_rust(python, rust)
    # The plain diff sees the record; only the Python-against-Rust expectation accepts it.
    assert [(f["kind"], f["path"]) for f in raw[0]] == [("file", compare.V10_MARKER)]
    assert findings == []
    assert {"kind": "note", "note": "v10-identity-record", "path": compare.V10_MARKER} in notes


@pytest.mark.parametrize(
    "plant",
    [
        "stray",  # any other new file at the backup root
        "stray-and-marker",  # the record does not hide a second extra file
        "python-side",  # 9.x never writes the record
        "directory",  # the record is a file
        "nested",  # the record lives at the backup root only
    ],
)
def test_other_extra_files_still_fail(tmp_path, plant):
    python = archive(tmp_path, "python", "a" * 22)
    rust = archive(tmp_path, "rust", "b" * 22)
    expected = {
        "stray": ".telegram-archive-extra.json",
        "stray-and-marker": ".telegram-archive-extra.json",
        "python-side": compare.V10_MARKER,
        "directory": compare.V10_MARKER,
        "nested": f"media/{compare.V10_MARKER}",
    }[plant]
    if plant == "stray-and-marker":
        (rust.backups / compare.V10_MARKER).write_text("{}\n")
    if plant == "python-side":
        (python.backups / compare.V10_MARKER).write_text("{}\n")
    elif plant == "directory":
        (rust.backups / compare.V10_MARKER).mkdir()
    else:
        (rust.backups / expected).write_text("{}\n")
    _, (findings, _) = python_vs_rust(python, rust)
    assert [(f["kind"], f["path"]) for f in findings] == [("file", expected)], findings


FOLDER_REFS = ("F" * 21 + "1", "F" * 21 + "2")


def folder_archive(tmp_path, name, refs, *, column="ref"):
    """Two folders; with refs, the v10 column holds them."""
    extra = (
        f"CREATE TABLE chat_folders (account_id INTEGER, id INTEGER, title TEXT{f', {column} TEXT' if refs else ''});"
    )
    target = archive(tmp_path, name, "a" * 22 if name == "python" else "b" * 22, extra=extra)
    with closing(sqlite3.connect(target.sqlite_file)) as conn:
        for number in (1, 2):
            values = (1, number, f"Folder {number}") + ((refs[number - 1],) if refs else ())
            conn.execute(f"INSERT INTO chat_folders VALUES ({', '.join('?' * len(values))})", values)
        conn.commit()
    return target


def v10_python_vs_rust(python, rust):
    left, right = compare.dump(python, PREFIXES), compare.dump(rust, PREFIXES)
    view, findings, notes = compare.expect_v10_columns(left, right)
    found, _ = compare.diff(left, view, ("python", "rust"))
    return found + findings, notes


@pytest.mark.parametrize(
    ("refs", "problem"),
    [
        (FOLDER_REFS, None),  # #882: v10 adds chat_folders.ref, one opaque ref per folder
        ((None, FOLDER_REFS[1]), {"null": 1}),  # a folder migrate left without a ref
        (("short", FOLDER_REFS[1]), {"malformed": 1}),
        ((FOLDER_REFS[0], FOLDER_REFS[0]), {"repeated": 2}),
    ],
)
def test_v10_folder_ref_column_is_expected_on_the_rust_side(tmp_path, refs, problem):
    python = folder_archive(tmp_path, "python", None)
    rust = folder_archive(tmp_path, "rust", refs)
    raw, _ = compare.diff(compare.dump(python, PREFIXES), compare.dump(rust, PREFIXES), ("python", "rust"))
    assert [(f["kind"], f["only_rust"]) for f in raw] == [("columns", ["ref"])]  # the plain diff sees it
    findings, notes = v10_python_vs_rust(python, rust)
    expected = [] if problem is None else [{"kind": "v10-column", "table": "chat_folders", "column": "ref", **problem}]
    assert findings == expected
    assert "F" * 21 not in json.dumps(findings)
    assert [n["note"] for n in notes] == ["v10-column"]
    schema = [{"kind": "schema", "key": "column-only-in-alembic:chat_folders.ref"}]
    other = [{"kind": "schema", "key": "column-only-in-alembic:chat_folders.label"}]
    assert compare.expect_v10_schema(schema + other, notes) == other


def test_other_new_columns_and_shared_refs_still_fail(tmp_path):
    # A column v10 does not list stays a finding.
    findings, notes = v10_python_vs_rust(
        folder_archive(tmp_path / "a", "python", None),
        folder_archive(tmp_path / "a", "rust", FOLDER_REFS, column="label"),
    )
    assert [f["kind"] for f in findings] == ["columns"] and notes == []
    # When Python has the column too, its values are compared as usual.
    findings, notes = v10_python_vs_rust(
        folder_archive(tmp_path / "b", "python", FOLDER_REFS),
        folder_archive(tmp_path / "b", "rust", FOLDER_REFS[::-1]),
    )
    assert [f["kind"] for f in findings] == ["rows"] and notes == []
    assert compare.expect_v10_schema([{"kind": "schema", "key": "column-only-in-alembic:chat_folders.ref"}], notes)


def test_no_builtin_fixture_expects_an_old_folder_refusal():
    from rust.parity.upgrade import answers

    # #894 serves the file a row migration 013 moved, as 9.14.2 does, so every
    # revision compares the old-folder photo with 9.14.2's answer.
    assert set(answers.FIXTURES) == {"seed", "builtin"}
    assert "old_folder" not in answers.Fixture.__dataclass_fields__


def test_seed_uses_the_live_columns(tmp_path):
    with closing(sqlite3.connect(tmp_path / "s.db")) as conn:
        conn.executescript(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, need TEXT NOT NULL, opt TEXT, d TEXT NOT NULL DEFAULT 'x')"
        )
        skipped = compare.seed(conn, "sqlite", [("t", {"need": "a", "later": 1}), ("absent", {"x": 1})])
        assert skipped == {"tables": ["absent"], "columns": [["t", "later"]]}
        assert conn.execute("SELECT need, opt, d FROM t").fetchall() == [("a", None, "x")]
        with pytest.raises(compare.SetupError, match="need"):
            compare.seed(conn, "sqlite", [("t", {"opt": "b"})])


def test_fixture_rows_cover_acl_share_links_and_media(tmp_path):
    rows = compare.fixture_rows(tmp_path, orphans=True)
    tables = {table for table, _ in rows}
    assert {"viewer_accounts", "viewer_tokens", "viewer_sessions", "push_subscriptions", "media"} <= tables
    paths = [row["file_path"] for table, row in rows if table == "media"]
    assert str(tmp_path / "1001/photo_1.jpg") in paths
    assert "1001/photo_1.jpg" in paths and "/data/backups/media/-2002/report.bin" in paths and None in paths


# ---------------------------------------------------------------------------
# Arguments
# ---------------------------------------------------------------------------


@pytest.fixture
def cli(tmp_path):
    rust = tmp_path / "telegram-archive"
    rust.write_text("#!/bin/sh\nexit 0\n")
    rust.chmod(0o755)
    repo = tmp_path / "repo"
    (repo / "telegram_archive").mkdir(parents=True)
    (repo / "telegram_archive" / "alembic.ini").touch()
    return ["--rust", str(rust), "--repo", str(repo)]


@pytest.mark.parametrize(
    "extra",
    [
        ["--backend", "postgres"],  # no socket
        ["--backend", "postgres", "--pg-socket", "/nonexistent"],
        ["--media", "/"],  # media without a passed-in archive
        ["--sqlite", "/nonexistent.db"],
        ["--pg-template", "x"],  # PostgreSQL option on the SQLite backend
        ["--fixture-revision", "022"],
    ],
)
def test_bad_arguments_are_refused(cli, extra):
    with pytest.raises(SystemExit):
        compare.parse(cli + extra)


def test_unsafe_postgres_names_are_refused(cli, tmp_path):
    socket = tmp_path / "socket"
    socket.mkdir()
    (socket / ".s.PGSQL.5432").touch()
    base = cli + ["--backend", "postgres", "--pg-socket", str(socket)]
    assert compare.parse(base + ["--pg-template", "old_archive"]).cluster.socket == socket.resolve()
    for extra in (["--pg-template", 'x"; DROP'], ["--pg-template", "upgrade_cmp_python"]):
        with pytest.raises(SystemExit):
            compare.parse(base + extra)


# ---------------------------------------------------------------------------
# End to end with the real Python migrations and a stand-in Rust binary
# ---------------------------------------------------------------------------

FAKE = """#!{python}
# Stand-in for the Rust CLI: runs the Python migration, then plants one change.
import os, sqlite3, sys
sys.path.insert(0, {repo!r})
assert sys.argv[1:] == ["migrate"], sys.argv
from telegram_archive.__main__ import main
sys.argv = ["telegram-archive", "migrate"]
code = main()
db = os.environ["DATABASE_URL"].removeprefix("sqlite:///")
media = os.path.join(os.environ["BACKUP_PATH"], "media")
plant = {plant!r}
repeat = os.path.exists("ran-once")
open("ran-once", "w").close()
with sqlite3.connect(db) as conn:
    if plant == "share-link":
        conn.execute("UPDATE viewer_tokens SET is_revoked=1 WHERE token_hash='th1'")
    if plant == "acl":
        conn.execute("UPDATE viewer_accounts SET allowed_chat_refs='[]' WHERE username='reader'")
    if plant == "not-idempotent" and repeat:
        conn.execute("INSERT INTO metadata (key, value) VALUES ('second', 'run')")
if plant in ("v10-marker", "stray-file"):
    # v10 writes its identity record beside the database; any other new file must still fail.
    name = ".telegram-archive-database.json" if plant == "v10-marker" else ".telegram-archive-extra.json"
    open(os.path.join(os.environ["BACKUP_PATH"], name), "w").write('{{"synthetic": true}}\\n')
if plant == "media":
    path = os.path.join(media, "1001", "photo_1.jpg")
    data = bytearray(open(path, "rb").read())
    data[0] ^= 1
    open(path, "wb").write(bytes(data))
sys.exit(code)
"""


def project_ready():
    if not (compare.ROOT / "telegram_archive" / "alembic.ini").is_file():
        return None
    pytest.importorskip("alembic")
    pytest.importorskip("sqlalchemy")
    sys.path.insert(0, str(compare.ROOT))
    from telegram_archive import __version__

    return __version__


@pytest.mark.parametrize(
    ("plant", "section", "kind"),
    [
        (None, None, None),  # positive control: identical engines agree
        ("v10-marker", None, None),  # the v10 identity record is expected on the Rust side
        ("stray-file", "python-vs-rust", "file"),
        ("share-link", "python-vs-rust", "rows"),
        ("acl", "python-vs-rust", "rows"),
        ("media", "media-unchanged", "file"),
        ("not-idempotent", "rust-repeat", "rows"),
    ],
)
def test_end_to_end_sqlite(tmp_path, monkeypatch, plant, section, kind):
    monkeypatch.setenv("PYTHON_DOTENV_DISABLED", "1")  # main() sets it; restore after the test
    version = project_ready()
    if version is None:
        pytest.skip("needs the project checkout around rust/parity/upgrade")
    rust = tmp_path / "fake-rust"
    rust.write_text(FAKE.format(python=sys.executable, repo=str(compare.ROOT), plant=plant))
    rust.chmod(0o755)
    report = tmp_path / "report.json"
    code = compare.main(
        [
            "--rust",
            str(rust),
            "--expect-version",
            version,
            "--workdir",
            str(tmp_path / "work"),
            "--report",
            str(report),
            "--timeout",
            "300",
        ]
    )
    result = json.loads(report.read_text())
    assert "error" not in result, result.get("error")
    sections = result["backends"]["sqlite"]["sections"]
    if section is None:
        assert code == 0, {name: part["findings"] for name, part in sections.items()}
        assert result["backends"]["sqlite"]["orm"]["rust"]["rows"]["viewer_tokens"] == 4
        marked = [n for n in sections["python-vs-rust"]["notes"] if n.get("note") == "v10-identity-record"]
        assert bool(marked) == (plant == "v10-marker"), sections["python-vs-rust"]["notes"]
        return
    assert code == 1
    assert kind in {f["kind"] for f in sections[section]["findings"]}, sections[section]


def test_window_bounds_are_inclusive_and_padded():
    start = datetime(2026, 1, 1, 0, 0, 0, 900000)
    window = compare.Window(start, start + timedelta(seconds=2))
    assert window.contains(datetime(2026, 1, 1))  # truncated start second
    assert window.contains(start + timedelta(seconds=3))
    assert not window.contains(start + timedelta(seconds=4))
    assert not window.contains(datetime(2025, 12, 31, 23, 59, 59))


# ---------------------------------------------------------------------------
# The published 9.14.2 image started on a v10 archive: a stand-in docker client
# ---------------------------------------------------------------------------

FAKE_DOCKER = """#!{python}
# Stand-in for `docker run <image>`: the 9.14.2 entrypoint migrates, then runs the command.
import os, subprocess, sys
args = sys.argv[1:]
if args[:1] == ["rm"]:
    sys.exit(0)
assert args[0] == "run", args
image = {image!r}
if {broken!r}:
    print("Unable to find image locally", file=sys.stderr)
    sys.exit(125)
env = {{"PATH": os.defpath, "PYTHONPATH": {repo!r}, "PYTHON_DOTENV_DISABLED": "1"}}
for flag, value in zip(args, args[1:]):
    if flag == "--env":
        key, _, item = value.partition("=")
        env[key] = item
command = args[args.index(image) + 1 :]
print("SQLite database found at " + env["DATABASE_PATH"] + " - running migrations...", flush=True)
env["DATABASE_URL"] = "sqlite:///" + env["DATABASE_PATH"]
code = subprocess.run([sys.executable, "-m", "telegram_archive", "migrate"], env=env).returncode
if code or not command:
    sys.exit(code or 1)  # the scheduler stops: synthetic credentials reach no server
os.execvpe(command[0], command, env)
"""

CHANGE_ROW = shlex.join(
    [
        "python3",
        "-c",
        "import os, sqlite3; c = sqlite3.connect(os.environ['DATABASE_PATH']); "
        "c.execute('UPDATE messages SET text=? WHERE rowid=(SELECT min(rowid) FROM messages)', ('changed',)); "
        "c.commit()",
    ]
)
ADD_FILE = shlex.join(["python3", "-c", "import os; open(os.environ['BACKUP_PATH'] + '/written-by-9', 'w').close()"])


@pytest.mark.parametrize(
    ("command", "broken", "seconds", "kind"),
    [
        ("", False, "300", None),  # positive control: 9.14.2 starts, stops, changes nothing
        ("sleep 60", False, "3", None),  # still running at the limit, nothing changed
        (CHANGE_ROW, False, "300", "rows"),  # red control: a start that changes a row fails
        (ADD_FILE, False, "300", "file"),  # red control: a start that writes a file fails
        ("", True, "300", "published-start-did-not-run"),  # the image never ran: no proof
    ],
)
def test_published_9_start_must_refuse_or_change_nothing(tmp_path, monkeypatch, command, broken, seconds, kind):
    monkeypatch.setenv("PYTHON_DOTENV_DISABLED", "1")
    version = project_ready()
    if version is None:
        pytest.skip("needs the project checkout around rust/parity/upgrade")
    rust = tmp_path / "fake-rust"
    rust.write_text(FAKE.format(python=sys.executable, repo=str(compare.ROOT), plant=None))
    rust.chmod(0o755)
    docker = tmp_path / "fake-docker"
    image = "sha256:" + "9" * 64
    docker.write_text(FAKE_DOCKER.format(python=sys.executable, repo=str(compare.ROOT), image=image, broken=broken))
    docker.chmod(0o755)
    report = tmp_path / "report.json"
    argv = ["--rust", str(rust), "--expect-version", version, "--workdir", str(tmp_path / "work")]
    argv += ["--report", str(report), "--timeout", "300", "--published-9", image, "--docker", str(docker)]
    argv += ["--published-9-seconds", seconds]
    if command:
        argv += ["--published-9-command", command]
    code = compare.main(argv)
    result = json.loads(report.read_text())
    assert "error" not in result, result.get("error")
    outcome = result["backends"]["sqlite"]
    start = outcome["sections"][compare.PUBLISHED_9]
    if kind is None:
        assert code == 0, start["findings"]
        assert outcome["published_9"]["reached_archive"] is True
        assert outcome["published_9"]["outcome"] == ("running" if command else "refused")
        return
    assert code == 1
    assert kind in {f["kind"] for f in start["findings"]}, start


def test_published_9_command_needs_the_image(cli):
    with pytest.raises(SystemExit):
        compare.parse(cli + ["--published-9-command", "true"])


def test_copy_sqlite_refuses_hot_rollback_journal(tmp_path):
    live = tmp_path / "live.db"
    with closing(sqlite3.connect(live)) as conn:
        conn.execute("PRAGMA journal_mode=DELETE")
        conn.execute("CREATE TABLE t (v TEXT)")
        conn.execute("INSERT INTO t VALUES ('committed')")
        conn.commit()
        conn.execute("BEGIN IMMEDIATE")
        conn.execute("INSERT INTO t VALUES ('uncommitted')")
        # Copy the main file and active rollback journal while the transaction is open.
        src = tmp_path / "hot.db"
        journal = tmp_path / "hot.db-journal"
        src.write_bytes(live.read_bytes())
        live_journal = tmp_path / "live.db-journal"
        assert live_journal.exists() and live_journal.stat().st_size > 0
        journal.write_bytes(live_journal.read_bytes())
        conn.rollback()
    before_db = src.read_bytes()
    before_journal = journal.read_bytes()
    dst = tmp_path / "copy" / "telegram_backup.db"
    with pytest.raises(compare.SetupError, match="journal"):
        compare.copy_sqlite(src, dst)
    assert not dst.exists()
    assert src.read_bytes() == before_db
    assert journal.read_bytes() == before_journal


def test_overlong_or_colliding_postgres_names_are_refused(cli, tmp_path):
    socket = tmp_path / "socket"
    socket.mkdir()
    (socket / ".s.PGSQL.5432").touch()
    viewer = tmp_path / "viewer"
    viewer.write_text("#!/bin/sh\nexit 0\n")
    viewer.chmod(0o755)
    base = cli + ["--backend", "postgres", "--pg-socket", str(socket)]
    # 55 chars + "_fixture" (8) = 63 bytes: accepted.
    assert compare.parse(base + ["--pg-prefix", "p" * 55]).pg_prefix == "p" * 55
    for extra in (
        ["--pg-prefix", "p" * 56],  # _fixture is 64 bytes
        ["--pg-prefix", "p" * 57, "--pg-template", "old_archive"],  # _python is 64 bytes
        ["--pg-prefix", "p" * 54, "--pg-template", "old_archive", "--published-9", "img"],  # _published is 64 bytes
        ["--pg-prefix", "p" * 58, "--pg-template", "old_archive", "--viewer", str(viewer)],  # _vm_pp is 64 bytes
        ["--pg-prefix", "p", "--pg-template", "p_python"],
        ["--pg-prefix", "p", "--pg-template", "p_vm_pp", "--viewer", str(viewer)],
    ):
        with pytest.raises(SystemExit):
            compare.parse(base + extra)


def test_passed_in_archive_has_no_seed_expectations_by_default(tmp_path, monkeypatch):
    monkeypatch.setenv("PYTHON_DOTENV_DISABLED", "1")
    version = project_ready()
    if version is None:
        pytest.skip("needs the project checkout around rust/parity/upgrade")
    rust = tmp_path / "fake-rust"
    rust.write_text(FAKE.format(python=sys.executable, repo=str(compare.ROOT), plant=None))
    rust.chmod(0o755)
    viewer = tmp_path / "fake-viewer"
    viewer.write_text("#!/bin/sh\nexit 0\n")
    viewer.chmod(0o755)
    # Build a minimal valid old SQLite archive using the comparator itself, then pass it via --sqlite.
    source_db = tmp_path / "arbitrary.db"
    runner = compare.Runner(compare.ROOT, rust, 300.0)
    target = compare.Target("sqlite", tmp_path / "seed_build", database=source_db)
    target.backups.mkdir(parents=True)
    runner.helper("alembic", target, "alembic", "044")

    seen = []
    from rust.parity.upgrade import answers

    def fake_check(self, stage, copies, windows, work, fixture_name):
        seen.append((stage, fixture_name))
        return [], []

    monkeypatch.setattr(answers.Viewers, "check", fake_check)

    # Default for --sqlite: no synthetic seed expectations (fixture_name is None).
    report = tmp_path / "report-default.json"
    code = compare.main(
        [
            "--rust",
            str(rust),
            "--viewer",
            str(viewer),
            "--sqlite",
            str(source_db),
            "--expect-version",
            version,
            "--workdir",
            str(tmp_path / "work-default"),
            "--report",
            str(report),
        ]
    )
    assert code == 0, report.read_text()
    assert seen == [("migrated", None), ("reopened", None)]

    # Explicit --viewer-fixture seed selects seed expectations.
    seen.clear()
    report_seed = tmp_path / "report-seed.json"
    code = compare.main(
        [
            "--rust",
            str(rust),
            "--viewer",
            str(viewer),
            "--viewer-fixture",
            "seed",
            "--sqlite",
            str(source_db),
            "--expect-version",
            version,
            "--workdir",
            str(tmp_path / "work-seed"),
            "--report",
            str(report_seed),
        ]
    )
    assert code == 0, report_seed.read_text()
    assert seen == [("migrated", "seed"), ("reopened", "seed")]


def test_v10_columns_come_from_the_ta_db_list(tmp_path):
    from rust.parity.upgrade import interrupt

    assert ("chat_folders", "ref") in compare.V10_COLUMNS
    assert compare.V10_COLUMNS == interrupt.V10_COLUMNS
    listed = tmp_path / "parity.py"
    listed.write_text('V10_COLUMNS = (("chat_folders", "ref"), ("chats", "extra"))\n', encoding="utf-8")
    assert compare.v10_columns(listed) == (("chat_folders", "ref"), ("chats", "extra"))
    listed.write_text("OTHER = ()\n", encoding="utf-8")
    with pytest.raises(ValueError):
        compare.v10_columns(listed)


def _folder_answer(rows):
    body = {"folders": rows}
    return {
        "status": 200,
        "body": body,
        "headers": {"content-length": [str(len(json.dumps(body, separators=(",", ":"))))]},
    }


def test_python_migrated_viewer_allows_only_empty_native_folders():
    """A Python-migrated archive has folders in 9.x but none in the v10 viewer until backup migrate."""
    python = _folder_answer([{"id": 3, "title": "Synthetic folder"}])
    empty_native = _folder_answer([])

    expected = answers.expect_unmigrated_folders(python, empty_native)

    assert answers.first_diff(expected, empty_native) is None

    different_native = _folder_answer([{"id": 9, "title": "Different folder"}])
    expected = answers.expect_unmigrated_folders(python, different_native)
    assert answers.first_diff(expected, different_native) is not None


FOLDER_PLAN = ["/api/folders"]


def _viewer_sets(*, python_native, rust_native):
    python_folders = _folder_answer([{"id": 3, "title": "Synthetic folder"}])
    return {
        ("python", "python"): (FOLDER_PLAN, {answers.LOGIN: {"status": 200}, "/api/folders": python_folders}),
        ("python", "native"): (FOLDER_PLAN, {answers.LOGIN: {"status": 200}, "/api/folders": python_native}),
        ("rust", "python"): (FOLDER_PLAN, {answers.LOGIN: {"status": 200}, "/api/folders": python_folders}),
        ("rust", "native"): (FOLDER_PLAN, {answers.LOGIN: {"status": 200}, "/api/folders": rust_native}),
    }


def _run_viewer_check(
    monkeypatch, tmp_path, sets, *, python_ref_missing, stage="migrated", failed_viewer=None, return_notes=False
):
    copies = {"python": object(), "rust": object()}
    schema = {copies["python"]: python_ref_missing, copies["rust"]: False}

    def collect(self, stage, side, viewer, target, home, plan, fixture, secret):
        if failed_viewer == (side, viewer):
            raise RuntimeError("synthetic viewer failure")
        return sets[side, viewer][0], sets[side, viewer][1], 0

    monkeypatch.setattr(answers.Viewers, "collect", collect)
    monkeypatch.setattr(answers, "fingerprint", lambda target: {})
    monkeypatch.setattr(answers, "verify", lambda fixture, answer_set: [])
    monkeypatch.setattr(answers, "folder_ref_missing", lambda target: schema[target])
    result = answers.Viewers(Path("/viewer"), tmp_path).check(stage, copies, {}, tmp_path / "work", None)
    return result if return_notes else result[0]


def test_missing_python_native_viewer_is_reported_without_escaping(monkeypatch, tmp_path):
    sets = _viewer_sets(python_native=_folder_answer([]), rust_native=_folder_answer([]))
    findings = _run_viewer_check(
        monkeypatch,
        tmp_path,
        sets,
        python_ref_missing=True,
        failed_viewer=("python", "native"),
    )
    assert any(
        finding["kind"] == "viewer-failed" and finding["side"] == "python" and finding["viewer"] == "native"
        for finding in findings
    )


def test_folder_ref_missing_reads_the_current_sqlite_schema(tmp_path):
    target = compare.Target("sqlite", tmp_path / "target", database=tmp_path / "archive.db")
    with sqlite3.connect(target.sqlite_file) as db:
        db.execute("CREATE TABLE chat_folders (id INTEGER, title TEXT)")
    assert answers.folder_ref_missing(target) is True
    with sqlite3.connect(target.sqlite_file) as db:
        db.execute("ALTER TABLE chat_folders ADD COLUMN ref TEXT")
    assert answers.folder_ref_missing(target) is False
    with sqlite3.connect(target.sqlite_file) as db:
        db.execute("DROP TABLE chat_folders")
    assert answers.folder_ref_missing(target) is False


@pytest.mark.parametrize("stage", ["migrated", "reopened"])
def test_unmigrated_folders_issue_shapes_are_accepted_on_python_side(monkeypatch, tmp_path, stage):
    sets = _viewer_sets(
        python_native=_folder_answer([]), rust_native=_folder_answer([{"id": 3, "title": "Synthetic folder"}])
    )
    assert _run_viewer_check(monkeypatch, tmp_path, sets, python_ref_missing=True, stage=stage) == []


def test_unmigrated_folders_note_is_recorded(monkeypatch, tmp_path):
    sets = _viewer_sets(
        python_native=_folder_answer([]), rust_native=_folder_answer([{"id": 3, "title": "Synthetic folder"}])
    )
    findings, notes = _run_viewer_check(monkeypatch, tmp_path, sets, python_ref_missing=True, return_notes=True)
    assert findings == []
    assert any(note.get("note") == "unmigrated-folders" for note in notes)


def test_unmigrated_folders_with_ref_still_reports_both_findings(monkeypatch, tmp_path):
    sets = _viewer_sets(
        python_native=_folder_answer([]), rust_native=_folder_answer([{"id": 3, "title": "Synthetic folder"}])
    )
    findings = _run_viewer_check(monkeypatch, tmp_path, sets, python_ref_missing=False)
    assert {finding["kind"] for finding in findings} == {"viewer-differs", "viewer-copies-differ"}


def test_nonempty_python_native_folders_still_report_a_finding(monkeypatch, tmp_path):
    sets = _viewer_sets(
        python_native=_folder_answer([{"id": 9, "title": "Different folder"}]),
        rust_native=_folder_answer([{"id": 3, "title": "Synthetic folder"}]),
    )
    findings = _run_viewer_check(monkeypatch, tmp_path, sets, python_ref_missing=True)
    assert any(finding["kind"] == "viewer-differs" and finding["side"] == "python" for finding in findings)


def test_both_empty_native_answers_still_report_the_rust_side_at_check_level(monkeypatch, tmp_path):
    sets = _viewer_sets(python_native=_folder_answer([]), rust_native=_folder_answer([]))
    assert answers.across("native", sets, {}, python_folder_ref_missing=True) == []
    findings = _run_viewer_check(monkeypatch, tmp_path, sets, python_ref_missing=True)
    assert any(finding["kind"] == "viewer-differs" and finding["side"] == "rust" for finding in findings)


def test_across_keeps_a_no_ref_rust_copy_strict():
    sets = _viewer_sets(
        python_native=_folder_answer([{"id": 3, "title": "Synthetic folder"}]), rust_native=_folder_answer([])
    )
    findings = answers.across("native", sets, {}, python_folder_ref_missing=False)
    assert findings and findings[0]["url"] == "/api/folders"


def test_across_python_viewer_keeps_the_rust_copy_strict():
    sets = _viewer_sets(python_native=_folder_answer([]), rust_native=_folder_answer([]))
    sets[("rust", "python")] = (FOLDER_PLAN, {answers.LOGIN: {"status": 200}, "/api/folders": _folder_answer([])})
    findings = answers.across("python", sets, {}, python_folder_ref_missing=True)
    assert findings and findings[0]["url"] == "/api/folders"
