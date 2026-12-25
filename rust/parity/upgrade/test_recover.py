# SPDX-License-Identifier: GPL-3.0-or-later
"""Prove the resume matrix accepts the Python reference and detects an unfinished recovery."""

import os
import shutil
import sys

import pytest

from rust.parity.backup.__main__ import DATABASE, REFERENCE
from rust.parity.upgrade.interrupt import CLIP, GRAIN, migrate_blank
from rust.parity.upgrade.recover import (
    CASES,
    DOC,
    PYTHON,
    ROOT,
    TARGET,
    check_killed,
    compare,
    fixture,
    hard_link_stats,
    storage_bytes,
)

pytestmark = pytest.mark.skipif(
    hasattr(os, "geteuid") and os.geteuid() == 0, reason="root ignores the read-only permissions under test"
)

# A transport that delegates to the Python reference, with planted behaviour
# before (PRE) or after (POST) it. ``step`` and ``root`` are parsed for them.
TRANSPORT = """\
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, {checkout!r})
from rust.parity.upgrade.interrupt import CLIP, GRAIN

args = sys.argv[1:]
step = int(args[args.index("--step") + 1])
root = Path(args[args.index("--root") + 1])
{pre}
result = subprocess.run(
    [sys.executable, "-B", "-m", "rust.parity.backup.reference", *args], cwd={checkout!r}, stdout=subprocess.PIPE
)
{post}
sys.stdout.buffer.write(result.stdout)
sys.exit(result.returncode)
"""

# A CLI that delegates to the real Python CLI and then exits with STATUS.
CLI = """\
import subprocess
import sys

status = subprocess.run([sys.executable, "-m", "telegram_archive", *sys.argv[1:]]).returncode
sys.exit(status or {status})
"""


def transport(tmp_path, pre="", post=""):
    path = tmp_path / "transport.py"
    path.write_text(TRANSPORT.format(checkout=str(ROOT), pre=pre, post=post), encoding="utf-8")
    return [sys.executable, str(path)]


@pytest.fixture(scope="module")
def blank(tmp_path_factory):
    return migrate_blank(tmp_path_factory.mktemp("schema"))


@pytest.fixture
def base(tmp_path):
    folder = tmp_path / "base"
    folder.mkdir()
    return folder


def test_fixture_is_a_replay_with_one_clip_longer_than_a_part():
    data = fixture()
    ids = [item["id"] for item in data["history"]]
    assert data["version"] == 1 and ids == sorted(set(ids))
    documents = [item for item in data["history"] if "document" in item]
    assert [item["id"] for item in documents] == [TARGET]
    assert documents[0]["document"]["id"] == DOC
    assert bytes.fromhex(documents[0]["document"]["hex"]) == CLIP
    assert len(CLIP) > GRAIN
    assert [step["through"] for step in data["steps"]] == [2, 6, 6, 6]


@pytest.mark.parametrize("case", CASES)
def test_reference_repeats(base, blank, case):
    assert compare(base, blank, case, PYTHON, REFERENCE) == 0


def test_detects_a_resume_left_for_the_next_run(tmp_path, base, blank, capsys):
    pre = """\
if step == 2:
    print("[]")
    sys.exit(0)
"""
    assert compare(base, blank, "partial", PYTHON, transport(tmp_path, pre=pre)) > 0
    output = capsys.readouterr().out
    assert "candidate: resume downloads []" in output
    assert "candidate: the empty sweep downloaded again" in output


def test_detects_a_resume_that_keeps_the_cut_short_bytes(tmp_path, base, blank, capsys):
    # The resume finishes the rows, then the published file goes back to the first part.
    post = """\
if step == 2:
    for path in (root / "backup/media/_shared").rglob("*clip.mp4"):
        if path.is_file() and not path.is_symlink():
            path.unlink()
            path.write_bytes(CLIP[:GRAIN])
"""
    assert compare(base, blank, "partial", PYTHON, transport(tmp_path, post=post)) > 0
    output = capsys.readouterr().out
    assert "candidate: cut-short bytes remain at backup/media/_shared/" in output
    assert "candidate: Python check-media reports Cut short" in output


