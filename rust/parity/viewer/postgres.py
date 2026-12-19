# SPDX-License-Identifier: GPL-3.0-or-later
"""One private socket-only PostgreSQL cluster per full run."""

import shlex
import shutil
import subprocess
from contextlib import contextmanager
from urllib.parse import quote


def url(directory, name):
    return f"postgresql://fixture@/{name}?host={quote(str(directory))}"


@contextmanager
def cluster(directory, env):
    # Never inherit PGHOST, service files, credentials or connection options.
    def run(tool, *args):
        binary = shutil.which(tool)
        if not binary:
            raise RuntimeError(f"full matrix requires {tool} on PATH")
        subprocess.run(
            [binary, *args],
            env=env | {"LC_ALL": "C"},
            check=True,
            timeout=120,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
        )

    data = directory / "cluster"
    run("initdb", "-D", data, "-U", "fixture", "-A", "trust", "--no-sync", "--no-locale", "-E", "UTF8")
    try:
        options = f"-F -h '' -k {shlex.quote(str(directory))}"
        run("pg_ctl", "-D", data, "-l", directory / "pg.log", "-o", options, "-w", "start")

        def create(name, template="template0"):
            run("createdb", "-h", directory, "-U", "fixture", "-T", template, name)
            return url(directory, name)

        yield create
    finally:
        if (data / "postmaster.pid").exists():
            run("pg_ctl", "-D", data, "-m", "fast", "-w", "stop")
