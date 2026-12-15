# SPDX-License-Identifier: GPL-3.0-or-later
"""Benchmark the Python and Rust viewers or offline backup replay. Emit JSON on stdout."""

import argparse
import hashlib
import json
import os
import shutil
import sys
from collections import defaultdict
from importlib.metadata import version
from pathlib import Path
from tempfile import TemporaryDirectory

from . import replay, viewer
from .common import stats


def arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--binary", type=Path, help="trusted local viewer or offline replay executable")
    mode.add_argument("--python-only", action="store_true", help="exercise the Python control without a candidate")
    parser.add_argument("--replay", action="store_true", help="run offline backup checkpoints instead of HTTP reads")
    parser.add_argument("--trials", type=int, default=3, help="fresh trials per implementation (minimum 3)")
    parser.add_argument("--rounds", type=int, help="measured requests per viewer route per trial (default 50)")
    args = parser.parse_args(argv)
    if args.trials < 3:
        parser.error("--trials must be at least 3")
    if args.rounds is not None and (args.replay or args.rounds < 1):
        parser.error("--rounds must be positive and is only valid for the viewer")
    if not args.replay and args.rounds is None:
        args.rounds = 50
    if args.binary:
        args.binary = args.binary.resolve()
        if not args.binary.is_file() or not os.access(args.binary, os.X_OK):
            parser.error("--binary must name an executable file")
    return args


def run(args, root):
    if shutil.disk_usage(root).free < 11 * 1024**3:
        raise RuntimeError("need 11 GiB free to preserve a 10 GiB reserve")
    commands = {"python": None}
    report = {
        "mode": "replay" if args.replay else "viewer",
        "python": sys.version.split()[0],
        "platform": sys.platform,
        "trials_per_engine": args.trials,
        "trials": [],
    }
    if args.binary:
        commands["rust"] = args.binary
        with args.binary.open("rb") as stream:
            report["binary_sha256"] = hashlib.file_digest(stream, "sha256").hexdigest()
    if args.replay:
        backup, steps, report["fixture"] = replay.prepare()
        report["dependencies"] = {"telethon": version("telethon"), "sqlalchemy": version("sqlalchemy")}
    else:
        archive, routes, report["fixture"] = viewer.prepare(root)
        report["rounds"] = args.rounds
        report["dependencies"] = {key: version(key) for key in ("fastapi", "uvicorn", "sqlalchemy", "pillow")}
    expected = {}
    pooled = {engine: defaultdict(list) for engine in commands}
    metrics = {engine: defaultdict(list) for engine in commands}
    for index in range(1, args.trials + 1):
        for engine, binary in commands.items():
            print(f"{engine} trial {index}/{args.trials}", file=sys.stderr)
            with TemporaryDirectory(dir=root) as tmp:
                home = Path(tmp)
                if args.replay:
                    values, samples = replay.trial(binary, home, backup, steps, expected)
                else:
                    values, samples = viewer.trial(binary, home, archive, routes, args.rounds, expected)
            for key, value in values.items():
                metrics[engine][key].append(value)
            for name, times in samples.items():
                pooled[engine][name].extend(times)
            report["trials"].append(
                {
                    "engine": engine,
                    "trial": index,
                    **values,
                    "latency_ms": {key: stats(times) for key, times in samples.items()},
                }
            )
    report["summary"] = {
        engine: {
            **{key: stats(times) for key, times in metrics[engine].items()},
            "latency_ms": {key: stats(times) for key, times in pooled[engine].items()},
        }
        for engine in commands
    }
    return report


def main():
    args = arguments(sys.argv[1:])
    if sys.version_info[:2] != (3, 14) or sys.platform not in ("darwin", "linux"):
        sys.exit("use Python 3.14 on Linux or macOS")
    with TemporaryDirectory(prefix="archive-bench-") as tmp:
        report = run(args, Path(tmp).resolve())
    print(json.dumps(report, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
