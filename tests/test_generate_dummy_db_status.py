"""scripts/generate_dummy_db.py leaves a demo archive that claims no live listener (#1009).

The Rust generator (ta-demo) writes only last_backup_time and cached_stats; this
Python mirror must match, so a Python-built demo does not show Live either.
"""

import os
import sqlite3
import subprocess
import sys
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest

_SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "generate_dummy_db.py"


@pytest.fixture(scope="module")
def demo_metadata(tmp_path_factory) -> dict[str, str]:
    data_dir = tmp_path_factory.mktemp("tav10test-demo")
    env = {k: v for k, v in os.environ.items() if k not in ("DATABASE_URL", "DB_TYPE", "DB_PATH", "BACKUP_PATH")}
    started = datetime.now(UTC).replace(tzinfo=None)
    subprocess.run(
        [sys.executable, str(_SCRIPT), "--data-dir", str(data_dir)],
        check=True,
        env=env,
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
