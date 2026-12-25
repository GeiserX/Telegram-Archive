# SPDX-License-Identifier: GPL-3.0-or-later
"""Prove the matrix accepts the Python reference and detects real durable differences."""

import os
import shutil
import sys

import pytest

from rust.parity.upgrade.interrupt import (
    CASES,
    PYTHON,
    V10_INDEXES,
    check_media_reference,
    check_reference,
    clone,
    compare,
    fingerprint,
    is_thumbnail_cache,
    is_v10_marker,
    lock,
    migrate_blank,
    unlock,
    without_v10_indexes,
)

pytestmark = pytest.mark.skipif(
    hasattr(os, "geteuid") and os.geteuid() == 0, reason="root ignores the read-only permissions under test"
)

# A candidate that delegates to the real Python CLI, with planted behaviour
# before (PRE) or after (POST) the reference migration.
SCRIPT = """\
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

{pre}
status = subprocess.run([sys.executable, "-m", "telegram_archive", *sys.argv[1:]]).returncode
{post}
sys.exit(status)
"""


def candidate(tmp_path, pre="", post=""):
    path = tmp_path / "candidate.py"
    path.write_text(SCRIPT.format(pre=pre, post=post), encoding="utf-8")
    return [sys.executable, str(path)]


@pytest.fixture(scope="module")
def blank(tmp_path_factory):
    return migrate_blank(tmp_path_factory.mktemp("schema"))


@pytest.fixture
def base(tmp_path):
    folder = tmp_path / "base"
    folder.mkdir()
    return folder


@pytest.mark.parametrize("case", CASES)
def test_reference_repeats(base, blank, case):
    assert compare(base, blank, case, PYTHON) == 0


def test_detects_a_migrator_that_drops_the_wal(tmp_path, base, blank, capsys):
    # Committed rows of the killed backup live only in the WAL.
    pre = """\
for suffix in ("-wal", "-shm"):
    Path(os.environ["DATABASE_PATH"] + suffix).unlink(missing_ok=True)
"""
    assert compare(base, blank, "checkpoint", candidate(tmp_path, pre=pre)) > 0
    lines = capsys.readouterr().out.splitlines()
    assert any(line.startswith("-after-migrate messages ") for line in lines)
    assert any(line.startswith("-after-migrate sync_status ") for line in lines)


def test_detects_changed_row_media_and_status(tmp_path, base, blank, capsys):
    post = """\
if status == 0:
    db = sqlite3.connect(os.environ["DATABASE_PATH"])
    with db:
        db.execute("UPDATE messages SET text='planted difference' WHERE chat_id=101 AND id=2")
    db.close()
    file = Path("data/backups/media/101/doc.bin")
    file.write_bytes(b"!" + file.read_bytes()[1:])
    status = 17
"""
    assert compare(base, blank, "interrupt", candidate(tmp_path, post=post)) > 0
    output = capsys.readouterr().out
    assert "+migrate exit 17" in output
    assert "planted difference" in output
    assert "candidate migrate changed media" in output
    assert "+tree file data/backups/media/101/doc.bin" in output


def test_detects_a_resurrected_uncommitted_row(tmp_path, base, blank, capsys):
    # Message 51 was only ever inside the transaction the writer never committed.
    post = """\
db = sqlite3.connect(os.environ["DATABASE_PATH"])
db.executescript('''
    CREATE TEMP TABLE planted AS SELECT * FROM messages WHERE chat_id=-1000000000202 AND id=50;
    UPDATE planted SET id=51;
    INSERT INTO main.messages SELECT * FROM planted;
''')
db.close()
"""
    assert compare(base, blank, "interrupt", candidate(tmp_path, post=post)) > 0
    lines = capsys.readouterr().out.splitlines()
    assert any(line.startswith("+after-migrate messages ") and "'id': 51" in line for line in lines)


def indexes(names):
    statements = "".join(f"CREATE INDEX {name} ON messages (date, id);" for name in sorted(names))
    return f"""\
if status == 0:
    db = sqlite3.connect(os.environ["DATABASE_PATH"])
    db.executescript("{statements}")
    db.close()
"""


def test_v10_indexes_are_ta_db_list():
    assert {
        "ix_message_versions_event_at",
        "ix_reaction_history_event_at",
        "ix_messages_deleted_event_at",
        "ix_media_transcripts_event_at",
    } == V10_INDEXES


@pytest.mark.parametrize("planted", [set(), {"ix_planted_fifth"}])
def test_the_v10_indexes_are_the_only_extra_schema_allowed(tmp_path, base, blank, capsys, planted):
    failures = compare(base, blank, "media", candidate(tmp_path, post=indexes(V10_INDEXES | planted)))
    if not planted:
        assert failures == 0
        return
    assert failures > 0
    lines = capsys.readouterr().out.splitlines()
    assert any(line.startswith("+after-migrate schema ('index', 'ix_planted_fifth'") for line in lines)
    assert not any("_event_at" in line for line in lines if line.startswith("+"))


def test_read_only_copy_must_stay_untouched(tmp_path, base, blank, capsys):
    post = 'os.chmod(os.environ["DATABASE_PATH"], 0o644)'
    assert compare(base, blank, "readonly", candidate(tmp_path, post=post)) > 0
    assert "candidate changed its read-only copy" in capsys.readouterr().out


