"""The rollback scripts must parse on the oldest Python they can meet.

rollback-viewer.sh runs its inline Python with the host's python3, which we do
not control. prepare_viewer_rollback.py runs in the restored 9.x environment.
Both keep to Python 3.8 syntax (Ubuntu 20.04's python3). pyproject.toml pins
the same floor for ruff, so a format run cannot bring back newer syntax.
"""

import ast
import re
import tomllib
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
FLOOR = (3, 8)
HELPER = "scripts/prepare_viewer_rollback.py"
WRAPPER = "scripts/rollback-viewer.sh"


def _sources():
    shell = (ROOT / WRAPPER).read_text(encoding="utf-8")
    inline = re.findall(r"<<'PY'\n(.*?)^PY$", shell, flags=re.M | re.S)
    assert len(inline) == 1, "expected one inline Python block in rollback-viewer.sh"
    return {HELPER: (ROOT / HELPER).read_text(encoding="utf-8"), f"{WRAPPER} (inline)": inline[0]}


@pytest.mark.parametrize("name", sorted(_sources()))
def test_rollback_script_parses_on_the_floor(name):
    ast.parse(_sources()[name], filename=name, feature_version=FLOOR)


def test_the_floor_check_rejects_newer_syntax():
    # PEP 758 (3.14): unparenthesized except tuples. The check must refuse it.
    with pytest.raises(SyntaxError):
        ast.parse("try:\n    pass\nexcept ImportError, ValueError:\n    pass\n", feature_version=FLOOR)


def test_ruff_targets_the_same_floor():
    ruff = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))["tool"]["ruff"]
    assert ruff["per-file-target-version"][HELPER] == "py{}{}".format(*FLOOR)
