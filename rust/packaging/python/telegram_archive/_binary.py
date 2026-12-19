# SPDX-License-Identifier: GPL-3.0-or-later
"""Find and run the native ``archive-tg`` program shipped in this wheel."""

import asyncio
import contextlib
import os
import subprocess
import sys
from importlib.metadata import PackageNotFoundError, distribution
from pathlib import Path

_PACKAGE = Path(__file__).resolve().parent


def binary_path():
    """The program inside this installed package."""
    # Both distributions own these files. Removing either would break the other.
    try:
        distribution("archive-tg")
        distribution("telegram-archive")
    except PackageNotFoundError:
        pass
    else:
        raise RuntimeError(
            "archive-tg and telegram-archive are both installed and share files. "
            "Run 'python -m pip uninstall archive-tg telegram-archive' "
            "then 'python -m pip install archive-tg' before continuing."
        )
    name = "telegram-archive.exe" if os.name == "nt" else "telegram-archive"
    path = _PACKAGE / "_bin" / name
    if not path.is_file():
        raise FileNotFoundError(
            f"{path} is missing. This Archive-TG install is incomplete; reinstall the wheel for this platform."
        )
    return path


def web_dir():
    """The viewer templates and static files shipped beside the program."""
    return _PACKAGE / "web"


def main(argv=None):
    """Console script ``archive-tg``: run the program with these arguments."""
    args = sys.argv[1:] if argv is None else list(argv)
    try:
        path = str(binary_path())
    except RuntimeError as error:
        print(error, file=sys.stderr)
        return 1
    env = dict(os.environ)
    if os.name != "nt":
        # Replace this process, so signals, exit codes and the terminal belong
        # to the program exactly as if it had been started directly.
        os.execve(path, [path, *args], env)
    with subprocess.Popen([path, *args], env=env) as child:
        while True:
            try:
                return child.wait()
            except KeyboardInterrupt:
                # The console delivers Ctrl+C to the child as well; wait for it
                # to shut down and return its own exit code.
                continue


async def run_backup(config=None, client=None, *, account_id=None, env_file=None):
    """Back up every configured account once by running ``archive-tg backup``.

    ``config`` is an optional mapping of environment variables that override the
    process environment for this run. ``env_file`` is passed as ``--env-file``.
    Output goes to this process's standard streams. A non-zero exit raises
    ``RuntimeError``. Cancelling the coroutine stops and reaps the program.

    A live Telegram client cannot be passed to the native program; ``client``
    and ``account_id`` raise ``TypeError`` with the upgrade link.
    """
    from telegram_archive._retired import UPGRADE_URL

    if client is not None or account_id is not None:
        raise TypeError(
            "run_backup() no longer accepts a Telegram client or account_id in 10.0. "
            f"Pin telegram-archive<10 to keep that API. See {UPGRADE_URL}"
        )
    overrides = {}
    if config is not None:
        if not hasattr(config, "items"):
            raise TypeError(
                "run_backup() takes a mapping of environment variables in 10.0; Config objects were retired. "
                f"See {UPGRADE_URL}"
            )
        overrides = {str(key): str(value) for key, value in config.items()}
    args = []
    if env_file is not None:
        args += ["--env-file", os.fspath(env_file)]
    args.append("backup")
    child = await asyncio.create_subprocess_exec(str(binary_path()), *args, env={**os.environ, **overrides})
    try:
        code = await child.wait()
    except BaseException:
        if child.returncode is None:
            with contextlib.suppress(ProcessLookupError):
                child.kill()
            await asyncio.shield(child.wait())
        raise
    if code != 0:
        raise RuntimeError(f"archive-tg backup exited with status {code}")
