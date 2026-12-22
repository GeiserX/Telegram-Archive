"""The rollback scripts must run on the oldest Python they can meet.

rollback-viewer.sh runs its inline Python with the host's python3, which we do
not control. Its floor is Python 3.6, the python3 of RHEL 8. No parser goes
that low or sees a missing API, so the block runs here on a real Python 3.6:
a python3.6 on PATH, or the pinned image. Without either the tests skip, and
with TG_ARCHIVE_REQUIRE_PYTHON36=1 (set in CI) they fail instead.

prepare_viewer_rollback.py runs in the restored 9.x environment and keeps to
Python 3.8 syntax. pyproject.toml pins that floor for ruff, so a format run
cannot bring back newer syntax.
"""

import ast
import functools
import json
import os
import re
import shutil
import subprocess
import tomllib
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
HELPER = "scripts/prepare_viewer_rollback.py"
WRAPPER = "scripts/rollback-viewer.sh"
HELPER_FLOOR = (3, 8)
PYTHON36_IMAGE = "python:3.6.15-slim"
VIEWER_IMAGE = "drumsergio/telegram-archive-viewer:9.15.1"

# Runs on Python 3.6: executes the block from stdin as the script does, with a
# stub docker, and reports the lines of the block that did not run.
DRIVER = """
import contextlib, dis, io, json, os, sys, tempfile

source = sys.stdin.read()
folder = tempfile.mkdtemp()
stub = os.path.join(folder, "docker")
with open(stub, "w") as f:
    f.write("#!/bin/sh\\n"
            "test \\"$*\\" = \\"compose config --format json telegram-viewer\\" || exit 9\\n"
            "printf '%s' '" + sys.argv[1] + "'\\n")
os.chmod(stub, 0o755)
os.environ["PATH"] = folder + os.pathsep + os.environ["PATH"]
sys.argv = ["-", "telegram-viewer"]
code = compile(source, "<block>", "exec")

def lines(code):
    found = {line for _, line in dis.findlinestarts(code)}
    for const in code.co_consts:
        if hasattr(const, "co_code"):
            found |= lines(const)
    return found

ran = set()
def trace(frame, event, arg):
    if frame.f_code.co_filename != "<block>":
        return None
    if event == "line":
        ran.add(frame.f_lineno)
    return trace

out = io.StringIO()
with contextlib.redirect_stdout(out):
    sys.settrace(trace)
    try:
        exec(code, {"__name__": "__main__"})
    finally:
        sys.settrace(None)
print(json.dumps({"python": list(sys.version_info[:2]), "output": out.getvalue(), "missed": sorted(lines(code) - ran)}))
"""


def _host_block():
    shell = (ROOT / WRAPPER).read_text(encoding="utf-8")
    inline = re.findall(r"<<'PY'\n(.*?)^PY$", shell, flags=re.M | re.S)
    assert len(inline) == 1, "expected one inline Python block in rollback-viewer.sh"
    return inline[0]


@functools.cache
def _python36():
    """The command that starts a real Python 3.6, or the reason there is none."""
    if binary := shutil.which("python3.6"):
        return [binary], None
    if not shutil.which("docker"):
        return None, "neither python3.6 nor docker is installed"
    command = ["docker", "run", "--rm", "-i", "--network", "none", PYTHON36_IMAGE, "python3"]
    try:
        probe = subprocess.run([*command, "--version"], capture_output=True, text=True, timeout=300)
    except subprocess.TimeoutExpired:
        return None, f"docker did not start {PYTHON36_IMAGE} in time"
    if probe.returncode:
        return None, f"docker cannot run {PYTHON36_IMAGE}: {probe.stderr.strip()[-200:]}"
    return command, None


def _run_on_36(block):
    command, missing = _python36()
    if missing:
        reason = f"no Python 3.6 for the host block of {WRAPPER}: {missing}"
        if os.environ.get("TG_ARCHIVE_REQUIRE_PYTHON36") == "1":
            pytest.fail(reason)
        pytest.skip(reason)
    services = {"postgres": {"image": "postgres:18"}, "telegram-viewer": {"image": VIEWER_IMAGE}}
    return subprocess.run(
        [*command, "-I", "-c", DRIVER, json.dumps({"services": services})],
        input=block,
        capture_output=True,
        text=True,
        timeout=60,
    )


def test_every_line_of_the_host_block_runs_on_python_36():
    result = _run_on_36(_host_block())
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == {"python": [3, 6], "output": VIEWER_IMAGE + "\n", "missed": []}


@pytest.mark.parametrize(
    ("newer", "error"),
    [
        ("subprocess.run(['true'], capture_output=True)", "TypeError"),
        ("from functools import cached_property", "ImportError"),
        ("from importlib import resources", "ImportError"),
        ("import pathlib; pathlib.Path('absent').unlink(missing_ok=True)", "TypeError"),
        ("print(x := 1)", "SyntaxError"),
    ],
)
def test_the_python_36_run_rejects_newer_code(newer, error):
    result = _run_on_36(f"{_host_block()}{newer}\n")
    assert result.returncode == 1
    assert error in result.stderr


def test_the_python_36_run_reports_a_line_that_did_not_run():
    block = _host_block()
    result = _run_on_36(f"{block}if not viewer:\n    print('unreached')\n")
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout)["missed"] == [block.count("\n") + 2]


def test_a_missing_python_36_fails_when_it_is_required(monkeypatch):
    monkeypatch.setitem(globals(), "_python36", lambda: (None, "synthetic"))
    monkeypatch.setenv("TG_ARCHIVE_REQUIRE_PYTHON36", "1")
    with pytest.raises(pytest.fail.Exception, match="synthetic"):
        _run_on_36("")
    monkeypatch.delenv("TG_ARCHIVE_REQUIRE_PYTHON36")
    with pytest.raises(pytest.skip.Exception, match="synthetic"):
        _run_on_36("")


def test_helper_parses_on_its_floor():
    source = (ROOT / HELPER).read_text(encoding="utf-8")
    ast.parse(source, filename=HELPER, feature_version=HELPER_FLOOR)


def test_the_helper_floor_rejects_newer_syntax():
    # PEP 758 (3.14): unparenthesized except tuples. The check must refuse it.
    with pytest.raises(SyntaxError):
        ast.parse("try:\n    pass\nexcept ImportError, ValueError:\n    pass\n", feature_version=HELPER_FLOOR)


def test_ruff_targets_the_helper_floor():
    ruff = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["tool"]["ruff"]
    assert ruff["per-file-target-version"][HELPER] == "py{}{}".format(*HELPER_FLOOR)
