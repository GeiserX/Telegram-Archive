# SPDX-License-Identifier: GPL-3.0-or-later
"""Shared process isolation, child-specific resource accounting and statistics."""

import math
import os
import signal
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parents[3]


def environment(home):
    # No inherited archive paths, service settings, proxies, dotenv or optional ffmpeg.
    return {
        "HOME": str(home),
        "TMPDIR": str(home),
        "PATH": "",
        "TZ": "UTC",
        "PYTHONPATH": str(ROOT),
        "PYTHON_DOTENV_DISABLED": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONHASHSEED": "0",
    }


def stats(samples):
    ordered = sorted(samples)
    return {"n": len(samples), "median": median(ordered), "p95": ordered[math.ceil(0.95 * len(ordered)) - 1]}


def reap(child, timeout, *, stop=False):
    # Popen.wait/terminate can reap the child and discard its rusage. wait4 gives
    # the peak for this PID even when the preceding trial or generator was larger.
    if stop:
        os.kill(child.pid, signal.SIGTERM)
    deadline = time.monotonic() + timeout
    while True:
        pid, status, usage = os.wait4(child.pid, os.WNOHANG)
        if pid:
            child.returncode = os.waitstatus_to_exitcode(status)
            if child.returncode != 0 and not (stop and child.returncode == -signal.SIGTERM):
                raise RuntimeError(f"child exited with status {child.returncode}")
            return usage.ru_maxrss if sys.platform == "darwin" else usage.ru_maxrss * 1024
        if time.monotonic() >= deadline:
            raise TimeoutError(f"child did not exit in {timeout}s")
        time.sleep(0.001)


@contextmanager
def launch(command, home, env, stdout=subprocess.DEVNULL):
    with (home / "stderr.log").open("wb") as log:
        start = time.perf_counter()
        child = subprocess.Popen(command, cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=stdout, stderr=log)
        try:
            yield child, start
        except Exception:
            print((home / "stderr.log").read_text(errors="replace")[-2000:], file=sys.stderr)
            raise
        finally:
            if child.returncode is None:
                child.kill()
                child.wait()
