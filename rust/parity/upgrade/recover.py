# SPDX-License-Identifier: GPL-3.0-or-later
"""Resume an interrupted Python 9.14.2 download after an upgrade, on copies only.

A synthetic replay builds an Alembic-stamped archive with the Python reference
transport of ``rust.parity.backup``. A second Python process runs the next
sweep and is stopped with SIGKILL while it downloads an MP4. The first 128 KiB
of the file are on disk and no media row marks it downloaded. The source tree
is then made read-only and is never opened again.

Each side gets a byte copy at the same absolute path, one after the other,
because the archive stores absolute media paths. The reference side runs
``python -m telegram_archive migrate`` and resumes with the Python transport.
The candidate side runs the candidate's ``migrate`` and resumes with the native
fake transport (``rust-replay``). A last sweep must download nothing. Both
trees are then reopened with the original Python package (``migrate``,
``check-media``, ``status --json``).

The driver compares both sides. It also checks each side on its own: every
message and the sync cursor are there, the media row is downloaded with the
full bytes, and no file except the killed process's private ``.part`` still
holds the cut-short bytes. The source must be byte-identical at the end.
"""

import argparse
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
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from rust.parity.backup.__main__ import DATABASE, REFERENCE, disk
from rust.parity.backup.__main__ import run as run_step
from rust.parity.upgrade.interrupt import (
    CLIP,
    GRAIN,
    HEAD,
    TIMEOUT,
    clone,
    entries,
    fingerprint,
    is_thumbnail_cache,
    lock,
    migrate_blank,
    publish,
    unlock,
    without_v10_indexes,
)

ROOT = Path(__file__).resolve().parents[3]
PYTHON = [sys.executable, "-B", "-m", "telegram_archive"]
SELF = [sys.executable, "-B", "-m", "rust.parity.upgrade.recover"]
DUMP = [sys.executable, "-B", "-m", "rust.parity.upgrade.interrupt", "--dump"]

OWNER = 301
PEER = 7
DOC = 4242
TARGET = 5  # the message whose download is stopped
LAST = 6
FIRST, KILLED, RESUME, AGAIN = range(4)
CUT = CLIP[:GRAIN]
MIB = 1024 * 1024
# ``total_size_mb`` inside a cached_stats value, as JSON in a row line or as
# the escaped JSON of a traffic line.
STATS_SIZE = re.compile(r'(total_size_mb\\?": )([0-9.]+)')

CASES = {
    "partial": "SIGKILL during a download: the cut-short bytes sit in the killed process's private .part file",
    "short-at-path": "the same stop with the cut-short bytes at the file's own chat path, as a direct download left them",
}


def fixture() -> dict:
    """A version 1 replay: a clean first sweep, the stopped one, the resume and an empty sweep."""

    def at(hour: int) -> str:
        return f"2025-05-01T{hour:02}:00:00Z"

    history = [
        {"id": 1, "date": at(8), "text": "First"},
        {"id": 2, "date": at(8), "text": "Second", "out": True},
        {"id": 3, "date": at(9), "text": "Third"},
        {"id": 4, "date": at(9), "text": "Fourth"},
        {"id": TARGET, "date": at(9), "text": "Clip", "document": {"id": DOC, "name": "clip.mp4", "hex": CLIP.hex()}},
        {"id": LAST, "date": at(9), "text": "After the clip", "reply_to": TARGET},
    ]
    steps = [
        {"name": "first-sweep", "now": at(10), "through": 2},
        {"name": "killed-download", "now": at(11), "through": LAST},
        {"name": "resume", "now": at(14), "through": LAST},
        {"name": "no-repeats", "now": at(15), "through": LAST},
    ]
    return {"version": 1, "owner": OWNER, "peer": PEER, "history": history, "steps": steps}


# ---------------------------------------------------------------------------
# Processes


def ensure_importable() -> None:
    """``rust.parity.backup.run`` hands PYTHONPATH to the reference transport only from this environment."""
    paths = [path for path in os.environ.get("PYTHONPATH", "").split(os.pathsep) if path]
    if str(ROOT) not in paths:
        os.environ["PYTHONPATH"] = os.pathsep.join([str(ROOT), *paths])


