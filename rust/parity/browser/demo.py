# SPDX-License-Identifier: GPL-3.0-or-later
"""Start an isolated viewer on a copy of the generated demo and capture its dark UI."""

import json
import os
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path

if len(sys.argv) < 4:
    raise SystemExit("usage: demo.py DEMO_DIR SCREENSHOTS VIEWER [ARGS ...]")
here = Path(__file__).resolve().parent
source = Path(sys.argv[1]).resolve()
out = Path(sys.argv[2]).resolve()
out.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory() as tmp:
    tmp = Path(tmp)
    data = shutil.copytree(source / "backups", tmp / "backups")
    path = data / "telegram_backup.db"
    with closing(sqlite3.connect(path)) as db:
        # Give the copied chat one pending row without changing the demo itself.
        inserted = db.execute(
            """INSERT INTO media(account_id,id,chat_id,message_id,type,downloaded)
               SELECT m.account_id,'synthetic-pending',m.chat_id,m.id,'document',0
               FROM messages m JOIN chats c ON (c.account_id,c.id)=(m.account_id,m.chat_id)
               WHERE c.title='Weekend Hikers' AND NOT EXISTS (SELECT 1 FROM media md WHERE (md.account_id,md.chat_id,md.message_id)=(m.account_id,m.chat_id,m.id))
               ORDER BY m.date DESC,m.id DESC LIMIT 1"""
        )
        assert inserted.rowcount == 1
        db.commit()
        urls = {}
        for kind, tag in [("video", "video"), ("voice", "audio")]:
            ref, mid = db.execute(
                "SELECT c.ref, m.message_id FROM media m JOIN chats c ON (m.account_id,m.chat_id)=(c.account_id,c.id) WHERE m.type=? AND m.downloaded=1 ORDER BY m.message_id LIMIT 1",
                (kind,),
            ).fetchone()
            urls[tag] = f"/media/{ref}/{mid}_{kind}"
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    env = dict(
        HOME=str(tmp),
        PATH=os.environ["PATH"],
        BACKUP_PATH=str(data),
        DATABASE_PATH=str(path),
        SESSION_DIR=str(tmp / "sessions"),
        VIEWER_USERNAME="demo-admin",
        VIEWER_PASSWORD=secrets.token_hex(24),
        VIEWER_HOST="127.0.0.1",
        VIEWER_PORT=str(port),
        VIEWER_DEFAULT_THEME="night",
        PUSH_NOTIFICATIONS="off",
        TZ="UTC",
        PYTHON_DOTENV_DISABLED="1",
    )
    proc = subprocess.Popen(sys.argv[3:], env=env)
    try:
        for _ in range(180):
            if proc.poll() is not None:
                raise RuntimeError("viewer failed to start")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                    break
            except OSError:
                time.sleep(0.25)
        else:
            raise TimeoutError("viewer readiness")
        subprocess.run(
            ["node", str(here / "demo.mjs")],
            env=dict(
                PATH=os.environ["PATH"],
                HOME=str(tmp),
                CHROME_CHANNEL=os.getenv("CHROME_CHANNEL", ""),
                PLAYWRIGHT_BROWSERS_PATH=os.getenv("PLAYWRIGHT_BROWSERS_PATH", ""),
                BASE=f"http://127.0.0.1:{port}",
                USERNAME=env["VIEWER_USERNAME"],
                PASSWORD=env["VIEWER_PASSWORD"],
                OUTPUT=str(out),
                MEDIA=json.dumps(urls),
            ),
            check=True,
            timeout=200,
        )
        if proc.poll() is not None:
            raise RuntimeError(f"viewer exited before teardown ({proc.returncode})")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
