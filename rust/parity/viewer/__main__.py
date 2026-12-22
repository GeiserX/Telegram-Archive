# SPDX-License-Identifier: GPL-3.0-or-later
"""Run from repository root with python -m rust.parity.viewer."""

import argparse
import base64
import json
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, closing
from pathlib import Path

from . import postgres
from .provider import provider
from .scenarios import ASSETS, CALLBACK, DOCS, EPOCH, full_scenarios, scenarios
from .v10_shapes import expect_v10_added, expected_response, listed_accounts
from .wire import Peer, compare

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


def prepare(root, full, create):
    command = [sys.executable, "-m", "rust.parity.viewer.fixtures"]
    names = ["empty", "archive"]
    if full:
        command.append("--legacy")
        names.append("legacy")
    if create:
        command.append("--postgresql")
        for name in names:
            create(name)
    subprocess.run(
        command,
        env=environment(root) | {"BACKUP_PATH": str(root)},
        check=True,
        timeout=240,
    )
    for name in names:
        if create:
            if not (root / name).is_dir():
                raise ValueError(f"missing fixture {name}")
            continue
        counts = (0, 0, 0) if name == "empty" else (3, 6, 3)
        path = root / name / "archive.db"
        if not path.is_file():
            raise ValueError(f"missing fixture {name}")
        with closing(sqlite3.connect(path)) as db:
            actual = db.execute(
                "SELECT (SELECT count(*) FROM chats), (SELECT count(*) FROM messages), (SELECT count(*) FROM media)"
            ).fetchone()
            if actual != counts:
                raise ValueError(f"invalid fixture {name}: expected {counts}, got {actual}")


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


def start(stack, command, home, source, password, key, callback, overrides):
    home.mkdir()
    archive = shutil.copytree(source, home / "data")
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    env = environment(home) | {
        "BACKUP_PATH": str(archive),
        "DATABASE_PATH": str(archive / "archive.db"),
        "SESSION_DIR": str(home / "sessions"),
        "VIEWER_HOST": HOST,
        "VIEWER_PORT": str(port),
        "VIEWER_USERNAME": "sample-admin",
        "VIEWER_PASSWORD": password,
        "VIEWER_TIMEZONE": "UTC",
        "PARITY_EPOCH": str(EPOCH),
        "INTERNAL_PUSH_SECRET": key.hex(),
        "TRANSCRIPTION_ENABLED": str(callback).lower(),
        "PUSH_NOTIFICATIONS": "off",
        "MEDIA_OPEN_CMD": "test -f %PATH%",
        "MEDIA_OPEN_PATH_CMD": "test -d %DIR%",
    }
    env.update(overrides)
    if callback:
        env["TRANSCRIPTION_WEBHOOK_SECRET"] = "whsec_" + base64.b64encode(key).decode()
    log = stack.enter_context((home / "server.log").open("wb"))
    child = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
    stack.callback(stop, child)
    return child, port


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


def inventory(routes, suite, callback):
    discovered = {(method, path) for _, method, path in routes}
    if len(discovered) != len(routes):
        raise ValueError("duplicate reference operation")
    expected = {case.operation for scenario in suite for case in scenario.steps if not case.extra}
    if not callback:
        expected.remove(("POST", CALLBACK))
    if discovered != expected:
        raise ValueError(f"uncovered {sorted(discovered - expected)}, absent {sorted(expected - discovered)}")
    for kind, method, path in routes:
        wanted = (
            "framework"
            if path in DOCS
            else "mount"
            if path == "/static/{path}"
            else "socket"
            if method == "WS"
            else "application"
        )
        if kind != wanted:
            raise ValueError(f"unexpected {kind} for {method} {path}")
    return discovered


def push_environment():
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ec

    key = ec.generate_private_key(ec.SECP256R1())
    public = key.public_key().public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)
    return {
        "PUSH_NOTIFICATIONS": "full",
        "VAPID_PRIVATE_KEY": key.private_bytes(
            serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()
        ).decode(),
        "VAPID_PUBLIC_KEY": base64.urlsafe_b64encode(public).rstrip(b"=").decode(),
    }


def exercise(root, scenario, suite, candidate, password, key, seen, passed, verbose, create):
    with ExitStack() as stack:
        pair = []
        overrides = push_environment() if scenario.name == "push" else {}
        work = root / "runs" / scenario.fixture / scenario.name
        work.mkdir(parents=True)
        mock = None
        if scenario.name == "oidc":
            mock, overrides = stack.enter_context(provider(work, secrets.token_hex(32)))
        for side, command in [("reference", PYTHON), ("candidate", candidate)]:
            home = work / side
            if create:
                name = f"{scenario.fixture}_{scenario.name}_{side}"
                overrides["DATABASE_URL"] = create(name, scenario.fixture)
            pair.append(
                start(stack, command, home, root / scenario.fixture, password, key, scenario.callback, overrides)
            )
        peers = []
        for child, port in pair:
            ready(child, port)
            peer = Peer(f"http://{HOST}:{port}", key, mock)
            stack.callback(peer.close)
            peers.append(peer)
        routes = json.loads((work / "reference/routes.json").read_text())
        operations = inventory(routes, suite, scenario.callback)
        if verbose and scenario.callback not in seen:
            for kind, method, path in routes:
                print(f"callback={scenario.callback} {kind} {method} {path}")
        seen[scenario.callback] = operations

        check(peers, scenario.steps, passed, expected_response if candidate != PYTHON else None)


