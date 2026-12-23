"""The 9.x HTTP service must stay stopped until logout succeeds."""

import hashlib
import importlib.util
import json
import os
import pty
import subprocess
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/rollback-viewer.sh"


def rollback(
    tmp_path,
    *args,
    scenario="ready",
    viewer="telegram-viewer",
    backup="telegram-backup",
    tag="9.14.2",
    settings=None,
    answer=None,
):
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
        printf '{"name":"archive","services":{"db":{"image":"%s"},"%s":{"image":"%s","environment":%s}}}\\n' \
            "$dependency" "$VIEWER" "$image" "$SETTINGS" ;;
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
    env = {"PATH": f"{tmp_path}:{os.defpath}", "SCENARIO": scenario, "VIEWER": viewer, "BACKUP": backup, "TAG": tag}
    env["SETTINGS"] = json.dumps(settings)
    # With an answer, the script runs as from a terminal and asks its question.
    terminal, stdin = pty.openpty() if answer is not None else (None, subprocess.DEVNULL)
    try:
        if terminal is not None:
            os.write(terminal, answer.encode())
        result = subprocess.run(
            ["sh", str(SCRIPT), *args],
            cwd=tmp_path,
            env=env,
            stdin=stdin,
            capture_output=True,
            text=True,
            check=False,
            timeout=10,
        )
    finally:
        if terminal is not None:
            os.close(terminal)
            os.close(stdin)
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


BY_URL = "Database of the viewer: a PostgreSQL database set by DATABASE_URL"


@pytest.mark.parametrize(
    ("settings", "shown"),
    [
        (
            {"DB_TYPE": "sqlite", "DB_PATH": "/data/back ups/me@home.db", "DATABASE_URL": ""},
            "Database of the viewer: a SQLite database: /data/back ups/me@home.db",
        ),
        (
            {"POSTGRES_HOST": "db", "POSTGRES_PORT": "5433", "POSTGRES_DB": "archive", "POSTGRES_PASSWORD": "canary"}
            | {"POSTGRES_USER": "canary", "DB_TYPE": "PostgreSQL", "DB_PATH": "/canary"},
            "Database of the viewer: DB_TYPE=PostgreSQL, POSTGRES_HOST=db, POSTGRES_PORT=5433, POSTGRES_DB=archive",
        ),
        ({"DATABASE_URL": "postgresql://canary:canary@db:5432/archive"}, f"{BY_URL}: host db, database archive"),
        ({"DATABASE_URL": "postgresql+asyncpg://u:can%40canary@db/archive"}, f"{BY_URL}: host db, database archive"),
        # The URL wins over the other settings, so they are not the database.
        ({"DATABASE_URL": "postgresql://u:canary@db/a", "DB_PATH": "/canary"}, f"{BY_URL}: host db, database a"),
        (
            {"DATABASE_URL": "sqlite:////data/backups/a.db"},
            "Database of the viewer: a SQLite database set by DATABASE_URL: /data/backups/a.db",
        ),
        # Any other form can hide a password, so only the first sentence is shown.
        ({"DATABASE_URL": "postgresql://u:p@db/archive?application_name=x@y&password=canary"}, BY_URL),
        ({"DATABASE_URL": "postgresql://db/archive?user=u&password=canary"}, BY_URL),
        ({"DATABASE_URL": "postgresql://u:pass@canary@db/archive"}, BY_URL),
        ({"DATABASE_URL": "postgresql://u:pass/canary@db/archive"}, BY_URL),
        ({"DATABASE_URL": "postgresql://u:pass#canary@db/archive"}, BY_URL),
        ({"DATABASE_URL": "postgresql://u:canary"}, BY_URL),
        ({"DATABASE_URL": "postgresql://canary:12345/archive"}, BY_URL),
        ({"DATABASE_URL": "postgresql:u:canary@db/archive"}, BY_URL),
        ({"DATABASE_URL": "postgresql://u:p@db/archive%3Fpassword%3Dcanary"}, BY_URL),
        ({"DATABASE_URL": "postgresql://u:p@db/archive\ncanary"}, BY_URL),
        (
            {"DATABASE_URL": "sqlite:////data/canary@home/a.db"},
            "Database of the viewer: a SQLite database set by DATABASE_URL",
        ),
        ({"DATABASE_URL": "u:canary@db/archive"}, "Database of the viewer: a database set by DATABASE_URL"),
    ],
)
def test_names_the_database_before_logout(tmp_path, settings, shown):
    result, steps = rollback(tmp_path, "--revoke-all", settings=settings)
    assert result.returncode == 0, result.stderr
    assert steps == ["ps", "config", "run", "up"]
    assert result.stderr.splitlines() == ["Compose project: archive", shown]
    assert "canary" not in result.stdout + result.stderr


