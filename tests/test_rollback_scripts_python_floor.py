"""The rollback scripts must run on the oldest Python they can meet.

rollback-viewer.sh runs its inline Python with the host's python3, which we do
not control. Its floor is Python 3.6, the python3 of RHEL 8. The parser only
checks syntax down to 3.7, so a scan also refuses the 3.7+ features a parser
cannot see, such as ``capture_output=``. prepare_viewer_rollback.py runs in
the restored 9.x environment and keeps to Python 3.8 syntax. pyproject.toml
pins that floor for ruff, so a format run cannot bring back newer syntax.
"""

import ast
import re
import tomllib
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
HELPER = "scripts/prepare_viewer_rollback.py"
WRAPPER = "scripts/rollback-viewer.sh"
HELPER_FLOOR = (3, 8)
# The host block's real floor is 3.6. ast.parse goes down to 3.7 only; the
# scan below covers what 3.6 lacks.
HOST_PARSER_FLOOR = (3, 7)

# Features newer than Python 3.6 that parse at feature_version (3, 7).
NEWER_KEYWORDS = {"capture_output", "text"}  # subprocess, 3.7
NEWER_ATTRIBUTES = {"removeprefix", "removesuffix", "isascii", "nullcontext", "cached_property", "isqrt", "prod"}
NEWER_NAMES = {"breakpoint"}
NEWER_MODULES = {"dataclasses", "contextvars", "importlib.resources", "zoneinfo", "graphlib", "tomllib"}


def _host_block():
    shell = (ROOT / WRAPPER).read_text(encoding="utf-8")
    inline = re.findall(r"<<'PY'\n(.*?)^PY$", shell, flags=re.M | re.S)
    assert len(inline) == 1, "expected one inline Python block in rollback-viewer.sh"
    return inline[0]


def newer_than_36(source):
    """Every feature in ``source`` that Python 3.6 does not have."""
    found = []
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.NamedExpr):
            found.append("walrus")
        elif isinstance(node, ast.arguments) and node.posonlyargs:
            found.append("positional-only parameters")
        elif isinstance(node, (ast.BinOp, ast.AugAssign)) and isinstance(node.op, ast.BitOr):
            found.append("| operator (dict union)")
        elif isinstance(node, ast.JoinedStr) and re.search(r"=\s*[!:}]", ast.get_source_segment(source, node) or ""):
            found.append("f-string =")
        elif isinstance(node, ast.keyword) and node.arg in NEWER_KEYWORDS:
            found.append(f"{node.arg}=")
        elif isinstance(node, ast.Attribute) and node.attr in NEWER_ATTRIBUTES:
            found.append(f".{node.attr}")
        elif isinstance(node, ast.Name) and node.id in NEWER_NAMES:
            found.append(node.id)
        elif isinstance(node, ast.ImportFrom) and node.module == "__future__":
            found += [f"from __future__ import {alias.name}" for alias in node.names if alias.name == "annotations"]
        if isinstance(node, ast.Import):
            found += [alias.name for alias in node.names if alias.name in NEWER_MODULES]
        elif isinstance(node, ast.ImportFrom) and node.module in NEWER_MODULES:
            found.append(node.module)
    return found


def test_helper_parses_on_its_floor():
    source = (ROOT / HELPER).read_text(encoding="utf-8")
    ast.parse(source, filename=HELPER, feature_version=HELPER_FLOOR)


def test_host_block_parses_on_the_parser_floor():
    ast.parse(_host_block(), filename=WRAPPER, feature_version=HOST_PARSER_FLOOR)


def test_host_block_uses_nothing_newer_than_python_36():
    assert newer_than_36(_host_block()) == []


@pytest.mark.parametrize("floor", [HELPER_FLOOR, HOST_PARSER_FLOOR])
def test_the_parser_floor_rejects_newer_syntax(floor):
    # PEP 758 (3.14): unparenthesized except tuples. The check must refuse it.
    with pytest.raises(SyntaxError):
        ast.parse("try:\n    pass\nexcept ImportError, ValueError:\n    pass\n", feature_version=floor)


@pytest.mark.parametrize(
    ("source", "feature"),
    [
        ("subprocess.run(['x'], capture_output=True)", "capture_output="),
        ("subprocess.run(['x'], text=True)", "text="),
        ("print(x := 1)", "walrus"),
        ("def f(a, /):\n    pass", "positional-only parameters"),
        ("print(f'{x=}')", "f-string ="),
        ("print(f'{x = !r:>4}')", "f-string ="),
        ("from __future__ import annotations", "from __future__ import annotations"),
        ("merged = a | b", "| operator (dict union)"),
        ("a |= b", "| operator (dict union)"),
        ("s.removeprefix('v')", ".removeprefix"),
        ("import dataclasses", "dataclasses"),
        ("from importlib.resources import files", "importlib.resources"),
        ("breakpoint()", "breakpoint"),
        ("from importlib import resources", "importlib.resources"),
        ("from functools import cached_property", "functools.cached_property"),
        ("Path('x').unlink(missing_ok=True)", "missing_ok="),
    ],
)
def test_the_36_scan_finds_newer_features(source, feature):
    assert feature in newer_than_36(source)


def test_the_36_scan_leaves_36_code_alone():
    assert newer_than_36("import json\nprint(f'{a}={b!r}', json.loads(b'{}'), x == y, a != b)\n") == []
    assert newer_than_36("import sys\nflags = sys.version_info.major | 0\n") == []


def test_ruff_targets_the_helper_floor():
    ruff = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["tool"]["ruff"]
    assert ruff["per-file-target-version"][HELPER] == "py{}{}".format(*HELPER_FLOOR)
