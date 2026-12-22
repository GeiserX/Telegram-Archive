"""scripts/generate_dummy_db.py leaves a demo archive that claims no live listener (#1009).

The Rust generator (ta-demo) writes only last_backup_time and cached_stats; this
Python mirror must match, so a Python-built demo does not show Live either.
"""

import hashlib
import os
import shutil
import sqlite3
import subprocess
import sys
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest

_SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "generate_dummy_db.py"


# Everything that can point the app at a database. Never hand the generator the
# reader's own: it migrates and fills whatever they name.
_SELECTORS = ("DATABASE_URL", "DATABASE_PATH", "DATABASE_DIR", "DB_TYPE", "DB_PATH", "BACKUP_PATH")


def _clean_env() -> dict[str, str]:
    return {k: v for k, v in os.environ.items() if k not in _SELECTORS}


@pytest.fixture(scope="module")
def demo_metadata(tmp_path_factory) -> dict[str, str]:
    data_dir = tmp_path_factory.mktemp("tav10test-demo")
    started = datetime.now(UTC).replace(tzinfo=None)
    subprocess.run(
        [sys.executable, str(_SCRIPT), "--data-dir", str(data_dir)],
        check=True,
        env=_clean_env(),
        timeout=900,
    )
    with sqlite3.connect(data_dir / "backups" / "telegram_backup.db") as conn:
        rows = dict(conn.execute("SELECT key, value FROM metadata").fetchall())
    rows["__started__"] = started.isoformat()
    return rows


def test_demo_archive_has_no_listener_rows(demo_metadata):
    listener = sorted(k for k in demo_metadata if k.startswith("listener_"))
    assert listener == [], f"demo archive claims a listener: {listener}"


def test_demo_last_backup_is_in_the_past(demo_metadata):
    started = datetime.fromisoformat(demo_metadata["__started__"])
    stamp = datetime.fromisoformat(demo_metadata["last_backup_time"].removesuffix("Z"))
    assert stamp < started
    assert started - stamp < timedelta(hours=1)


def test_demo_archive_keeps_cached_stats(demo_metadata):
    assert "cached_stats" in demo_metadata


def _real_archive(folder: Path) -> Path:
    folder.mkdir()
    path = folder / "telegram_backup.db"
    with sqlite3.connect(path) as conn:
        conn.execute("CREATE TABLE kept (value TEXT)")
        conn.execute("INSERT INTO kept VALUES ('synthetic archive')")
    conn.close()
    return path


@pytest.mark.parametrize("source", ["environment", "dotenv"])
@pytest.mark.parametrize("selector", ["DATABASE_URL", "DATABASE_PATH", "DATABASE_DIR"])
def test_the_generator_never_touches_the_selected_archive(tmp_path, selector, source):
    # These names win over DB_PATH in the app and in the migrations, and the app
    # reads the .env file beside the package too.
    real = _real_archive(tmp_path / "real")
    before = hashlib.sha256(real.read_bytes()).hexdigest()
    value = {"DATABASE_URL": f"sqlite:///{real}", "DATABASE_PATH": str(real), "DATABASE_DIR": str(real.parent)}[
        selector
    ]
    env = _clean_env()
    script = _SCRIPT
    if source == "environment":
        env[selector] = value
    else:
        # A checkout of its own: the script, the package and a .env.
        checkout = tmp_path / "checkout"
        (checkout / "scripts").mkdir(parents=True)
        script = Path(shutil.copy(_SCRIPT, checkout / "scripts"))
        (checkout / "telegram_archive").symlink_to(_SCRIPT.parent.parent / "telegram_archive")
        (checkout / ".env").write_text(f"{selector}={value}\n")
    result = subprocess.run(
        [sys.executable, str(script), "--data-dir", str(tmp_path / "demo")],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=900,
    )
    assert hashlib.sha256(real.read_bytes()).hexdigest() == before, f"{selector}: the selected archive was changed"
    assert sorted(p.name for p in real.parent.iterdir()) == [real.name]
    assert result.returncode == 0, result.stderr[-2000:]
    with sqlite3.connect(tmp_path / "demo" / "backups" / "telegram_backup.db") as conn:
        assert conn.execute("SELECT count(*) FROM messages").fetchone()[0] > 0


def test_the_generator_refuses_a_path_the_app_reads_differently(tmp_path):
    # SQLAlchemy ends the path of a database URL at "?", so the app would open
    # <tmp>/de and not the demo folder.
    demo = tmp_path / "de?mo"
    result = subprocess.run(
        [sys.executable, str(_SCRIPT), "--data-dir", str(demo)],
        env=_clean_env(),
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=900,
    )
    assert result.returncode != 0
    assert "refusing" in result.stderr, result.stderr[-2000:]
    assert not (tmp_path / "de").exists(), "the app wrote outside the demo folder"