def environment(root: Path) -> dict[str, str]:
    """The replay layout for the CLIs: ``archive.sqlite`` and ``backup/media`` under one private home."""
    return {
        "HOME": str(root),
        "PATH": os.defpath,
        "PYTHONPATH": str(ROOT),
        "PYTHON_DOTENV_DISABLED": "1",
        "PYTHONNOUSERSITE": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
        "TZ": "UTC",
        "DATABASE_PATH": str(root / DATABASE),
        "BACKUP_PATH": str(root / "backup"),
        "SESSION_DIR": str(root / "session"),
    }


def invoke(root: Path, command: list[str], *args: str) -> subprocess.CompletedProcess:
    return subprocess.run([*command, *args], cwd=root, env=environment(root), capture_output=True, timeout=TIMEOUT)


def run_writer(work: Path, replay: Path) -> dict:
    """Run the stopped sweep with the Python transport. Kill it once it holds the download."""
    report_path = work.parent / "writer.json"
    log_path = work.parent / "writer.log"
    command = [*SELF, "--writer", "--fixture", str(replay), "--root", str(work), "--report", str(report_path)]
    env = {"HOME": str(work), "PATH": os.defpath, "TZ": "UTC", "PYTHON_DOTENV_DISABLED": "1", "PYTHONPATH": str(ROOT)}
    with open(log_path, "wb") as log:
        process = subprocess.Popen(command, cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + TIMEOUT
            while not report_path.exists():
                status = process.poll()
                if status is not None:
                    raise ValueError(
                        f"writer exited {status} before it held the download:\n" + log_path.read_text(errors="replace")
                    )
                if time.monotonic() > deadline:
                    raise ValueError(f"writer did not reach the download in {TIMEOUT}s")
                time.sleep(0.05)
        finally:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=TIMEOUT)
    return json.loads(report_path.read_bytes())


def write(replay: Path, root: Path, report_path: Path) -> None:
    """The stopped sweep. Runs in its own process like ``rust.parity.backup.reference``."""
    from rust.parity.backup import reference

    root = root.resolve()
    os.environ.clear()
    os.environ.update(HOME=str(root), PATH=os.defpath, TZ="UTC")
    reference.postgres_socket = None
    sys.addaudithook(reference.offline)

    class Holding(reference.Traffic):
        async def download_media(self, message, file):
            # The first Telethon part is on disk. Report, then never finish.
            path = Path(file)
            path.write_bytes(CUT)
            partial = path.resolve().relative_to(root).as_posix()
            publish(report_path, {"message": message.id, "partial": partial})
            await asyncio.Event().wait()

    reference.Traffic = Holding
    data = json.loads(replay.read_bytes())
    with patch("dotenv.load_dotenv", return_value=False):
        asyncio.run(reference.replay(root, data, data["steps"][KILLED]))
    raise RuntimeError("the held download returned")


# ---------------------------------------------------------------------------
# Reading state


def traffic(snapshot: list[str]) -> list:
    return [json.loads(line)[1] for line in snapshot if line.startswith('["traffic",')]


def dump(root: Path, label: str) -> list[str]:
    result = subprocess.run(
        [*DUMP, str(root / DATABASE)], cwd=root, env=environment(root), capture_output=True, timeout=TIMEOUT
    )
    if result.returncode:
        raise ValueError(f"{label}: dump failed: {result.stderr.decode(errors='replace')}")
    return result.stdout.decode().splitlines()


def normalize_status(output: str) -> str:
    """The same normalization as ``rust.parity.upgrade.interrupt.reopen``."""
    try:
        payload = json.loads(output)
    except ValueError:
        payload = None
    if isinstance(payload, dict):
        payload.get("database", {}).pop("size_bytes", None)
        output = json.dumps(payload, indent=1, sort_keys=True)
    return re.sub(r"expected at [0-9T:.+-]+", "expected at <schedule fire>", output)


