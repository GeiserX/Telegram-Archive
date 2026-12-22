# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare real offline CLI processes at every durable transfer boundary."""

import argparse
import difflib
import json
import os
import re
import shlex
import shutil
import sqlite3
import subprocess
import sys
from contextlib import closing
from datetime import UTC, datetime
from pathlib import Path
from tempfile import TemporaryDirectory

from .fixtures import CASES, DB, GROUP, SOURCE, check_reference, prepare_step, seed

ROOT = Path(__file__).resolve().parents[3]
PYTHON = [sys.executable, "-B", "-m", "telegram_archive"]
GENERATED = {
    "chats": ("created_at", "updated_at"),
    "users": ("created_at", "updated_at"),
    "messages": ("created_at",),
    "message_versions": ("captured_at",),
    "media": ("created_at", "download_date"),
    "sync_status": ("last_sync_date",),
}


def invoke(root: Path, command: list[str], args: tuple[str, ...]):
    env = {
        "HOME": str(root),
        "PATH": os.defpath,
        "PYTHONPATH": str(ROOT),
        "PYTHON_DOTENV_DISABLED": "1",
        "PYTHONNOUSERSITE": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
        "TZ": "UTC",
        "DATABASE_PATH": str(root / DB),
    }
    start = datetime.now(UTC)
    result = subprocess.run(
        [*command, "--data-dir", "data", *args], cwd=root, env=env, capture_output=True, timeout=180
    )
    return result, start, datetime.now(UTC)


def migrate(root: Path) -> Path:
    (root / DB.parent).mkdir(parents=True)
    result, _, _ = invoke(root, PYTHON, ("migrate",))
    if result.returncode:
        raise RuntimeError(
            f"Reference migration failed ({result.returncode}): {result.stderr.decode(errors='replace')}"
        )
    return root / DB


class Generated:
    """Bind import-only clocks to the step that wrote each cell, and chat refs to identities."""

    def __init__(self):
        self.refs = {}
        self.stamps = {}

    def normalize(self, table, row, step, start, end):
        identity = (row.get("account_id"), row.get("chat_id"), row.get("id"))
        if table == "chats":
            ref = row["ref"]
            if not isinstance(ref, str) or not re.fullmatch(r"[A-Za-z0-9_-]{21}[AQgw]", ref):
                raise ValueError(f"invalid generated chat ref {ref!r}")
            if self.refs.setdefault(identity, ref) != ref or len(set(self.refs.values())) != len(self.refs):
                raise ValueError(f"changed or reused chat ref for {identity}: {self.refs}")
            row["ref"] = identity
        for column in GENERATED.get(table, ()):
            value = row[column]
            key = (table, identity, column)
            if key not in self.stamps or self.stamps[key][0] != value:
                if not isinstance(value, str) or not re.fullmatch(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(?:\.\d{6})?", value):
                    raise ValueError(f"invalid generated timestamp {key}: {value!r}")
                when = datetime.fromisoformat(value).replace(tzinfo=UTC)
                # SQLite CURRENT_TIMESTAMP has only second precision.
                lower = start if "." in value else start.replace(microsecond=0)
                if not lower <= when <= end:
                    raise ValueError(f"timestamp outside command interval {key}: {value!r}")
                self.stamps[key] = value, step.name
            row[column] = ("generated", self.stamps[key][1])


def v10_progress(row, export):
    """Read a 10.x JSON import checkpoint as the 9.x row it stands for.

    10.x keeps its own checkpoint under ``import_progress_v10`` and names the
    fingerprint's hash ``sha256:`` instead of the file length. 9.x and 10.x do
    not read each other's progress (changelog.d/rust%2Fimport-resume.md:1,
    docs/operations/maintenance.md:65). The chats it records must still match.
    """
    if row["key"] == "import_progress":
        raise ValueError("candidate wrote the 9.x import checkpoint")
    if row["key"] != "import_progress_v10":
        return
    row["key"] = "import_progress"
    if row["value"]:
        size = len(export.read_bytes())
        row["value"] = row["value"].replace('"fingerprint": "sha256:', f'"fingerprint": "{size}:', 1)


def rows(path, generated, step, start, end, *, recount_overlap=False, export=None):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"expected regular database {path}")
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True)) as db:
        tables = db.execute("""
            SELECT name FROM pragma_table_list
            WHERE schema='main' AND type='table' AND name NOT GLOB 'sqlite_*'
        """)
        for (table,) in tables:
            escaped = table.replace('"', '""')
            cursor = db.execute(f'SELECT * FROM "{escaped}"')
            columns = [col[0] for col in cursor.description]
            yield f"{table} columns {columns!r}"
            for values in cursor:
                row = dict(zip(columns, values, strict=True))
                if generated:
                    generated.normalize(table, row, step, start, end)
                if export and table == "metadata":
                    v10_progress(row, export)
                if recount_overlap and table == "sync_status" and (row["account_id"], row["chat_id"]) == (1, GROUP):
                    # 9.14.2 adds the three overlapping messages twice. Preserve
                    # that exact reference expectation and independently require
                    # a correct candidate count. No candidate values are changed.
                    actual = db.execute(
                        "SELECT COUNT(*) FROM messages WHERE account_id=1 AND chat_id=?", (GROUP,)
                    ).fetchone()[0]
                    if (row["message_count"], actual) != (7, 4):
                        raise ValueError(f"unexpected reference overlap {row['message_count']} vs {actual}")
                    print(f"{step.name} known difference: Python counts 7 batch entries, Rust must count 4 rows")
                    row["message_count"] = actual
                yield f"{table} {row!r}"


