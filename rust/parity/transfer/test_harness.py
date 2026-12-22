# SPDX-License-Identifier: GPL-3.0-or-later
"""Prove the driver accepts independent Python runs and detects real durable differences."""

import sqlite3
import subprocess
import sys
from contextlib import closing
from datetime import UTC, datetime, timedelta

import pytest

from rust.parity.transfer import __main__ as driver
from rust.parity.transfer.__main__ import PYTHON, Generated, compare, disk, migrate
from rust.parity.transfer.fixtures import CASES, DB, GROUP, MEDIA, Step, check_reference, seed


@pytest.fixture(scope="module")
def blank(tmp_path_factory):
    return migrate(tmp_path_factory.mktemp("schema"))


@pytest.mark.parametrize("case", CASES)
def test_reference_repeats(tmp_path, blank, case):
    assert compare(tmp_path, blank, case, PYTHON) == 0


def test_html_reference_rejects_noop_and_early_copy(tmp_path, blank):
    seed(tmp_path, blank, "html")
    steps = {step.name: step for step in CASES["html"]}
    with pytest.raises(ValueError, match="html-load"):
        check_reference(tmp_path, steps["html-load"])
    folder = tmp_path / MEDIA / str(GROUP)
    folder.mkdir(parents=True)
    (folder / "unexpected.bin").write_bytes(b"early")
    for name in ("html-missing-id", "html-preview"):
        with pytest.raises(ValueError, match="wrote media"):
            check_reference(tmp_path, steps[name])


def test_html_detects_lost_sender_and_changed_attachment(tmp_path, blank, monkeypatch, capsys):
    load = next(step for step in CASES["html"] if step.name == "html-load")
    monkeypatch.setitem(CASES, "html", [load])
    invoke = driver.invoke

    def diverge(root, command, args):
        result = invoke(root, command, args)
        if root.name == "candidate":
            with closing(sqlite3.connect(root / DB)) as db, db:
                db.execute("UPDATE messages SET sender_name=NULL WHERE id=3")
            file = root / MEDIA / str(GROUP) / f"import_{GROUP}_3_sample.bin"
            file.write_bytes(b"!" + file.read_bytes()[1:])
        return result

    monkeypatch.setattr(driver, "invoke", diverge)
    assert compare(tmp_path, blank, "html", PYTHON) > 0
    lines = capsys.readouterr().out.splitlines()
    assert any(line.startswith(f"+{DB} messages ") and "'sender_name': None" in line for line in lines)
    assert any(line.startswith(f"+file {MEDIA}/{GROUP}/import_{GROUP}_3_sample.bin b'!synthetic") for line in lines)


def test_detects_changes_after_real_cli(tmp_path, blank, capsys):
    # Let the real Python CLI finish its writes. Change one committed cell, one
    # byte without altering the file size, a link target and the process status.
    candidate = tmp_path / "difference.py"
    candidate.write_text(
        """\
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

status = subprocess.run([sys.executable, "-m", "telegram_archive", *sys.argv[1:]]).returncode
if "--repair" in sys.argv[1:] and status == 0:
    with sqlite3.connect(os.environ["DATABASE_PATH"]) as db:
        db.execute("UPDATE messages SET text='planted difference' WHERE id=2")
    folder = Path("data/backups/media/101")
    file = folder / "returned.bin"
    file.write_bytes(b"!" + file.read_bytes()[1:])
    link = folder / "found.bin"
    link.unlink()
    link.symlink_to("../_shared/missing.bin")
    status = 17
sys.exit(status)
""",
        encoding="utf-8",
    )
    assert compare(tmp_path, blank, "media", [sys.executable, str(candidate)]) > 0
    output = capsys.readouterr().out
    assert "+exit 17" in output
    assert "planted difference" in output
    assert "+file data/backups/media/101/returned.bin b'!synthetic" in output
    assert "+link data/backups/media/101/found.bin -> '../_shared/missing.bin'" in output


def test_generated_values_remain_bound():
    clock = Generated()
    now = datetime(2024, 3, 1, tzinfo=UTC)
    stamp = now.replace(tzinfo=None).isoformat(sep=" ")
    chat = dict(id=1, account_id=1, ref="A" * 22, created_at=stamp, updated_at=stamp)
    step = Step("first", ("import",))
    clock.normalize("chats", chat.copy(), step, now, now)
    with pytest.raises(ValueError, match="changed or reused"):
        clock.normalize("chats", {**chat, "ref": "B" * 21 + "g"}, step, now, now)
    with pytest.raises(ValueError, match="outside command interval"):
        clock.normalize(
            "users",
            dict(id=1, created_at=stamp, updated_at=stamp),
            step,
            now + timedelta(days=1),
            now + timedelta(days=2),
        )


