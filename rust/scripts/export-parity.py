#!/usr/bin/env python3
"""Repeatable byte-parity suite for ``export-chat --format html``.

Compares the Python implementation (``python -m telegram_archive``) with the
Rust release binary.  Each case writes one ZIP per implementation, then the
ZIPs are compared entry by entry: the entry names must appear in the same
order and every entry must have identical bytes.

The only tolerated difference is the export timestamp in ``*/index.html``
(the "Exported ... UTC" line / a ``<time>`` element).  A timestamp-only
difference is retried up to MAX_ATTEMPTS times to see whether both commands
can land in the same wall-clock second; if they still differ only there the
case is reported as ``MATCH(timestamp)``.

Usage (from the repository root):

    ./tmp/ta-venv/bin/python rust/scripts/export-parity.py

Exit status is non-zero on a real content difference, a missing output, or a
command failure.  The script is safe to re-run: every output is rewritten with
``--force`` and stale files are removed first.
"""

from __future__ import annotations

import difflib
import os
import re
import sqlite3
import subprocess
import sys
import zipfile
from pathlib import Path

# Repository root is two levels above rust/scripts/.
ROOT = Path(__file__).resolve().parents[2]
PYTHON = "./tmp/ta-venv/bin/python"
RUST = "./rust/target/release/telegram-archive"
OUT_DIR = ROOT / "tmp" / "agent-d"
MAX_ATTEMPTS = 8
COMMAND_TIMEOUT = 600  # seconds

# The export timestamp line: "Exported 2026-12-07 15:17:35 UTC by ...".
EXPORTED_RE = re.compile(
    r"Exported \d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(?:\.\d+)? UTC"
)
# A <time ...>...</time> element (attributes, if any, are normalised too).
TIME_ELEMENT_RE = re.compile(r"<time\b[^>]*>.*?</time>", re.DOTALL)
TIMESTAMP_PLACEHOLDER = "<EXPORT-TIMESTAMP>"


class Case:
    def __init__(self, name: str, backup: str, chat: str, extra: list[str]):
        self.name = name
        self.backup = ROOT / backup
        self.chat = chat
        self.extra = extra


def timestamp_free(data: bytes) -> bytes:
    """Blank out the export timestamp so two index.html files can be compared."""
    text = data.decode("utf-8", "surrogateescape")
    text = EXPORTED_RE.sub(TIMESTAMP_PLACEHOLDER, text)
    text = TIME_ELEMENT_RE.sub(TIMESTAMP_PLACEHOLDER, text)
    return text.encode("utf-8", "surrogateescape")


def first_difference(a: bytes, b: bytes) -> int | None:
    """Byte offset of the first difference, or None when equal."""
    limit = min(len(a), len(b))
    for i in range(limit):
        if a[i] != b[i]:
            return i
    if len(a) != len(b):
        return limit
    return None


def looks_text(data: bytes) -> bool:
    if b"\x00" in data:
        return False
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        return False
    return True


def unified_text_diff(name: str, py: bytes, rs: bytes) -> str:
    py_text = py.decode("utf-8", "replace").splitlines(keepends=True)
    rs_text = rs.decode("utf-8", "replace").splitlines(keepends=True)
    diff = list(
        difflib.unified_diff(
            py_text,
            rs_text,
            fromfile=f"python/{name}",
            tofile=f"rust/{name}",
            n=3,
        )
    )
    if len(diff) > 600:
        diff = diff[:600] + ["... (diff truncated)\n"]
    return "".join(diff)


def describe_entry_difference(name: str, py: bytes, rs: bytes) -> list[str]:
    offset = first_difference(py, rs)
    lines = [
        f"  entry: {name}",
        f"  python bytes: {len(py)}, rust bytes: {len(rs)}, first difference at byte offset: {offset}",
    ]
    if looks_text(py) and looks_text(rs):
        lines.append(unified_text_diff(name, py, rs).rstrip("\n"))
    else:
        start = max(0, (offset or 0) - 8)
        py_slice = py[start : (offset or 0) + 24]
        rs_slice = rs[start : (offset or 0) + 24]
        lines.append(f"  python around offset: {py_slice!r}")
        lines.append(f"  rust around offset:   {rs_slice!r}")
    return lines