def entries(root):
    for child in root.iterdir():
        yield child
        if not child.is_symlink() and child.is_dir():
            yield from entries(child)


def disk(root, databases, exports, step, start, end):
    exclude = {f"{path}{suffix}" for path in databases for suffix in ("", "-wal", "-shm")}
    for path in sorted(entries(root)):
        name = path.relative_to(root).as_posix()
        if path.is_symlink():
            yield f"link {name} -> {os.readlink(path)!r}"
        elif path.is_dir():
            yield f"directory {name}"
        elif not path.is_file():
            raise ValueError(f"unexpected file type at {name}")
        elif name not in exclude:
            data = path.read_bytes()
            if name in exports or (step.args[0] == "export" and name == step.args[-1]):
                if name not in exports:
                    stamp = json.loads(data)["export_date"]
                    if not isinstance(stamp, str) or not re.fullmatch(
                        r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{6})?\+00:00", stamp
                    ):
                        raise ValueError(f"invalid {name} export_date {stamp!r}")
                    if not start <= datetime.fromisoformat(stamp) <= end:
                        raise ValueError(f"{name} export_date outside command interval: {stamp!r}")
                    exports[name] = stamp.encode()
                # Replace only the initial header value. Keep ordering, whitespace and final newline.
                data, count = re.subn(
                    rb'^(\{\s*"export_date"\s*:\s*")' + re.escape(exports[name]) + rb'"',
                    rb'\1<generated>"',
                    data,
                    count=1,
                )
                if not count:
                    raise ValueError(f"{name} export_date header missing or changed after publication")
            if name in ("archive.json", "filtered.json", "chat.json"):
                yield f"file {name}"
                for line in data.splitlines(keepends=True):
                    yield f"{name} {line!r}"
            else:
                yield f"file {name} {data!r}"


def snapshot(root, case, step, result, start, end, generated, exports, *, recount_overlap=False, v10=False):
    databases = (DB, SOURCE) if case == "merge" else (DB,)
    state = [f"exit {result.returncode}"]
    for path in databases:
        state.extend(
            f"{path} {line}"
            for line in sorted(
                rows(
                    root / path,
                    generated,
                    step,
                    start,
                    end,
                    recount_overlap=recount_overlap,
                    export=root / "desktop/result.json" if v10 else None,
                )
            )
        )
    state.extend(disk(root, databases, exports, step, start, end))
    return state