def test_original_must_stay_untouched(tmp_path, base, blank, capsys):
    # The candidate's working copy sits beside the read-only source.
    post = """\
media = Path("../source/data/backups/media")
os.chmod(media, 0o755)
(media / "stray.bin").write_bytes(b"stray")
"""
    assert compare(base, blank, "media", candidate(tmp_path, post=post)) > 0
    output = capsys.readouterr().out
    assert "media: the original archive changed" in output
    assert "+file data/backups/media/stray.bin" in output


def test_reference_checks_reject_an_unseeded_archive(tmp_path, blank):
    copy = tmp_path / "blank.db"
    shutil.copyfile(blank, copy)
    for case in CASES:
        with pytest.raises(ValueError, match=case):
            check_reference(case, copy, {})
    with pytest.raises(ValueError, match="Missing files"):
        check_media_reference("media", ["python check-media exit 1", "python check-media |   Files in place:   1"])


def test_clone_keeps_bytes_and_links_and_lock_holds(tmp_path):
    source = tmp_path / "source"
    (source / "a").mkdir(parents=True)
    (source / "a/file.bin").write_bytes(b"\x00bytes\xff")
    (source / "a/link.bin").symlink_to("../_shared/missing.bin")
    lock(source)
    try:
        clone(source, tmp_path / "copy")
        assert fingerprint(source) == fingerprint(tmp_path / "copy")
        assert os.access(tmp_path / "copy/a/file.bin", os.W_OK)
        with pytest.raises(PermissionError):
            (source / "a/new.bin").write_bytes(b"")
        with pytest.raises(PermissionError):
            (source / "a/file.bin").write_bytes(b"")
    finally:
        unlock(source)


def test_only_the_v10_identity_record_is_allowed_as_an_extra_file():
    marker = "data/backups/.telegram-archive-database.json"
    state = [
        f"tree file {marker} 172 " + "a" * 64,
        f"file {marker} 172 " + "a" * 64,
        'tree ["sha256", "backup/.telegram-archive-database.json", "' + "b" * 64 + '"]',
        "tree file data/backups/.telegram-archive-database.json.tmp 3 " + "c" * 64,
        "tree file data/backups/media/telegram-archive-database.json 3 " + "d" * 64,
        'tree ["directory", "backup/.telegram-archive-database.json"]',
        "python status | .telegram-archive-database.json",
    ]
    assert [is_v10_marker(line) for line in state] == [True, True, True, False, False, False, False]
    assert without_v10_indexes(state) == state[3:]


def test_only_a_well_formed_v10_folder_ref_is_allowed():
    sql = "CREATE TABLE chat_folders (\n\tid INTEGER NOT NULL, \n\taccount_id INTEGER, \n\tPRIMARY KEY (account_id, id)\n)"
    added = sql.replace("account_id INTEGER, ", "account_id INTEGER, ref VARCHAR(22), ")
    python = [
        f"after-migrate schema {('table', 'chat_folders', 'chat_folders', sql)!r}",
        "after-migrate chat_folders columns ['id', 'account_id']",
        "after-migrate chat_folders {'id': 2, 'account_id': 1}",
    ]
    candidate = [
        f"after-migrate schema {('table', 'chat_folders', 'chat_folders', added)!r}",
        "after-migrate chat_folders columns ['id', 'account_id', 'ref']",
        "after-migrate chat_folders {'id': 2, 'account_id': 1, 'ref': '" + "A" * 21 + "_'}",
    ]
    assert without_v10_indexes(candidate) == python
    for bad in (None, "short", "A" * 21 + "!"):
        row = f"after-migrate chat_folders {{'id': 2, 'account_id': 1, 'ref': {bad!r}}}"
        assert without_v10_indexes([row]) == [row]
    other = "after-migrate chats {'id': 2, 'ref': '" + "A" * 22 + "'}"
    assert without_v10_indexes([other]) == [other]


def test_identity_record_is_recognised_under_any_state_label():
    record = '["sha256", "backup/.telegram-archive-database.json", "' + "e" * 64 + '"]'
    for label in ("resume", "no-repeats", "tree"):
        assert is_v10_marker(f"{label} {record}")
    assert not is_v10_marker('resume ["directory", "backup/.telegram-archive-database.json"]')
    assert not is_v10_marker("python status | " + record)
    assert not is_v10_marker("tree file data/backups/media/.telegram-archive-database.json 172 " + "a" * 64)
    assert not is_v10_marker('tree ["sha256", "backup/media/.telegram-archive-database.json", "' + "b" * 64 + '"]')


def test_only_the_media_thumbnail_cache_is_ignored():
    assert is_thumbnail_cache('resume ["directory", "backup/media/.thumbs"]')
    assert is_thumbnail_cache('tree ["directory", "backup/media/.thumbs/320/7"]')
    assert is_thumbnail_cache('tree ["sha256", "backup/media/.thumbs/320/7/a.jpg.webp", "' + "f" * 64 + '"]')
    assert is_thumbnail_cache("tree file data/backups/media/.thumbs/320/7/a.webp 9 " + "f" * 64)
    assert not is_thumbnail_cache('tree ["sha256", "backup/media/7/a.jpg", "' + "f" * 64 + '"]')
    assert not is_thumbnail_cache('tree ["directory", "backup/.thumbs"]')
    assert not is_thumbnail_cache('tree ["directory", "backup/media/7/.thumbs.d"]')
    assert not is_thumbnail_cache("after-reopen media/.thumbs row")
    assert not is_thumbnail_cache('tree ["directory", "backup/media/7/media/.thumbs"]')
    assert not is_thumbnail_cache("tree file other/media/.thumbs/320/7/a.webp 9 " + "f" * 64)
