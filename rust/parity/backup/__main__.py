# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare independent offline backup runs at each restart boundary."""

import argparse
import difflib
import hashlib
import json
import os
import re
import sqlite3
import subprocess
import sys
from contextlib import closing, contextmanager, nullcontext
from datetime import datetime
from pathlib import Path
from tempfile import TemporaryDirectory

from ..upgrade.interrupt import V10_COLUMNS
from . import postgres

REFERENCE = [sys.executable, "-B", "-m", "rust.parity.backup.reference"]
DEFAULT_FIXTURE = Path(__file__).with_name("fixtures") / "history.json"
DATABASE = "archive.sqlite"
REF = re.compile(r"[A-Za-z0-9_-]{22}")


def encode(value):
    # Compare serialized values so e.g. integer 1 cannot equal true or 1.0.
    return json.dumps(value, ensure_ascii=False, sort_keys=True, allow_nan=False)


def cell(column, value, root):
    if isinstance(value, datetime):
        return {"timestamp": value.isoformat(timespec="microseconds")}
    if isinstance(value, (bytes, memoryview)):
        return {"blob": value.hex()}
    if column == "file_path" and isinstance(value, str) and value.startswith(f"{root}/"):
        return {"under_root": value.removeprefix(f"{root}/")}
    return value


@contextmanager
def sqlite_tables(root):
    database = root / DATABASE
    if database.is_symlink() or not database.is_file():
        raise ValueError(f"expected regular {DATABASE}")
    with closing(sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True)) as db:
        # Exclude virtual FTS tables and their implementation-specific shadow pages.
        tables = db.execute("""
            SELECT name FROM pragma_table_list
            WHERE schema='main' AND type='table' AND name NOT GLOB 'sqlite_*'
        """)

        def read():
            for (table,) in tables:
                quoted = table.replace('"', '""')
                yield table, db.execute(f'SELECT * FROM "{quoted}"')

        yield read()


def bind(refs, identity, token, name):
    """Bind a generated reference once per archive, across all restarts."""
    if not isinstance(token, str) or not REF.fullmatch(token):
        raise ValueError(f"malformed {name}")
    if refs.setdefault(identity, token) != token or len(set(refs.values())) != len(refs):
        raise ValueError(f"changed or reused {name}")


def rows(root, refs, socket=None, *, rust=False):
    """The archive's rows. A column v10 adds to a 9.x table (V10_COLUMNS) is
    left out, once its value is a bound reference. Only a row 9.x wrote since
    v10 last ran may hold NULL there, so NULL fails after a Rust step."""
    with postgres.tables(socket, root.name) if socket else sqlite_tables(root) as tables:
        for table, cursor in tables:
            columns = [field[0] for field in cursor.description]
            v10 = {column for name, column in V10_COLUMNS if name == table} & set(columns)
            yield encode(["columns", table, sorted(set(columns) - v10)])
            for row in cursor:
                record = {key: cell(key, value, root) for key, value in zip(columns, row, strict=True)}
                if table == "chats":
                    identity = record["account_id"], record["id"]
                    bind(refs, identity, record["ref"], "chats.ref")
                    record["ref"] = identity
                for column in sorted(v10):
                    token = record.pop(column)
                    if token is not None or rust:
                        bind(refs, (table, record["account_id"], record["id"]), token, f"{table}.{column}")
                yield encode(["row", table, record])


def entries(root):
    # Path.rglob suppresses scan errors, which could hide a candidate file.
    for child in root.iterdir():
        yield child
        if not child.is_symlink() and child.is_dir():
            yield from entries(child)


def disk(root, socket=None):
    for path in entries(root):
        name = path.relative_to(root).as_posix()
        if path.is_symlink():
            yield encode(["symlink", name, os.readlink(path)])
        elif path.is_dir():
            yield encode(["directory", name])
        elif not path.is_file():
            raise ValueError(f"unexpected file type at {name}")
        elif socket or name not in {DATABASE, DATABASE + "-wal", DATABASE + "-shm"}:
            with path.open("rb") as stream:
                yield encode(["sha256", name, hashlib.file_digest(stream, "sha256").hexdigest()])


def snapshot(root, trace, refs, socket=None, *, rust=False):
    return (
        sorted(rows(root, refs, socket, rust=rust))
        + sorted(disk(root, socket))
        + [encode(["traffic", request]) for request in trace]
    )


