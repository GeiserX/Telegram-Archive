# SPDX-License-Identifier: GPL-3.0-or-later
"""What 9.x keeps when its listener is killed during a download that never ends.

One file starts to download, 200 other messages arrive, SIGKILL, then the next
backup. Run it from the repository root in a 9.x environment. The same steps for
v10 are in ta-cli: media/pending/killed.rs. The report goes to stdout as JSON.
"""

import argparse
import asyncio
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path
from unittest.mock import AsyncMock, patch

UPDATES = 200
SLOW = 2
LAST = SLOW + UPDATES


def item(mid):
    entry = {"id": mid, "date": "2025-08-01T09:00:00+00:00", "text": f"m{mid}"}
    if mid == SLOW:
        entry["document"] = {"id": 41, "name": "slow.bin", "hex": "616263"}
    return entry


async def listen(root):
    os.environ.update(BACKUP_PATH=str(root / "backup"), DATABASE_PATH=str(root / "archive.sqlite"))
    from telegram_archive.config import Config
    from telegram_archive.db import create_adapter
    from telegram_archive.listener import TelegramListener

    from .reference import ListenerTraffic

    class Slow(ListenerTraffic):
        async def download_media(self, message, file):
            Path(file).write_bytes(b"ab")
            (root / "half").touch()
            await asyncio.Event().wait()

    client = Slow({"owner": 101, "peer": 7, "history": []}, {})
    db = await create_adapter()
    account = await db.ensure_account(telegram_user_id=101, env_index=1, label="Replay")
    with patch.object(Config, "validate_credentials"):
        listener = TelegramListener(Config(), db, client, account_id=account)
    listener._notifier = AsyncMock()
    await listener.attach()
    # Telethon runs the handlers of each update in a task of their own.
    tasks = [asyncio.create_task(client.deliver({"kind": "new"} | item(SLOW), 1))]
    while not (root / "half").exists():
        await asyncio.sleep(0.01)
    tasks += [
        asyncio.create_task(client.deliver({"kind": "new"} | item(mid), mid)) for mid in range(SLOW + 1, LAST + 1)
    ]
    await asyncio.gather(*tasks)


def state(root):
    with closing(sqlite3.connect(f"file:{root}/archive.sqlite?mode=ro", uri=True)) as db:
        messages = db.execute("SELECT count(*) FROM messages WHERE id>=?", [SLOW]).fetchone()[0]
        media = db.execute("SELECT message_id,downloaded,file_path IS NOT NULL FROM media").fetchall()
    files = [p for p in (root / "backup" / "media").rglob("*") if p.is_file() and "avatars" not in p.parts]
    names = sorted("partial" if p.read_bytes() == b"ab" else p.name for p in files)
    return {"messages": messages, "media": media, "files": names}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--listen", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.listen:
        with patch("dotenv.load_dotenv", return_value=False):
            asyncio.run(listen(args.listen))
        return 1
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "archive"
        root.mkdir()
        fixture = Path(tmp) / "fixture.json"
        steps = [
            {"now": "2025-08-01T10:00:00+00:00", "through": SLOW - 1},
            {"now": "2025-08-01T11:00:00+00:00", "through": LAST},
        ]
        history = [item(mid) for mid in range(1, LAST + 1)]
        fixture.write_text(json.dumps({"owner": 101, "peer": 7, "history": history, "steps": steps}))

        def backup(step):
            command = [sys.executable, "-B", "-m", "rust.parity.backup.reference", "--fixture", str(fixture)]
            command += ["--step", str(step), "--root", str(root)]
            subprocess.run(command, check=True, stdout=subprocess.DEVNULL, timeout=120)

        backup(0)
        env = os.environ | {"HOME": str(root), "TZ": "UTC"}
        child = subprocess.Popen(
            [sys.executable, "-B", "-m", "rust.parity.listener.slow_file", "--listen", str(root)], env=env
        )
        try:
            started = time.monotonic()
            while time.monotonic() - started < 60 and child.poll() is None:
                if state(root)["messages"] == UPDATES + 1:
                    break
                time.sleep(0.1)
            seconds = round(time.monotonic() - started, 1)
            running = child.poll() is None
            status = Path(f"/proc/{child.pid}/status").read_text() if running else ""
        finally:
            child.kill()
            child.wait()
        peak = re.search(r"VmHWM:\s+(\d+)", status)
        report = {"running_at_the_kill": running, "seconds": seconds, "peak_kib": peak and int(peak[1])}
        report["after_the_kill"] = state(root)
        backup(1)
        report["after_the_backup"] = state(root)
        print(json.dumps(report, indent=1))
        return int(not running or report["after_the_kill"]["messages"] != UPDATES + 1)


if __name__ == "__main__":
    sys.exit(main())