# 10.x does not mark a refused chat as started, so rerunning a finished import
# stays refused until --merge (changelog.d/rust%2Fimport-resume.md:1,
# docs/operations/maintenance.md:65). 9.14.2 records the refused chat in its
# checkpoint, resumes it on the next run and succeeds on the third rerun.
REFUSALS = ("refuse", "retry-first", "retry-second")
REFUSED = (b"chat 101 already has 1 message.", b"--merge")
MARKER = re.compile(r"(metadata \{'key': 'import_progress', 'value': )'.+'\}$")


def refused(load: list[str], python: list[str], step) -> list[str]:
    """State the 9.x reference as 10.x must leave it after a refusal.

    At the first refusal 9.x changes only its checkpoint, so that row is the
    only one restated and everything else is still compared. After it, 9.x
    imports on the strength of that checkpoint, so 10.x must still exit 1 and
    leave the archive exactly as the 9.x load left it.
    """
    if step.name == "refuse":
        return [MARKER.sub(r"\1''}", line) for line in python]
    return ["exit 1", *load[1:]]


def compare(base: Path, blank: Path, case: str, candidate: list[str]) -> int:
    template = base / "seed"
    seed(template, blank, case)
    sides = []
    for label, command in (("python", PYTHON), ("candidate", candidate)):
        root = base / label
        shutil.copytree(template, root, symlinks=True)
        sides.append((root, command, Generated() if case in ("import", "resume", "html") else None, {}))
    failures = 0
    load = None
    for step in CASES[case]:
        print(f"{case}/{step.name}  {shlex.join(step.args)}", flush=True)
        refusal = candidate != PYTHON and case == "import" and step.name in REFUSALS
        states = []
        for root, command, generated, exports in sides:
            prepare_step(root, step)
            result, start, end = invoke(root, command, step.args)
            status = 1 if refusal and root.name == "candidate" else step.status
            if result.returncode != status:
                print(f"{root.name} returned {result.returncode}, expected {status}")
                print((result.stdout + result.stderr).decode(errors="replace"))
                failures += 1
            if refusal and root.name == "candidate" and not all(part in result.stderr for part in REFUSED):
                print(f"candidate did not refuse with --merge: {result.stderr.decode(errors='replace')!r}")
                failures += 1
            if root.name == "python" and result.returncode == step.status:
                check_reference(root, step)
            overlap = candidate != PYTHON and step.name in ("html-merge", "html-json-first")
            if overlap and root.name == "candidate":
                check_reference(root, step, stored_count=True)
            states.append(
                snapshot(
                    root,
                    case,
                    step,
                    result,
                    start,
                    end,
                    generated,
                    exports,
                    recount_overlap=overlap and root.name == "python",
                    v10=candidate != PYTHON and root.name == "candidate",
                )
            )
        if step.name == "load":
            load = states[0]
        if refusal:
            print(f"{step.name} known difference: 9.x resumes a refused chat, 10.x refuses until --merge")
            states[0] = refused(load, states[0], step)
        if states[0] != states[1]:
            print(*difflib.unified_diff(*states, "python", "candidate", n=0, lineterm=""), sep="\n")
            failures += 1
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, required=True, help="trusted local Rust telegram-archive executable")
    parser.add_argument("--case", choices=CASES, action="append", help="repeat to select cases (default all)")
    args = parser.parse_args()
    binary = str(args.candidate.resolve(strict=True))
    failures = 0
    with TemporaryDirectory(prefix="transfer-") as tmp:
        root = Path(tmp).resolve()
        blank = migrate(root / "blank")
        for case in args.case or CASES:
            with TemporaryDirectory(dir=root) as base:
                try:
                    failed = compare(Path(base), blank, case, [binary])
                except (OSError, sqlite3.Error, ValueError, KeyError, subprocess.TimeoutExpired) as error:
                    print(f"{case} failed: {error}")
                    failed = 1
                if failed:
                    print(
                        "Reproduce:",
                        shlex.join(
                            [sys.executable, "-m", "rust.parity.transfer", "--candidate", binary, "--case", case]
                        ),
                    )
                    failures += 1
    print(f"{failures} case(s) failed")
    return int(failures != 0)


if __name__ == "__main__":
    sys.exit(main())
