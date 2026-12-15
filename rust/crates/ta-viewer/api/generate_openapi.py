#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regenerate rust/crates/ta-viewer/api/openapi.json from the 9.x FastAPI app.

Run from repository root:
    uv run --no-sync python rust/crates/ta-viewer/api/generate_openapi.py
"""

import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
OUT = Path(__file__).resolve().with_name("openapi.json")

LOGIN_REQUEST_BODY = {
    "required": True,
    "content": {
        "application/json": {
            "schema": {
                "type": "object",
                "title": "LoginRequest",
                "properties": {
                    "username": {"type": "string", "title": "Username"},
                    "password": {"type": "string", "title": "Password"},
                },
                "required": ["username", "password"],
            }
        }
    },
}


def main() -> None:
    sys.path.insert(0, str(ROOT))
    with tempfile.TemporaryDirectory() as tmp:
        os.environ["BACKUP_PATH"] = tmp
        os.environ["SESSION_DIR"] = tmp
        os.environ["DATABASE_PATH"] = str(Path(tmp) / "telegram_backup.db")
        os.environ.pop("TRANSCRIPTION_WEBHOOK_SECRET", None)
        from telegram_archive.web.main import app

        spec = app.openapi()
    login_post = spec.get("paths", {}).get("/api/login", {}).get("post")
    if isinstance(login_post, dict) and "requestBody" not in login_post:
        login_post["requestBody"] = LOGIN_REQUEST_BODY
    OUT.write_text(
        json.dumps(spec, separators=(",", ":"), ensure_ascii=False),
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