def reopen(root: Path, label: str) -> list[str]:
    """Reopen one side with the original Python package. Exit statuses and output are state."""
    state = [f"before-reopen {line}" for line in dump(root, label)]
    for args in (("migrate",), ("check-media",), ("status", "--json")):
        result = invoke(root, PYTHON, *args)
        state.append(f"python {' '.join(args)} exit {result.returncode}")
        output = result.stdout.decode(errors="replace")
        if args[0] == "status" and output.strip():
            output = normalize_status(output)
        state.extend(f"python {args[0]} | {line}" for line in output.splitlines())
    state.extend(f"after-reopen {line}" for line in dump(root, label))
    state.extend(f"tree {line}" for line in sorted(disk(root)))
    return state


def query(root: Path, sql: str, *params) -> list[tuple]:
    with closing(sqlite3.connect(root / DATABASE)) as db:
        return db.execute(sql, params).fetchall()


def cut_short_files(root: Path) -> list[str]:
    """Regular files that hold exactly the bytes the killed download left."""
    found = []
    for path in sorted(entries(root)):
        if not path.is_symlink() and path.is_file() and path.stat().st_size == GRAIN and path.read_bytes() == CUT:
            found.append(path.relative_to(root).as_posix())
    return found


def storage_bytes(media: Path) -> tuple[int, int]:
    """9.x's storage total under ``media`` and the bytes of extra hard-link names in it.

    The total is ``telegram_archive.message_utils.compute_directory_size``: the
    lstat size of every regular file, links not followed, so a file with two
    names counts twice. The second number is what those extra names add.
    """
    total = extra = 0
    seen = set()
    for folder, _dirs, files in os.walk(media, followlinks=False):
        for name in files:
            info = os.lstat(os.path.join(folder, name))
            if stat.S_ISLNK(info.st_mode):
                continue
            total += info.st_size
            if (info.st_dev, info.st_ino) in seen:
                extra += info.st_size
            seen.add((info.st_dev, info.st_ino))
    return total, extra


def hard_link_stats(state: list[str], media: Path) -> list[str]:
    """Accept the one storage total v10 reports differently: hard links count once (#891).

    9.x counts a hard-linked file once per name, and v10 counts it once. The
    resume hard-links the complete download over a short file at the chat path,
    so both trees hold the same two names for one file. A candidate total equal
    to exactly the 9.x total minus the extra names' bytes is written back as the
    9.x total. An unchanged 9.x total already matches. Any other total stays
    as it is, and the comparison fails.
    """
    total, extra = storage_bytes(media)
    if not extra:
        return state
    v10 = round((total - extra) / MIB, 2)
    python = json.dumps(float(round(total / MIB, 2)))

    def accept(match: re.Match) -> str:
        return match[1] + python if float(match[2]) == v10 else match[0]

    return [STATS_SIZE.sub(accept, line) if "cached_stats" in line else line for line in state]


def final_entry(base: Path, blank: Path, replay: Path) -> str:
    """The chat entry an uninterrupted Python run gives the clip, relative to the archive root."""
    control = base / "control"
    control.mkdir()
    shutil.copyfile(blank, control / DATABASE)
    for index in (FIRST, RESUME):
        run_step(REFERENCE, replay, index, control, {})
    rows = query(control, "SELECT file_path FROM media WHERE chat_id=? AND message_id=?", PEER, TARGET)
    if len(rows) != 1 or not rows[0][0]:
        raise ValueError(f"control: expected one stored path for the clip, found {rows!r}")
    entry = Path(rows[0][0])
    if not entry.is_absolute():
        entry = control / "backup/media" / entry
    name = entry.relative_to(control).as_posix()
    shutil.rmtree(control)
    return name


# ---------------------------------------------------------------------------
# Checks