def run(command, fixture, index, root, refs, socket=None):
    env = {"HOME": str(root), "PATH": os.defpath, "TZ": "UTC", "PYTHON_DOTENV_DISABLED": "1"}
    if command == REFERENCE and "PYTHONPATH" in os.environ:
        env["PYTHONPATH"] = os.environ["PYTHONPATH"]
    extra = ["--pg-socket", str(socket)] if socket else []
    result = subprocess.run(
        [*command, "--fixture", str(fixture), "--step", str(index), "--root", str(root), *extra],
        env=env,
        stdout=subprocess.PIPE,
        check=True,
        timeout=120,
    )
    trace = json.loads(result.stdout)
    if not isinstance(trace, list):
        raise ValueError("expected a JSON request array on stdout")
    return snapshot(root, trace, refs, socket, rust=command != REFERENCE)


def compare(fixture, candidate, backend="sqlite", *, first=None):
    data = json.loads(fixture.read_bytes())
    if data["version"] != 1 or not data["steps"]:
        raise ValueError("expected a nonempty version 1 replay")
    writers = (candidate,)
    if first is not None:
        if first not in {"python", "rust"} or len(data["steps"]) < 2 or candidate == REFERENCE:
            raise ValueError("a handoff needs a candidate, a starting engine and at least two checkpoints")
        writers = (candidate, REFERENCE) if first == "rust" else (REFERENCE, candidate)
    failures = 0
    pg = backend == "postgres"
    with (
        TemporaryDirectory(dir="/tmp" if pg else None) as tmp,
        postgres.cluster(Path(tmp).resolve()) if pg else nullcontext() as socket,
    ):
        left, right = (Path(tmp).resolve() / name for name in ("reference", "candidate"))
        left.mkdir()
        right.mkdir()
        left_refs, right_refs = {}, {}
        for index, step in enumerate(data["steps"]):
            label = f"{backend}/{fixture.name}/{step['name']}"
            # The Python archive never switches. Both writers take turns on
            # the other archive, including its files and generated chat refs.
            command = writers[index % len(writers)]
            if first:
                label += "/python" if command == REFERENCE else "/rust"
            print(f"Running {label}", flush=True)
            expected = run(REFERENCE, fixture, index, left, left_refs, socket)
            actual = run(command, fixture, index, right, right_refs, socket)
            if expected != actual:
                failures += 1
                print(*difflib.unified_diff(expected, actual, "python", label, n=1, lineterm=""), sep="\n")
    run_type = f"Handoff starting with {first}" if first else "Partial"
    print(f"{run_type} {backend} replay, {len(data['steps'])} checkpoints, {failures} different, 0 skipped")
    return int(bool(failures))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=["sqlite", "postgres", "both"], default="sqlite")
    fixtures = parser.add_mutually_exclusive_group()
    fixtures.add_argument("--fixture", type=Path, default=DEFAULT_FIXTURE)
    fixtures.add_argument("--all", action="store_true", help="run every bundled fixture")
    parser.add_argument("--candidate", type=Path, help="offline executable (default runs Python twice)")
    parser.add_argument("--handoff", action="store_true", help="also alternate writers in both orders after each step")
    args = parser.parse_args()
    if args.handoff and not args.candidate:
        parser.error("--handoff requires --candidate")
    candidate = [str(args.candidate.resolve())] if args.candidate else REFERENCE
    paths = [args.fixture]
    if args.all:
        # glob suppresses directory scan errors. Never pass a comparison with zero replays.
        paths = sorted(path for path in DEFAULT_FIXTURE.parent.iterdir() if path.match("*.json"))
        if not paths:
            parser.error("no bundled replay fixtures found")
    backends = ["sqlite", "postgres"] if args.backend == "both" else [args.backend]
    if args.candidate:
        for path in paths:
            if "dialog" in json.loads(path.read_bytes()):
                for backend in backends:
                    print(f"Checking Python controls for {backend}/{path.name}", flush=True)
                    if compare(path.resolve(), REFERENCE, backend):
                        return 1
    failures = sum(compare(path.resolve(), candidate, backend) for backend in backends for path in paths)
    if args.handoff:
        failures += sum(
            compare(path.resolve(), candidate, backend, first=first)
            for backend in backends
            for path in paths
            for first in ("rust", "python")
        )
    return int(bool(failures))


if __name__ == "__main__":
    sys.exit(main())