def test_detects_a_failed_candidate_migrate(tmp_path, base, blank, capsys):
    cli = tmp_path / "cli.py"
    cli.write_text(CLI.format(status=17), encoding="utf-8")
    assert compare(base, blank, "partial", [sys.executable, str(cli)], REFERENCE) > 0
    output = capsys.readouterr().out
    assert "+migrate exit 17" in output
    assert "candidate: migrate failed" in output


def test_killed_check_rejects_an_archive_without_a_stopped_download(tmp_path, blank):
    copy = tmp_path / "archive"
    copy.mkdir()
    shutil.copyfile(blank, copy / DATABASE)
    with pytest.raises(ValueError, match="first sweep is not committed"):
        check_killed(copy, {"message": TARGET, "partial": "x.part"}, "x.part")


MIB_HALF = 512 * 1024

# Sets the total in the cached_stats each sweep writes, as if the candidate had
# computed it. The rest of the value is what the Python reference wrote.
PLANT_SIZE = """\
if step in (2, 3):
    import json
    import sqlite3

    db = sqlite3.connect(root / {database!r})
    value = json.loads(db.execute("SELECT value FROM metadata WHERE key='cached_stats'").fetchone()[0])
    value["total_size_mb"] = {size!r}
    db.execute("UPDATE metadata SET value=? WHERE key='cached_stats'", (json.dumps(value),))
    db.commit()
    db.close()
"""


def plant_size(tmp_path, size):
    return transport(tmp_path, post=PLANT_SIZE.format(database=DATABASE, size=size))


def test_short_at_path_hard_links_the_clip_into_two_names(base, blank):
    # The 9.x resume puts the complete download at the chat path as a hard link
    # to its _shared copy: the only reason the two storage totals differ.
    assert compare(base, blank, "short-at-path", PYTHON, REFERENCE) == 0
    total, extra = storage_bytes(base.resolve() / "python/backup/media")
    assert extra == len(CLIP)
    assert total == 2 * len(CLIP)


def test_accepts_the_v10_total_that_counts_a_hard_link_once(tmp_path, base, blank):
    # 200 040 bytes once is 0.19 MiB; the 9.x walk counts them twice, 0.38.
    assert compare(base, blank, "short-at-path", PYTHON, plant_size(tmp_path, 0.19)) == 0


@pytest.mark.parametrize("size", [0.2, 0.18, 0.0, 0.57])
def test_detects_any_other_storage_total(tmp_path, base, blank, capsys, size):
    assert compare(base, blank, "short-at-path", PYTHON, plant_size(tmp_path, size)) > 0
    output = capsys.readouterr().out
    assert '+resume ["row", "metadata", {"key": "cached_stats", "value": "{\\"chats\\": 1' in output
    assert f'total_size_mb\\": {size}' in output


def test_hard_link_stats_rewrites_only_the_v10_total(tmp_path):
    media = tmp_path / "media"
    (media / "7").mkdir(parents=True)
    (media / "_shared").mkdir()
    (media / "_shared/a.bin").write_bytes(bytes(MIB_HALF))
    os.link(media / "_shared/a.bin", media / "7/a.bin")
    (media / "7/b.bin").symlink_to(media / "_shared/a.bin")
    assert storage_bytes(media) == (2 * MIB_HALF, MIB_HALF)
    lines = [
        "after-reopen metadata {'key': 'cached_stats', 'value': '{\"total_size_mb\": 0.5}'}",
        "after-reopen metadata {'key': 'cached_stats', 'value': '{\"total_size_mb\": 0.51}'}",
        'resume ["row", "metadata", {"key": "cached_stats", "value": "{\\"total_size_mb\\": 0.5}"}]',
        'tree ["sha256", "total_size_mb": 0.5"]',
    ]
    assert hard_link_stats(lines, media) == [
        "after-reopen metadata {'key': 'cached_stats', 'value': '{\"total_size_mb\": 1.0}'}",
        lines[1],
        'resume ["row", "metadata", {"key": "cached_stats", "value": "{\\"total_size_mb\\": 1.0}"}]',
        lines[3],
    ]


def test_hard_link_stats_leaves_a_tree_without_hard_links(tmp_path):
    media = tmp_path / "media"
    media.mkdir()
    (media / "a.bin").write_bytes(bytes(MIB_HALF))
    lines = ["after-reopen metadata {'key': 'cached_stats', 'value': '{\"total_size_mb\": 0.25}'}"]
    assert hard_link_stats(lines, media) == lines