def compare_zips(py_path: Path, rs_path: Path) -> dict:
    """Compare two ZIPs.

    Returns a dict with ``kind`` one of ``match``, ``timestamp`` or ``diff``
    plus ``entries`` (entry count) and, for differences, ``details`` lines.
    """
    try:
        py_zip = zipfile.ZipFile(py_path)
        rs_zip = zipfile.ZipFile(rs_path)
    except (OSError, zipfile.BadZipFile) as exc:
        return {
            "kind": "diff",
            "entries": 0,
            "details": [f"  cannot open ZIP: {exc}"],
        }

    with py_zip, rs_zip:
        py_names = py_zip.namelist()
        rs_names = rs_zip.namelist()
        if py_names != rs_names:
            details = ["  entry lists differ:"]
            only_py = [n for n in py_names if n not in rs_names]
            only_rs = [n for n in rs_names if n not in py_names]
            if only_py:
                details.append(f"  only in python: {only_py}")
            if only_rs:
                details.append(f"  only in rust: {only_rs}")
            if not only_py and not only_rs:
                details.append("  same names but a different order")
                details.append(f"  python: {py_names}")
                details.append(f"  rust:   {rs_names}")
            return {"kind": "diff", "entries": len(py_names), "details": details}

        differing = []
        for name in py_names:
            py_data = py_zip.read(name)
            rs_data = rs_zip.read(name)
            if py_data != rs_data:
                differing.append((name, py_data, rs_data))
        if not differing:
            return {"kind": "match", "entries": len(py_names), "details": []}

        timestamp_only = len(differing) == 1 and differing[0][0].endswith("/index.html")
        if timestamp_only:
            name, py_data, rs_data = differing[0]
            timestamp_only = timestamp_free(py_data) == timestamp_free(rs_data)

        if timestamp_only:
            name, py_data, rs_data = differing[0]
            return {
                "kind": "timestamp",
                "entries": len(py_names),
                "details": describe_entry_difference(name, py_data, rs_data),
            }

        details: list[str] = []
        for name, py_data, rs_data in differing:
            details.extend(describe_entry_difference(name, py_data, rs_data))
        return {"kind": "diff", "entries": len(py_names), "details": details}


def remove_if_exists(path: Path) -> None:
    try:
        path.unlink()
    except FileNotFoundError:
        pass


