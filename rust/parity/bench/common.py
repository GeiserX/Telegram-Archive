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


def _vmhwm(pid):
    """Read a live Linux child's post-exec peak RSS (bytes) from /proc."""
    if sys.platform != "linux":
        return None
    try:
        with open(f"/proc/{pid}/status", encoding="ascii", errors="replace") as status:
            for line in status:
                if line.startswith("VmHWM:"):
                    return int(line.split()[1]) * 1024
    except OSError, ValueError, IndexError:
        return None
    return None


def reap(child, timeout, *, stop=False):
    # On Linux, wait4 ru_maxrss includes the parent's pre-exec RSS when Popen
    # forks. /proc/<pid>/status VmHWM tracks only the child's post-exec mm;
    # read it before stopping and while waiting, falling back to wait4 only
    # if the child exited before /proc could be sampled (or on macOS, where
    # posix_spawn isolates ru_maxrss from the parent).
    peak = _vmhwm(child.pid) or 0
    if stop:
        os.kill(child.pid, signal.SIGTERM)
    deadline = time.monotonic() + timeout
    while True:
        hwm = _vmhwm(child.pid)
        if hwm:
            peak = max(peak, hwm)
        pid, status, usage = os.wait4(child.pid, os.WNOHANG)
        if pid:
            child.returncode = os.waitstatus_to_exitcode(status)
            if child.returncode != 0 and not (stop and child.returncode == -signal.SIGTERM):
                raise RuntimeError(f"child exited with status {child.returncode}")
            if peak:
                return peak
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
