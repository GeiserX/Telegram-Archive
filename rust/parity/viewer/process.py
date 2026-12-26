# SPDX-License-Identifier: GPL-3.0-or-later
"""Start a viewer for the upgrade comparison and wait until it listens."""

import socket
import sys
import time

PYTHON = [sys.executable, "-m", "rust.parity.viewer.reference"]
HOST = "127.0.0.1"


def environment(home):
    return {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home),
        "TZ": "UTC",
        "PYTHON_DOTENV_DISABLED": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
    }


def ready(child, port):
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        if child.poll() is not None:
            raise RuntimeError(f"viewer exited during startup ({child.returncode})")
        try:
            with socket.create_connection((HOST, port), timeout=0.3):
                return
        except OSError:
            time.sleep(0.05)
    raise TimeoutError("viewer did not bind loopback")