def check(peers, steps, passed, transform=None):
    """Run every case and report every difference, not just the first."""
    differences = []
    accounts = set()
    for case in steps:
        try:
            left = peers[0].step(case)
            right = peers[1].step(case)
            if case.operation == ("GET", "/api/accounts"):
                accounts = listed_accounts(left)
            if transform is not None:
                left = transform(case.method, case.url, left)
                if case.method == "GET":
                    left = expect_v10_added(case.url, left, right, accounts)
            compare(left, right)
        except Exception as error:
            differences.append(f"{case.method} {case.url} ({case.status}) {error}")
            continue
        passed.append(case)
    if differences:
        raise CaseFailures(differences)


class CaseFailures(AssertionError):
    """The cases of one scenario that differ, in order."""

    def __init__(self, differences):
        super().__init__(f"{len(differences)} cases differ")
        self.differences = differences


# Required fixture/scenario pairs are independent of the runnable suite.
# Never infer the release matrix from whichever fixtures could be built.
REQUIRED = {
    "empty/public",
    "archive/browse",
    "archive/administration",
    "archive/restricted",
    "archive/transcription",
    "archive/realtime",
    "legacy/browse",
    "archive/denials",
    "archive/missing",
    "archive/invalid",
    "archive/push",
    "archive/oidc",
}


def gaps(seen, passed, self_check, completed=()):
    missing = []
    if self_check:
        missing.append("external Rust candidate")
    if set(seen) != {True, False}:
        missing.append("callback discovery in both modes")
    good = {case.operation for case in passed if not case.extra and (case.status == 101 or 200 <= case.status < 400)}
    for method, path in sorted(set().union(*seen.values()) - good):
        missing.append(f"success {method} {path}")
    for backend in ("sqlite", "postgresql"):
        absent = sorted(item for item in REQUIRED if f"{backend}/{item}" not in completed)
        if absent:
            missing.append(f"{backend} [{', '.join(absent)}]")
    for label, statuses, relevant in [
        ("denial", {401, 403}, lambda method, path: path.startswith("/api/admin/")),
        ("missing record", {404}, lambda method, path: "{chat_ref}" in path),
        ("invalid input", {400, 422}, lambda method, path: method == "PUT"),
    ]:
        covered = {case.operation for case in passed if not case.extra and case.status in statuses}
        absent = [op for op in set().union(*seen.values()) - covered if relevant(*op)]
        if absent:
            missing.append(f"{label} ({len(absent)} operations)")
    return missing


def run(root, candidate, full, verbose):
    static = Path("telegram_archive/web/static")
    assets = {
        str(path.relative_to(static)) for path in static.rglob("*") if path.is_file() and not path.name.startswith(".")
    }
    if assets != set(ASSETS):
        raise ValueError(f"static inventory changed: {sorted(assets ^ set(ASSETS))}")
    password = secrets.token_hex(16)
    key = secrets.token_bytes(32)
    suite = list(full_scenarios(password) if full else scenarios(password))
    passed = []
    seen = {}
    completed = set()
    failures = 0
    backends = ("sqlite", "postgresql") if full else ("sqlite",)
    total = len(backends) * sum(len(item.steps) for item in suite)
    for backend in backends:
        directory = root / backend
        directory.mkdir()
        with ExitStack() as stack:
            create = stack.enter_context(postgres.cluster(root, environment(root))) if backend == "postgresql" else None
            prepare(directory, full, create)
            for item in suite:
                before = len(passed)
                failed = 0
                label = f"{backend}/{item.fixture}/{item.name}"
                try:
                    exercise(directory, item, suite, candidate or PYTHON, password, key, seen, passed, verbose, create)
                    completed.add(label)
                except CaseFailures as error:
                    failed = len(error.differences)
                    failures += failed
                    for difference in error.differences:
                        print(f"FAIL {label} {difference}", flush=True)
                except Exception as error:
                    failed = 1
                    failures += 1
                    print(f"FAIL {label} {error}", flush=True)
                count = len(passed) - before
                print(f"{label} passed={count} failed={failed} skipped={len(item.steps) - count - failed}", flush=True)
    missing = gaps(seen, passed, candidate is None, completed)
    print(
        f"passed={len(passed)}/{total} failures={failures} routes(off/on)={len(seen.get(False, ()))}/{len(seen.get(True, ()))}"
    )
    print("Outstanding: " + ", ".join(missing))
    if failures or len(passed) != total or (full and missing):
        return 1
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-check", action="store_true", help="compare two independent Python processes")
    mode.add_argument("--binary", type=Path, help="local Rust viewer executable")
    parser.add_argument("--full", action="store_true", help="fail on incomplete parity coverage")
    parser.add_argument("--inventory", action="store_true", help="print discovered reference routes")
    args = parser.parse_args()
    print(
        "STRICT FULL" if args.full else "PARTIAL SMOKE",
        "Python vs",
        "Python" if args.self_check else "external binary",
        flush=True,
    )
    try:
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="archive-") as directory:
            return run(
                Path(directory).resolve(),
                [str(args.binary.resolve(strict=True))] if args.binary else None,
                args.full,
                args.inventory,
            )
    except Exception as error:
        print(f"FAIL setup: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