def check_killed(baseline: Path, report: dict, cut: str) -> None:
    """Reject a setup that did not stop inside the clip's download."""
    problems = []
    if query(baseline, "PRAGMA integrity_check") != [("ok",)]:
        problems.append("integrity check failed")
    if query(baseline, "SELECT version_num FROM alembic_version") != [(HEAD,)]:
        problems.append(f"the archive is not at Alembic {HEAD}")
    ids = {row[0] for row in query(baseline, "SELECT id FROM messages WHERE chat_id=?", PEER)}
    if not {1, 2} <= ids:
        problems.append(f"the first sweep is not committed: {sorted(ids)!r}")
    done = query(baseline, "SELECT count(*) FROM media WHERE chat_id=? AND message_id=? AND downloaded", PEER, TARGET)
    if done != [(0,)]:
        problems.append("the clip is already marked downloaded")
    if report.get("message") != TARGET:
        problems.append(f"the writer held another download: {report!r}")
    if cut_short_files(baseline) != [cut]:
        problems.append(f"expected the cut-short bytes only at {cut}, found {cut_short_files(baseline)!r}")
    if problems:
        raise ValueError("the stopped sweep is not the state this case tests: " + "; ".join(problems))


def check_recovered(root: Path, resume: list, again: list, state: list[str], allowed: str | None) -> list[str]:
    """What one side must show on its own after the resume."""
    problems = []
    if "migrate exit 0" not in state:
        problems.append("migrate failed")
    if query(root, "SELECT version_num FROM alembic_version") != [(HEAD,)]:
        problems.append(f"the archive is not at Alembic {HEAD}")
    ids = [row[0] for row in query(root, "SELECT id FROM messages WHERE chat_id=? ORDER BY id", PEER)]
    if ids != list(range(1, LAST + 1)):
        problems.append(f"messages {ids!r}")
    cursor = query(root, "SELECT last_message_id FROM sync_status WHERE chat_id=?", PEER)
    if cursor != [(LAST,)]:
        problems.append(f"sync cursor {cursor!r}")
    rows = query(
        root,
        "SELECT downloaded,file_size,content_hash,file_path FROM media WHERE chat_id=? AND message_id=?",
        PEER,
        TARGET,
    )
    digest = hashlib.sha256(CLIP).hexdigest()
    if len(rows) != 1 or rows[0][:3] != (1, len(CLIP), digest):
        problems.append(f"media row {[row[:3] for row in rows]!r}")
    else:
        path = Path(rows[0][3] or "")
        if not path.is_absolute():
            path = root / "backup/media" / path
        if not path.resolve().is_relative_to(root.resolve()) or not path.is_file():
            problems.append("the stored path does not lead to a file inside the archive")
        elif hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            problems.append("the stored path holds other bytes")
    downloads = [request for request in resume if request[0] == "download"]
    if downloads != [["download", TARGET, DOC, len(CLIP)]]:
        problems.append(f"resume downloads {downloads!r}")
    repeats = [request for request in again if request[0] == "download"]
    if repeats:
        problems.append(f"the empty sweep downloaded again {repeats!r}")
    for name in cut_short_files(root):
        if name != allowed:
            problems.append(f"cut-short bytes remain at {name}")
    text = "\n".join(state)
    if "python migrate exit 0" not in state or "python check-media exit 0" not in state:
        problems.append("Python could not reopen the archive")
    for label, count in (("Files in place", 1), ("Missing files", 0), ("Broken links", 0)):
        if not re.search(rf"^python check-media \| \s*{label}:\s+{count}\b", text, re.MULTILINE):
            problems.append(f"Python check-media did not report {label} = {count}")
    for label in ("Cut short", "Possibly damaged"):
        if f"python check-media |   {label}:" in text:
            problems.append(f"Python check-media reports {label}")
    return problems


# ---------------------------------------------------------------------------
# One case


def compare(base: Path, blank: Path, case: str, candidate: list[str], replay: list[str]) -> int:
    ensure_importable()
    # Stored paths and the writer's report use the real path (macOS /var is a link).
    base = base.resolve()
    data = base / "replay.json"
    data.write_text(json.dumps(fixture()), encoding="utf-8")
    moved = final_entry(base, blank, data) if case == "short-at-path" else None
    work = base / "work"
    work.mkdir()
    shutil.copyfile(blank, work / DATABASE)
    run_step(REFERENCE, data, FIRST, work, {})
    report = run_writer(work, data)
    cut = report["partial"]
    if moved:
        if os.path.lexists(work / moved):
            raise ValueError(f"{case}: the stopped sweep already created {moved}")
        (work / moved).parent.mkdir(parents=True, exist_ok=True)
        os.replace(work / cut, work / moved)
        cut = moved
    source = base / "source"
    clone(work, source)
    shutil.rmtree(work)
    try:
        lock(source)
        return run_case(base, source, data, report, cut, None if moved else cut, candidate, replay)
    finally:
        unlock(source)


