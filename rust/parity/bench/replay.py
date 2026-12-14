# SPDX-License-Identifier: GPL-3.0-or-later
"""Optional checkpoint benchmark using the sibling offline backup parity suite."""

import hashlib
import json
import sys
import time

from .common import environment, launch, reap


def prepare():
    try:
        from rust.parity.backup import __main__ as backup
    except ModuleNotFoundError as error:
        raise RuntimeError("--replay requires rust/parity/backup from the parity harness") from error

    raw = backup.DEFAULT_FIXTURE.read_bytes()
    fixture = json.loads(raw)
    if fixture["version"] != 1 or not fixture["steps"]:
        raise ValueError("expected a nonempty version 1 replay")
    steps = [step["name"] for step in fixture["steps"]]
    if len(set(steps)) != len(steps):
        raise ValueError("duplicate checkpoint names")
    return backup, steps, {"fixture_sha256": hashlib.sha256(raw).hexdigest(), "steps": steps}


def trial(binary, home, backup, steps, expected):
    root = home / "archive"
    root.mkdir()
    refs = {}
    samples = {}
    peak = 0
    command = [binary] if binary else [sys.executable, str(backup.DEFAULT_FIXTURE.parents[1] / "reference.py")]
    for index, name in enumerate(steps):
        args = [*command, "--fixture", str(backup.DEFAULT_FIXTURE), "--step", str(index), "--root", str(root)]
        with (home / "trace.json").open("w+b") as trace:
            with launch(args, home, environment(root), trace) as (child, start):
                rss = reap(child, 120)
                samples[name] = [(time.perf_counter() - start) * 1000]
            peak = max(peak, rss)
            trace.seek(0)
            traffic = json.load(trace)
        if not isinstance(traffic, list):
            raise ValueError("expected a JSON array of replay requests")
        state = backup.snapshot(root, traffic, refs)
        if state != expected.setdefault(name, state):
            raise ValueError(f"replay differs at {name}")
    elapsed_ms = sum(sample[0] for sample in samples.values())
    return {"replay_ms": elapsed_ms, "steps_per_s": 1000 * len(steps) / elapsed_ms, "peak_rss_bytes": peak}, samples
