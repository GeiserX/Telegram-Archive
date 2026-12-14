# SPDX-License-Identifier: GPL-3.0-or-later
"""Single-client loopback HTTP benchmark on a fresh copy per process."""

import hashlib
import json
import shutil
import socket
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from http.client import HTTPConnection
from pathlib import Path

from ..viewer.v10_shapes import expected_response
from .common import ROOT, environment, launch, reap

HOST = "127.0.0.1"
GENERATOR_SHA256 = "4be388b8db936d8e2493befb9f6ecdbbe8355c5d88487bfc07e7cb10a40665b5"
DB = "telegram_backup.db"


def prepare(root):
    generator = ROOT / "scripts/generate_dummy_db.py"
    if hashlib.sha256(generator.read_bytes()).hexdigest() != GENERATOR_SHA256:
        raise ValueError("expected scripts/generate_dummy_db.py from 9.14.2")
    subprocess.run(
        [sys.executable, str(Path(__file__).with_name("seed.py")), "--data-dir", str(root)],
        cwd=root,
        env=environment(root),
        check=True,
        stdout=sys.stderr,
        timeout=180,
    )
    archive = root / "backups"
    with closing(sqlite3.connect(f"{(archive / DB).as_uri()}?mode=ro", uri=True)) as db:
        counts = {table: db.execute(f"SELECT count(*) FROM {table}").fetchone()[0] for table in ("chats", "messages")}
        ref, size = db.execute("""
            SELECT c.ref, count(*) AS n FROM chats c
            JOIN messages m ON (m.account_id, m.chat_id) = (c.account_id, c.id)
            GROUP BY c.account_id, c.id ORDER BY n DESC, c.account_id, c.id LIMIT 1
        """).fetchone()
    if counts != {"chats": 16, "messages": 409} or size < 50:
        raise ValueError(f"unexpected demo archive: {counts}")
    routes = {
        "accounts": "/api/accounts",
        "chats": "/api/chats?limit=50",
        "messages": f"/api/chats/{ref}/messages?limit=50",
        "search": "/api/search/messages?q=the&limit=20",
    }
    return archive, routes, counts | {"generator_sha256": GENERATOR_SHA256}


def get(client, path):
    client.request("GET", path, headers={"Accept": "application/json"})
    response = client.getresponse()
    data = response.read()
    if response.status != 200:
        raise RuntimeError(f"GET {path} returned HTTP {response.status}")
    return data


def ready(child, client, start):
    while time.perf_counter() - start < 60:
        if child.poll() is not None:
            raise RuntimeError(f"viewer exited during startup ({child.returncode})")
        try:
            data = get(client, "/api/health")
        except ConnectionRefusedError:
            client.close()
            time.sleep(0.001)
            continue
        elapsed = time.perf_counter() - start
        if json.loads(data) != {"status": "ok", "database": "connected"}:
            raise RuntimeError("viewer database unavailable")
        return elapsed * 1000
    raise TimeoutError("viewer did not become ready")


def check(name, path, data, expected, *, python=False):
    payload = json.loads(data)
    rows = payload if name == "messages" else payload["results" if name == "search" else name]
    if not isinstance(rows, list) or not rows or (name == "messages" and len(rows) != 50):
        raise ValueError(f"unexpected {name} page")
    if python:
        payload = expected_response("GET", path, {"status": 200, "body": payload})["body"]
    # JSON objects may have different key order. Preserve array order and types.
    normalized = json.dumps(payload, sort_keys=True, allow_nan=False)
    if normalized != expected.setdefault(name, normalized):
        raise ValueError(f"{name} response differs from the first warm-up")


def exercise(client, routes, rounds, expected, *, python=False):
    samples = {key: [] for key in routes}
    elapsed = 0
    for i in range(rounds + 1):
        batch = {}
        start = time.perf_counter()
        for name, path in routes.items():
            before = time.perf_counter()
            batch[name] = get(client, path)
            if i:
                samples[name].append((time.perf_counter() - before) * 1000)
        if i:
            elapsed += time.perf_counter() - start
        for name, data in batch.items():
            check(name, routes[name], data, expected, python=python)
    return samples, elapsed


def trial(binary, home, archive, routes, rounds, expected):
    backup = shutil.copytree(archive, home / "backups")
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    env = environment(home) | {
        "BACKUP_PATH": str(backup),
        "DATABASE_PATH": str(backup / DB),
        "DB_TYPE": "sqlite",
        "SESSION_DIR": str(home / "sessions"),
        "VIEWER_HOST": HOST,
        "VIEWER_PORT": str(port),
        "VIEWER_TIMEZONE": "UTC",
        "ALLOW_ANONYMOUS_VIEWER": "true",
        "PUSH_NOTIFICATIONS": "off",
    }
    command = (
        [binary]
        if binary
        else [
            sys.executable,
            "-m",
            "uvicorn",
            "telegram_archive.web.main:app",
            "--host",
            HOST,
            "--port",
            str(port),
            "--log-level",
            "error",
            "--no-access-log",
            "--no-proxy-headers",
        ]
    )
    with launch(command, home, env) as (child, start):
        with closing(HTTPConnection(HOST, port, timeout=15)) as client:
            startup = ready(child, client, start)
            samples, elapsed = exercise(client, routes, rounds, expected, python=not binary)
        if child.poll() is not None:
            raise RuntimeError("viewer exited before shutdown")
        rss = reap(child, 10, stop=True)
    return {"startup_ms": startup, "requests_per_s": rounds * len(routes) / elapsed, "peak_rss_bytes": rss}, samples