def run_case(
    base: Path,
    source: Path,
    data: Path,
    report: dict,
    cut: str,
    allowed: str | None,
    candidate: list[str],
    replay: list[str],
) -> int:
    original = fingerprint(source, metadata=True)
    baseline = base / "baseline"
    clone(source, baseline)
    check_killed(baseline, report, cut)
    shutil.rmtree(baseline)

    # Every side runs at the same absolute path: media rows store absolute paths.
    work = base / "work"
    failures = 0
    states = []
    for label, cli, transport in (("python", PYTHON, REFERENCE), ("candidate", candidate, replay)):
        clone(source, work)
        try:
            result = invoke(work, cli, "migrate")
            state = [f"migrate exit {result.returncode}"]
            if result.returncode:
                print(f"{label} migrate returned {result.returncode}")
                print((result.stdout + result.stderr).decode(errors="replace"))
            refs: dict = {}
            resume = run_step(transport, data, RESUME, work, refs)
            again = run_step(transport, data, AGAIN, work, refs)
            state.extend(f"resume {line}" for line in resume)
            state.extend(f"no-repeats {line}" for line in again)
            state.extend(reopen(work, label))
            if label != "python":
                state = hard_link_stats(state, work / "backup/media")
            problems = check_recovered(work, traffic(resume), traffic(again), state, allowed)
        finally:
            work.rename(base / label)
        if problems and label == "python":
            raise ValueError("the reference did not recover: " + "; ".join(problems))
        for problem in problems:
            print(f"{label}: {problem}")
        failures += bool(problems)
        state = [line for line in state if not is_thumbnail_cache(line)]
        states.append(state if label == "python" else without_v10_indexes(state))
    if states[0] != states[1]:
        print(*difflib.unified_diff(*states, "python", "candidate", n=0, lineterm=""), sep="\n")
        failures += 1
    after = fingerprint(source, metadata=True)
    if after != original:
        print("the original archive changed")
        print(*difflib.unified_diff(original, after, "before", "after", n=0, lineterm=""), sep="\n")
        failures += 1
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--candidate", type=Path, help="trusted local Rust telegram-archive executable")
    parser.add_argument("--replay", type=Path, help="trusted local rust-replay executable")
    parser.add_argument("--case", choices=CASES, action="append", help="repeat to select cases (default all)")
    parser.add_argument("--writer", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--fixture", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--root", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--report", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.writer:
        write(args.fixture, args.root, args.report)
        return 0
    if args.candidate is None or args.replay is None:
        parser.error("--candidate and --replay are required")
    if hasattr(os, "geteuid") and os.geteuid() == 0:
        parser.error("run as an ordinary user: root ignores the read-only permissions this matrix tests")
    binary = str(args.candidate.resolve(strict=True))
    transport = str(args.replay.resolve(strict=True))
    failures = 0
    with TemporaryDirectory(prefix="upgrade-recover-") as tmp:
        root = Path(tmp).resolve()
        blank = migrate_blank(root / "blank")
        for case in args.case or CASES:
            print(f"{case}: {CASES[case]}", flush=True)
            with TemporaryDirectory(dir=root) as base:
                try:
                    failed = compare(Path(base), blank, case, [binary], [transport])
                except (OSError, sqlite3.Error, ValueError, KeyError, subprocess.SubprocessError) as error:
                    print(f"{case} failed: {error}")
                    failed = 1
                if failed:
                    command = [*SELF[:1], "-m", "rust.parity.upgrade.recover", "--candidate", binary]
                    print("Reproduce:", shlex.join([*command, "--replay", transport, "--case", case]))
                    failures += 1
    print(f"{failures} case(s) failed")
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main())
