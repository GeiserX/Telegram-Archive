# SPDX-License-Identifier: GPL-3.0-or-later
"""Disposable, socket-only PostgreSQL pair for one offline replay."""

import os
import subprocess
from contextlib import closing, contextmanager
from pathlib import Path
from unittest.mock import patch


@contextmanager
def connect(socket, name):
    import psycopg2

    # libpq can use PGHOSTADDR even when host names a Unix socket.
    # Inherit no service, credentials, addresses or database options.
    with patch.dict(os.environ, {"HOME": str(socket)}, clear=True):
        db = psycopg2.connect(host=str(socket), port=5432, user="synthetic", dbname=name)
    with closing(db):
        yield db


@contextmanager
def cluster(directory):
    if directory.parent != Path("/tmp").resolve() or not directory.name.replace("_", "").isalnum():
        raise ValueError("expected a private temporary directory under /tmp")
    socket = directory / "socket"
    socket.mkdir(mode=0o700)
    data = directory / "data"
    env = {"HOME": str(directory), "PATH": os.environ["PATH"], "TZ": "UTC", "LC_ALL": "C"}

    def run(*args):
        subprocess.run(args, env=env, check=True, stdout=subprocess.DEVNULL, timeout=90)

    run("initdb", "-D", data, "--no-locale", "-E", "UTF8", "-U", "synthetic", "-A", "trust")
    # Use the private short path under /tmp, never an inherited host, port or service.
    options = f"-c listen_addresses='' -k '{socket}' -p 5432 -c max_connections=12 -c shared_buffers=8MB"
    try:
        log = directory / "server.log"
        try:
            run("pg_ctl", "-D", data, "-l", log, "-o", options, "-w", "start")
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            # pg_ctl can fail before it creates the log. Preserve that failure too.
            try:
                details = log.read_text(encoding="utf-8", errors="replace")
            except OSError as log_error:
                details = f"server log unavailable ({log_error})"
            raise RuntimeError(f"pg_ctl start failed ({error})\n{details}") from error
        with connect(socket, "postgres") as db:
            db.autocommit = True
            with db.cursor() as cursor:
                cursor.execute("CREATE DATABASE reference")
                cursor.execute("CREATE DATABASE candidate")
        yield socket
    finally:
        if (data / "postmaster.pid").exists():
            run("pg_ctl", "-D", data, "-m", "immediate", "-w", "stop")


@contextmanager
def tables(socket: Path, name: str):
    from psycopg2 import sql

    with connect(socket, name) as db:
        db.set_session(readonly=True)
        with db.cursor() as cursor:
            cursor.execute("SELECT tablename FROM pg_tables WHERE schemaname='public'")

            def read():
                for (table,) in cursor.fetchall():
                    cursor.execute(sql.SQL("SELECT * FROM public.{}").format(sql.Identifier(table)))
                    yield table, cursor

            yield read()
