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


GNU_TIME = "/usr/bin/time"


def _child_pids(pid):
    try:
        text = Path(f"/proc/{pid}/task/{pid}/children").read_text(encoding="ascii")
    except OSError:
        return []
    pids = []
    for token in text.split():
        try:
            pids.append(int(token))
        except ValueError:
            continue
    return pids


def _signal_children(pid, sig):
    for child_pid in _child_pids(pid):
        try:
            os.kill(child_pid, sig)
        except ProcessLookupError:
            pass


def reap(child, timeout, *, stop=False):
    # On Linux, os.wait4 ru_maxrss inherits the driver's pre-exec RSS across
    # fork. launch() wraps the target in a tiny reaper (GNU /usr/bin/time) so
    # wait4 runs on the grandchild from a ~2 MiB baseline. On macOS, Popen uses
    # posix_spawn, so os.wait4 already isolates the child's ru_maxrss.
    deadline = time.monotonic() + timeout
    if sys.platform == "linux":
        rss_path = getattr(child, "_rss_path", None)
        if rss_path is None:
            raise RuntimeError("Linux reap requires a child started through launch()")
        if stop:
            while child.poll() is None and not _child_pids(child.pid) and time.monotonic() < deadline:
                time.sleep(0.001)
            _signal_children(child.pid, signal.SIGTERM)
        remaining = max(0.0, deadline - time.monotonic())
        try:
            child.wait(timeout=remaining)
        except subprocess.TimeoutExpired as error:
            raise TimeoutError(f"child did not exit in {timeout}s") from error
        ok = child.returncode == 0 or (stop and child.returncode in (-signal.SIGTERM, 128 + signal.SIGTERM))
        if not ok:
            raise RuntimeError(f"child exited with status {child.returncode}")
        lines = rss_path.read_text(encoding="ascii", errors="replace").strip().splitlines()
        if not lines:
            raise RuntimeError("reaper did not record peak RSS")
        return int(lines[-1].strip()) * 1024
    if stop:
        os.kill(child.pid, signal.SIGTERM)
    while True:
        pid, status, usage = os.wait4(child.pid, os.WNOHANG)
        if pid:
            child.returncode = os.waitstatus_to_exitcode(status)
            if child.returncode != 0 and not (stop and child.returncode == -signal.SIGTERM):
                raise RuntimeError(f"child exited with status {child.returncode}")
            return usage.ru_maxrss
        if time.monotonic() >= deadline:
            raise TimeoutError(f"child did not exit in {timeout}s")
        time.sleep(0.001)


@contextmanager
def launch(command, home, env, stdout=subprocess.DEVNULL):
    rss_path = None
    argv = command
    if sys.platform == "linux":
        if not os.path.isfile(GNU_TIME):
            raise RuntimeError("GNU /usr/bin/time is required on Linux for isolated RSS accounting")
        rss_path = home / f".reaper-rss-{os.getpid()}-{time.monotonic_ns()}"
        argv = [GNU_TIME, "-o", str(rss_path), "-f", "%M", "--", *command]
    with (home / "stderr.log").open("wb") as log:
        start = time.perf_counter()
        child = subprocess.Popen(argv, cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=stdout, stderr=log)
        child._rss_path = rss_path
        try:
            yield child, start
        except Exception:
            print((home / "stderr.log").read_text(errors="replace")[-2000:], file=sys.stderr)
            raise
        finally:
            if child.returncode is None:
                if rss_path is not None:
                    _signal_children(child.pid, signal.SIGKILL)
                child.kill()
                child.wait()
            if rss_path is not None:
                rss_path.unlink(missing_ok=True)
