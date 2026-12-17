"""The 9.x HTTP service must stay stopped until logout succeeds."""

import os
import subprocess
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/rollback-viewer.sh"


@pytest.mark.parametrize(
    ("scenario", "expected"),
    [
        ("no-confirmation", []),
        ("ps-error", ["ps"]),
        ("running", ["ps"]),
        ("wrong-image", ["ps", "config"]),
        ("failed-check", ["ps", "config", "run"]),
        ("ready", ["ps", "config", "run", "up"]),
    ],
)
def test_only_start_after_verified_logout(tmp_path, scenario, expected):
    docker = tmp_path / "docker"
    docker.write_text(
        """#!/bin/sh
set -eu
test "$1" = compose
echo "$2" >> steps
case "$2" in
    ps)
        test "$SCENARIO" != ps-error || exit 3
        if [ "$SCENARIO" = running ]; then echo running; fi ;;
    config)
        test "$*" = "compose config --images telegram-viewer"
        if [ "$SCENARIO" = wrong-image ]; then echo other; else echo drumsergio/telegram-archive-viewer:9.14.2; fi ;;
    run)
        test "$*" = "compose run --rm --no-deps -T --entrypoint python telegram-viewer - --revoke-all"
        cat > received
        test "$SCENARIO" != failed-check || exit 4 ;;
    up) test "$*" = "compose up -d --no-deps telegram-viewer" ;;
    *) exit 5 ;;
esac
"""
    )
    docker.chmod(0o700)
    args = [] if scenario == "no-confirmation" else ["--revoke-all"]
    result = subprocess.run(
        ["sh", str(SCRIPT), *args],
        cwd=tmp_path,
        env={"PATH": f"{tmp_path}:{os.defpath}", "SCENARIO": scenario},
        check=False,
        timeout=10,
    )
    assert (result.returncode == 0) == (scenario == "ready")
    steps = tmp_path / "steps"
    assert (steps.read_text().splitlines() if steps.exists() else []) == expected
    if "run" in expected:
        assert (tmp_path / "received").read_bytes() == SCRIPT.with_name("prepare_viewer_rollback.py").read_bytes()