def run_command(cmd: list[str], env: dict[str, str]) -> tuple[bool, str]:
    try:
        proc = subprocess.run(
            cmd,
            cwd=ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=COMMAND_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        return False, f"timed out after {COMMAND_TIMEOUT}s: {' '.join(cmd)}"
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", "replace").strip()
        return False, f"exit {proc.returncode}: {' '.join(cmd)}\n{err}"
    return True, ""


def run_case(case: Case, index: int) -> dict:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    stem = f"{index:02d}-{re.sub(r'[^A-Za-z0-9_.-]+', '_', case.name)}"
    py_path = OUT_DIR / f"{stem}-py.zip"
    rs_path = OUT_DIR / f"{stem}-rust.zip"

    env = dict(os.environ)
    env["BACKUP_PATH"] = str(case.backup)

    base = ["export-chat", "--chat", case.chat, "--format", "html", *case.extra]
    py_cmd = [PYTHON, "-m", "telegram_archive", *base, "-o", str(py_path), "--force"]
    rs_cmd = [
        RUST,
        *base,
        "--data-dir",
        str(case.backup.parent),
        "-o",
        str(rs_path),
        "--force",
    ]

    last_timestamp_result = None
    for attempt in range(1, MAX_ATTEMPTS + 1):
        remove_if_exists(py_path)
        remove_if_exists(rs_path)

        ok, message = run_command(py_cmd, env)
        if not ok:
            return {
                "name": case.name,
                "entries": "-",
                "result": "ERROR",
                "details": [f"  python command failed: {message}"],
            }
        ok, message = run_command(rs_cmd, env)
        if not ok:
            return {
                "name": case.name,
                "entries": "-",
                "result": "ERROR",
                "details": [f"  rust command failed: {message}"],
            }

        missing = [str(p) for p in (py_path, rs_path) if not p.exists()]
        if missing:
            return {
                "name": case.name,
                "entries": "-",
                "result": "ERROR",
                "details": [f"  missing output ZIP: {', '.join(missing)}"],
            }

        result = compare_zips(py_path, rs_path)
        result["attempts"] = attempt
        if result["kind"] == "match":
            result["name"] = case.name
            result["result"] = "MATCH"
            return result
        if result["kind"] == "timestamp":
            last_timestamp_result = result
            # Try again in the hope that both commands share a wall-clock
            # second.  No need to sleep: the next pair starts immediately.
            continue

        result["name"] = case.name
        result["result"] = "DIFF"
        return result

    # Only timestamp differences remained after every attempt.
    last_timestamp_result["name"] = case.name
    last_timestamp_result["result"] = "MATCH(timestamp)"
    last_timestamp_result["details"] = [
        f"  timestamp-only difference persisted after {MAX_ATTEMPTS} attempts"
    ] + last_timestamp_result["details"]
    return last_timestamp_result


def find_empty_chat(backup: Path) -> str | None:
    db = backup / "telegram_backup.db"
    if not db.exists():
        return None
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        row = conn.execute(
            "SELECT id FROM chats WHERE id NOT IN (SELECT chat_id FROM messages) LIMIT 1"
        ).fetchone()
    finally:
        conn.close()
    return None if row is None else str(row[0])


def main() -> int:
    cases = [
        Case(
            "@alignnews",
            "tmp/align-data/backups",
            "@alignnews",
            ["--media", "photo,voice"],
        ),
        Case(
            "2002-align-photo-voice",
            "tmp/align-data/backups",
            "2002",
            ["--media", "photo,voice"],
        ),
        Case(
            "2002-align-no-players",
            "tmp/align-data/backups",
            "2002",
            ["--media", "photo,voice", "--no-players"],
        ),
        Case(
            "2002-align-date-range",
            "tmp/align-data/backups",
            "2002",
            ["--from", "2026-03-01", "--to", "2026-03-01T12:20:00"],
        ),
        Case(
            "2002-ta-data-photo-voice",
            "tmp/ta-data/backups",
            "2002",
            ["--media", "photo,voice"],
        ),
        Case(
            "2002-ta-data-no-players",
            "tmp/ta-data/backups",
            "2002",
            ["--no-players"],
        ),
    ]

    empty_chat = find_empty_chat(ROOT / "tmp" / "ta-data" / "backups")
    if empty_chat is None:
        skipped = True
        skip_note = (
            "no chat with zero messages in tmp/ta-data/backups/telegram_backup.db; "
            "case 7 skipped"
        )
    else:
        skipped = False
        skip_note = ""
        cases.append(
            Case(
                f"{empty_chat}-ta-data-empty",
                "tmp/ta-data/backups",
                empty_chat,
                [],
            )
        )

    results = []
    for index, case in enumerate(cases, start=1):
        print(f"[{index}/{len(cases)}] {case.name} ...", flush=True)
        results.append(run_case(case, index))

    # Table.
    name_width = max(len("case"), *(len(r["name"]) for r in results)) if results else 6
    print()
    print(f"{'case':<{name_width}}  {'entries':>7}  result")
    print(f"{'-' * name_width}  {'-' * 7}  {'-' * 6}")
    for r in results:
        print(f"{r['name']:<{name_width}}  {str(r['entries']):>7}  {r['result']}")

    real_diffs = [r for r in results if r["result"] not in ("MATCH", "MATCH(timestamp)")]
    for r in real_diffs:
        print()
        print(f"--- {r['name']}: {r['result']} ---")
        for line in r["details"]:
            print(line)

    timestamp_only = [r for r in results if r["result"] == "MATCH(timestamp)"]
    matches = len(results) - len(real_diffs)
    print()
    print(
        f"{matches}/{len(results)} cases match"
        f" ({len(timestamp_only)} needed timestamp tolerance)"
    )
    if skipped:
        print(skip_note)
    if real_diffs:
        print(f"{len(real_diffs)} case(s) have real content differences")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