@pytest.mark.parametrize(
    ("settings", "file"),
    [
        (None, "/data/backups/telegram_backup.db"),
        ({"DB_TYPE": "sqlite"}, "/data/backups/telegram_backup.db"),
        ({"BACKUP_PATH": "/srv/archive"}, "/srv/archive/telegram_backup.db"),
        # The file is SQLite as long as DB_TYPE does not name PostgreSQL.
        ({"POSTGRES_HOST": "db", "DB_PATH": "/srv/d.db", "BACKUP_PATH": "/srv/archive"}, "/srv/d.db"),
        ({"DATABASE_DIR": "/srv/dir", "DB_PATH": "/srv/d.db"}, "/srv/dir/telegram_backup.db"),
        ({"DATABASE_PATH": "/srv/p.db", "DATABASE_DIR": "/srv/dir", "DB_PATH": "/srv/d.db"}, "/srv/p.db"),
        ({"DATABASE_PATH": "", "DATABASE_DIR": "", "DB_PATH": ""}, "/data/backups/telegram_backup.db"),
    ],
)
def test_names_the_file_that_the_helper_opens(tmp_path, settings, file):
    result, _ = rollback(tmp_path, "--revoke-all", settings=settings)
    assert result.returncode == 0, result.stderr
    assert result.stderr.splitlines()[1] == f"Database of the viewer: a SQLite database: {file}"
    spec = importlib.util.spec_from_file_location(
        "prepare_viewer_rollback", SCRIPT.with_name("prepare_viewer_rollback.py")
    )
    helper = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(helper)
    assert helper.resolve_database_url(settings or {}) == f"sqlite+aiosqlite:///{file}"


@pytest.mark.parametrize(
    ("answer", "goes_on"), [("yes\n", True), ("no\n", False), ("\n", False), ("y\n", False), (" yes \n", False)]
)
def test_a_terminal_must_confirm_the_database(tmp_path, answer, goes_on):
    result, steps = rollback(tmp_path, "--revoke-all", settings={"DB_PATH": "/data/backups/x.db"}, answer=answer)
    assert (result.returncode == 0) == goes_on, result.stderr
    assert steps == ["ps", "config"] + ["run", "up"] * goes_on
    assert result.stderr.index("a SQLite database: /data/backups/x.db") < result.stderr.index("Type yes")


def test_custom_services(tmp_path):
    result, steps = rollback(
        tmp_path, "--viewer-service", "ui", "--revoke-all", "--backup-service", "archive", viewer="ui", backup="archive"
    )
    assert result.returncode == 0, result.stderr
    assert steps == ["ps", "config", "run", "up"]


@pytest.mark.parametrize(
    "tag",
    [
        "v9.14.2",
        "v9.14.20",
        "9.15.0",
        "v9.15.1",
        "9.15.2",
        "9.16.0",
        "9.16.1",
        "v9.16.1",
        "9.16.2",
        "v9.16.2",
        "9.20.0",
        "9.15.100000",
        "9.100000.1",
    ],
)
def test_other_release_tags(tmp_path, tag):
    result, steps = rollback(tmp_path, "--revoke-all", tag=tag)
    assert result.returncode == 0, result.stderr
    assert steps == ["ps", "config", "run", "up"]


# docker compose config keeps a digest pin as written: tag@sha256:<64 hex>.
DIGEST = "sha256:" + hashlib.sha256(b"synthetic viewer image").hexdigest()


@pytest.mark.parametrize(
    "tag", [f"{tag}@{DIGEST}" for tag in ("9.14.2", "v9.14.2", "9.15.0", "v9.15.1", "9.16.2", "v9.16.2")]
)
def test_release_tags_pinned_by_digest(tmp_path, tag):
    result, steps = rollback(tmp_path, "--revoke-all", tag=tag)
    assert result.returncode == 0, result.stderr
    assert steps == ["ps", "config", "run", "up"]


@pytest.mark.parametrize(
    "tag",
    [
        f"9.14.1@{DIGEST}",
        f"9.15@{DIGEST}",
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


FLOATING = ["9", "v9", "9.14", "9.15", "9.16", "latest"]
# 9.9.0 is older than 9.14.2 by number and newer as text.
OUTSIDE = ["9.14.1", "v9.14.0", "9.9.0", "9.2.10", "8.20.3", "10.0.0", "v10.0.0", "19.15.0"]
MALFORMED = ["9.15.", "9..1", "9.15.1.2", "9.15.1-rc1", "9.15.x", "vv9.15.1", "9.015.1"]


@pytest.mark.parametrize("tag", FLOATING + OUTSIDE + MALFORMED)
def test_require_pinned_release(tmp_path, tag):
    result, steps = rollback(tmp_path, "--revoke-all", tag=tag)
    assert result.returncode == 1
    assert steps == ["ps", "config"]
    *_, message = result.stderr.splitlines()
    assert len(result.stderr.splitlines()) == 3
    assert message.startswith("Pin the restored viewer to one exact 9.x release, 9.14.2 or later")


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