def test_only_header_time_can_vary(tmp_path):
    start = datetime(2024, 3, 1, tzinfo=UTC)
    end = start + timedelta(seconds=2)
    path = tmp_path / "archive.json"
    step = Step("archive", ("export", "-o", path.name))

    def observe(stamp, body, exports):
        path.write_text(f'{{"export_date": "{stamp}", "value": "{body}"}}', encoding="utf-8")
        return list(disk(tmp_path, (), exports, step, start, end))

    early = start.isoformat()
    late = end.isoformat()
    bound = {}
    original = observe(early, early, bound)
    assert original == observe(late, early, {})
    assert original != observe(late, late, {})
    with pytest.raises(ValueError, match="changed after publication"):
        observe(late, early, bound)


def test_overlap_counts_must_distinguish_replayed_rows(tmp_path, blank):
    seed(tmp_path, blank, "html")
    for step in CASES["html"]:
        driver.prepare_step(tmp_path, step)
        result, _, _ = driver.invoke(tmp_path, PYTHON, step.args)
        assert result.returncode == step.status
        if step.name == "html-merge":
            break
    check_reference(tmp_path, step)
    with pytest.raises(ValueError, match="message_count"):
        check_reference(tmp_path, step, stored_count=True)
    with closing(sqlite3.connect(tmp_path / DB)) as db, db:
        db.execute("UPDATE sync_status SET message_count=4 WHERE chat_id=?", (GROUP,))
    check_reference(tmp_path, step, stored_count=True)
    with pytest.raises(ValueError, match="message_count"):
        check_reference(tmp_path, step)


def test_v10_checkpoint_maps_only_its_name_and_fingerprint(tmp_path):
    export = tmp_path / "result.json"
    export.write_bytes(b"0123456789")
    marker = '{"fingerprint": "%s:abc", "completed": [101], "started": -5}'
    row = {"key": "import_progress_v10", "value": marker % "sha256"}
    driver.v10_progress(row, export)
    assert row == {"key": "import_progress", "value": marker % "10"}
    other = {"key": "import_progress_v10", "value": marker.replace("[101]", "[]") % "sha256"}
    driver.v10_progress(other, export)
    assert other["value"] != marker % "10"
    with pytest.raises(ValueError, match="9.x import checkpoint"):
        driver.v10_progress({"key": "import_progress", "value": ""}, export)


def refusing(monkeypatch, plant=None):
    """Run the Python CLI as a 10.x candidate: v10 checkpoint, refusals without --merge."""
    steps = {step.name: step for step in CASES["import"]}
    monkeypatch.setitem(CASES, "import", [steps[name] for name in ("load", *driver.REFUSALS)])
    invoke = driver.invoke
    runs = []

    def candidate(root, command, args):
        if root.name != "candidate":
            return invoke(root, command, args)
        runs.append(args)
        if len(runs) > 1:
            status = 0 if plant == "exit" and len(runs) == 4 else 1
            if plant == "archive" and len(runs) == 3:
                with closing(sqlite3.connect(root / DB)) as db, db:
                    db.execute("UPDATE messages SET text='planted difference' WHERE chat_id=101")
            stderr = b"Import failed: chat 101 already has 1 message. Use --merge to import into it\n"
            now = datetime.now(UTC)
            return subprocess.CompletedProcess(args, status, b"", stderr), now, now
        result = invoke(root, command, args)
        with closing(sqlite3.connect(root / DB)) as db, db:
            db.execute("UPDATE metadata SET key='import_progress_v10' WHERE key='import_progress'")
        return result

    monkeypatch.setattr(driver, "invoke", candidate)


def test_refusal_allowance_accepts_only_an_unchanged_refusal(tmp_path, blank, monkeypatch, capsys):
    refusing(monkeypatch)
    assert compare(tmp_path, blank, "import", [sys.executable, "-m", "telegram_archive"]) == 0
    assert "retry-second known difference" in capsys.readouterr().out


def test_refusal_allowance_rejects_a_changed_archive(tmp_path, blank, monkeypatch, capsys):
    refusing(monkeypatch, plant="archive")
    assert compare(tmp_path, blank, "import", [sys.executable, "-m", "telegram_archive"]) > 0
    assert "planted difference" in capsys.readouterr().out


def test_refusal_allowance_rejects_a_successful_retry(tmp_path, blank, monkeypatch, capsys):
    refusing(monkeypatch, plant="exit")
    assert compare(tmp_path, blank, "import", [sys.executable, "-m", "telegram_archive"]) > 0
    output = capsys.readouterr().out
    assert "candidate returned 0, expected 1" in output
    assert "+exit 0" in output
