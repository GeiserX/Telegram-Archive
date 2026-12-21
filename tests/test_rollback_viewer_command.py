"""The 9.x HTTP service must stay stopped until logout succeeds."""

import hashlib
import os
import subprocess
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/rollback-viewer.sh"


def rollback(tmp_path, *args, scenario="ready", viewer="telegram-viewer", backup="telegram-backup", tag="9.14.2"):
    docker = tmp_path / "docker"
    docker.write_text(
        """#!/bin/sh
set -eu
test "$1" = compose
if [ "$*" = "compose config --services" ]; then
    echo "$BACKUP"
    echo "$VIEWER"
    exit 0
fi
echo "$2" >> steps
case "$2" in
    ps)
        test "$*" = "compose ps --status running --quiet $BACKUP $VIEWER"
        test "$SCENARIO" != ps-error || exit 3
        if [ "$SCENARIO" = running ]; then echo running; fi ;;
    config)
        test "$*" = "compose config --format json $VIEWER"
        image="drumsergio/telegram-archive-viewer:$TAG"
        dependency=postgres
        if [ "$SCENARIO" = wrong-image ]; then dependency=$image; image=other; fi
        printf '{"services":{"db":{"image":"%s"},"%s":{"image":"%s"}}}\\n' "$dependency" "$VIEWER" "$image" ;;
    run)
        test "$*" = "compose run --rm --no-deps -T --entrypoint python $VIEWER - --revoke-all"
        cat > received
        test "$SCENARIO" != failed-check || exit 4 ;;
    up) test "$*" = "compose up -d --no-deps $VIEWER" ;;
    *) exit 5 ;;
esac
"""
    )
    docker.chmod(0o700)
    result = subprocess.run(
        ["sh", str(SCRIPT), *args],
        cwd=tmp_path,
        env={"PATH": f"{tmp_path}:{os.defpath}", "SCENARIO": scenario, "VIEWER": viewer, "BACKUP": backup, "TAG": tag},
        capture_output=True,
        text=True,
        check=False,
        timeout=10,
    )
    steps = tmp_path / "steps"
    return result, steps.read_text().splitlines() if steps.exists() else []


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
    args = [] if scenario == "no-confirmation" else ["--revoke-all"]
    result, steps = rollback(tmp_path, *args, scenario=scenario)
    assert (result.returncode == 0) == (scenario == "ready")
    assert steps == expected
    if "run" in expected:
        assert (tmp_path / "received").read_bytes() == SCRIPT.with_name("prepare_viewer_rollback.py").read_bytes()


def test_custom_services(tmp_path):
    result, steps = rollback(
        tmp_path, "--viewer-service", "ui", "--revoke-all", "--backup-service", "archive", viewer="ui", backup="archive"
    )
    assert result.returncode == 0, result.stderr
    assert steps == ["ps", "config", "run", "up"]


@pytest.mark.parametrize("tag", ["v9.14.2", "9.15.0", "v9.15.0", "9.15.1", "v9.15.1"])
def test_other_release_tags(tmp_path, tag):
    result, steps = rollback(tmp_path, "--revoke-all", tag=tag)
    assert result.returncode == 0, result.stderr
    assert steps == ["ps", "config", "run", "up"]


# docker compose config keeps a digest pin as written: tag@sha256:<64 hex>.
DIGEST = "sha256:" + hashlib.sha256(b"synthetic viewer image").hexdigest()


@pytest.mark.parametrize("tag", [f"{tag}@{DIGEST}" for tag in ("9.14.2", "v9.14.2", "9.15.0", "v9.15.1", "9.15.1")])
def test_release_tags_pinned_by_digest(tmp_path, tag):
    result, steps = rollback(tmp_path, "--revoke-all", tag=tag)
    assert result.returncode == 0, result.stderr
    assert steps == ["ps", "config", "run", "up"]


@pytest.mark.parametrize(
    "tag",
    [
        f"9.15.2@{DIGEST}",
        f"latest@{DIGEST}",
        f"9.15.1@{DIGEST[:-1]}",
        f"9.15.1@{DIGEST}0",
        f"9.15.1@{DIGEST.upper()}",
        "9.15.1@sha256:",
        f"9.15.1@{DIGEST}@{DIGEST}",
    ],
)
def test_digest_pin_needs_a_supported_tag_and_a_full_digest(tmp_path, tag):
    result, steps = rollback(tmp_path, "--revoke-all", tag=tag)
    assert result.returncode == 1
    assert steps == ["ps", "config"]
    assert "@sha256:" in result.stderr


@pytest.mark.parametrize("tag", ["9", "9.14", "9.15", "9.14.1", "v9.14.20", "9.15.2", "latest"])
def test_require_pinned_release(tmp_path, tag):
    result, steps = rollback(tmp_path, "--revoke-all", tag=tag)
    assert result.returncode == 1
    assert steps == ["ps", "config"]


@pytest.mark.parametrize("flag", ["--viewer-service", "--backup-service"])
def test_missing_service(tmp_path, flag):
    result, steps = rollback(tmp_path, "--revoke-all", flag, "unknown")
    assert result.returncode == 1
    assert flag in result.stderr and "unknown" in result.stderr
    assert steps == []


@pytest.mark.parametrize(
    "args", [["--viewer-service", "ui"], ["--revoke-all", "--viewer-service"], ["--revoke-all"] * 2]
)
def test_invalid_arguments(tmp_path, args):
    result, steps = rollback(tmp_path, *args)
    assert result.returncode == 2
    assert steps == []
