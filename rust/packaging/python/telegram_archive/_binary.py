# SPDX-License-Identifier: GPL-3.0-or-later
"""Find and run the native ``archive-tg`` program shipped in this wheel."""

import asyncio
import contextlib
import os
import signal
import subprocess
import sys
from pathlib import Path

_PACKAGE = Path(__file__).resolve().parent


def binary_path():
    """The program inside this installed package."""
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


class _EndsWithThisProcess:
    """A Windows job object that ends the program when this process ends.

    Windows does not end a child with its parent. A force-stop of the launcher
    would leave the program running, with its port and its archive in use. The
    system closes the job's only handle when this process ends for any reason,
    and that ends the program. Without a job the program runs as it would have
    without this class. What the program starts is not in the job: an app opened
    from the viewer stays open, and an ffmpeg run ends by itself.
    """

    def __init__(self):
        self._kernel32 = self._job = None
        if os.name == "nt":
            with contextlib.suppress(Exception):
                self._open()

    def _open(self):
        import ctypes
        from ctypes import wintypes

        class Basic(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_int64),
                ("PerJobUserTimeLimit", ctypes.c_int64),
                ("LimitFlags", wintypes.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD),
            ]

        class Extended(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", Basic),
                ("IoInfo", ctypes.c_uint64 * 6),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        # A handle does not fit the default return type, a C int.
        kernel32.CreateJobObjectW.restype = wintypes.HANDLE
        kernel32.CreateJobObjectW.argtypes = (ctypes.c_void_p, wintypes.LPCWSTR)
        kernel32.SetInformationJobObject.argtypes = (wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD)
        kernel32.OpenProcess.restype = wintypes.HANDLE
        kernel32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        kernel32.AssignProcessToJobObject.argtypes = (wintypes.HANDLE, wintypes.HANDLE)
        kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
        # No security attributes, so no child inherits the handle.
        job = kernel32.CreateJobObjectW(None, None)
        if not job:
            return
        limits = Extended()
        # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
        limits.BasicLimitInformation.LimitFlags = 0x3000
        # 9 is JobObjectExtendedLimitInformation.
        if kernel32.SetInformationJobObject(job, 9, ctypes.byref(limits), ctypes.sizeof(limits)):
            self._kernel32, self._job = kernel32, job
        else:
            kernel32.CloseHandle(job)

    def add(self, pid):
        """Put the running child ``pid`` in the job."""
        if self._job is None:
            return
        with contextlib.suppress(Exception):
            # PROCESS_SET_QUOTA | PROCESS_TERMINATE
            process = self._kernel32.OpenProcess(0x0101, False, pid)
            if process:
                try:
                    # Refused when the parent's own job does not allow a nested one.
                    self._kernel32.AssignProcessToJobObject(self._job, process)
                finally:
                    self._kernel32.CloseHandle(process)

    def close(self):
        """Call it after the program has ended."""
        job, self._job = self._job, None
        if job is not None:
            with contextlib.suppress(Exception):
                self._kernel32.CloseHandle(job)


def main(argv=None):
    """Console script ``archive-tg``: run the program with these arguments."""
    args = sys.argv[1:] if argv is None else list(argv)
    path = str(binary_path())
    env = dict(os.environ)
    if os.name != "nt":
        # Replace this process, so signals, exit codes and the terminal belong
        # to the program exactly as if it had been started directly.
        os.execve(path, [path, *args], env)
    # The console delivers Ctrl+Break to the program as well. Without a handler
    # it ends this process at once, and the job then ends the program before it
    # has shut down.
    signal.signal(signal.SIGBREAK, lambda *_: None)
    job = _EndsWithThisProcess()
    try:
        with subprocess.Popen([path, *args], env=env) as child:
            while True:
                try:
                    job.add(child.pid)
                    code = child.wait()
                    # An unhandled Ctrl+Break is 0xC000013A, which older Pythons
                    # refuse as an exit code unless it is written as a C long.
                    return code - 2**32 if code >= 2**31 else code
                except KeyboardInterrupt:
                    # The console delivers Ctrl+C to the child as well; wait for it
                    # to shut down and return its own exit code.
                    continue
    finally:
        job.close()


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
    job = _EndsWithThisProcess()
    try:
        child = await asyncio.create_subprocess_exec(str(binary_path()), *args, env={**os.environ, **overrides})
        try:
            job.add(child.pid)
            code = await child.wait()
        except BaseException:
            if child.returncode is None:
                with contextlib.suppress(ProcessLookupError):
                    child.kill()
                await asyncio.shield(child.wait())
            raise
    finally:
        job.close()
    if code != 0:
        raise RuntimeError(f"archive-tg backup exited with status {code}")
