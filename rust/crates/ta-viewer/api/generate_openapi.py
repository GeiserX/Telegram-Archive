#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regenerate rust/crates/ta-viewer/api/openapi.json from the 9.x FastAPI app.

Create rust/crates/ta-viewer/api/ in a checkout of tag v9.16.2 and copy this file
there. Run it from the root of that checkout:
    uv run --locked python rust/crates/ta-viewer/api/generate_openapi.py
Copy the new openapi.json back and keep the title and version it has here.
"""

import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
OUT = Path(__file__).resolve().with_name("openapi.json")


def _json_body(schema: dict, *, required: bool = True) -> dict:
    return {"required": required, "content": {"application/json": {"schema": schema}}}


LOGIN_REQUEST_BODY = _json_body(
    {
        "type": "object",
        "title": "LoginRequest",
        "properties": {
            "username": {"type": "string", "title": "Username"},
            "password": {"type": "string", "title": "Password"},
        },
        "required": ["username", "password"],
    }
)

REQUEST_BODIES: dict[tuple[str, str], dict] = {
    ("/api/login", "post"): LOGIN_REQUEST_BODY,
    ("/auth/token", "post"): _json_body(
        {
            "type": "object",
            "title": "TokenAuthRequest",
            "properties": {"token": {"type": "string", "title": "Token"}},
            "required": ["token"],
        }
    ),
    ("/api/push/subscribe", "post"): _json_body(
        {
            "type": "object",
            "title": "PushSubscribeRequest",
            "properties": {
                "endpoint": {"type": "string", "title": "Endpoint"},
                "keys": {
                    "type": "object",
                    "title": "PushSubscriptionKeys",
                    "properties": {
                        "p256dh": {"type": "string", "title": "P256dh"},
                        "auth": {"type": "string", "title": "Auth"},
                    },
                    "required": ["p256dh", "auth"],
                },
                "chat_ref": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "title": "Chat Ref",
                },
            },
            "required": ["endpoint", "keys"],
        }
    ),
    ("/api/push/unsubscribe", "post"): _json_body(
        {
            "type": "object",
            "title": "PushUnsubscribeRequest",
            "properties": {"endpoint": {"type": "string", "title": "Endpoint"}},
            "required": ["endpoint"],
        }
    ),
    ("/internal/push", "post"): _json_body(
        {
            "type": "object",
            "title": "InternalPushRequest",
            "properties": {"chat_id": {"type": "integer", "title": "Chat Id"}},
            "additionalProperties": True,
        }
    ),
    ("/api/admin/viewers", "post"): _json_body(
        {
            "type": "object",
            "title": "CreateViewerRequest",
            "properties": {
                "username": {"type": "string", "title": "Username"},
                "password": {"type": "string", "title": "Password"},
                "allowed_accounts": {
                    "anyOf": [{"type": "array", "items": {"type": "integer"}}, {"type": "null"}],
                    "title": "Allowed Accounts",
                },
                "allowed_chat_refs": {
                    "anyOf": [{"type": "array", "items": {"type": "string"}}, {"type": "null"}],
                    "title": "Allowed Chat Refs",
                },
                "is_active": {"type": "boolean", "title": "Is Active"},
                "no_download": {"type": "boolean", "title": "No Download"},
            },
            "required": ["username", "password"],
        }
    ),
    ("/api/admin/viewers/{viewer_id}", "put"): _json_body(
        {
            "type": "object",
            "title": "UpdateViewerRequest",
            "properties": {
                "password": {"type": "string", "title": "Password"},
                "allowed_accounts": {
                    "anyOf": [{"type": "array", "items": {"type": "integer"}}, {"type": "null"}],
                    "title": "Allowed Accounts",
                },
                "allowed_chat_refs": {
                    "anyOf": [{"type": "array", "items": {"type": "string"}}, {"type": "null"}],
                    "title": "Allowed Chat Refs",
                },
                "is_active": {"type": "boolean", "title": "Is Active"},
                "no_download": {"type": "boolean", "title": "No Download"},
            },
        }
    ),
    ("/api/admin/tokens", "post"): _json_body(
        {
            "type": "object",
            "title": "CreateTokenRequest",
            "properties": {
                "allowed_chat_refs": {
                    "type": "array",
                    "items": {"type": "string"},
                    "title": "Allowed Chat Refs",
                },
                "label": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Label"},
                "no_download": {"type": "boolean", "title": "No Download"},
                "expires_at": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "title": "Expires At",
                },
            },
            "required": ["allowed_chat_refs"],
        }
    ),
    ("/api/admin/tokens/{token_id}", "put"): _json_body(
        {
            "type": "object",
            "title": "UpdateTokenRequest",
            "properties": {
                "label": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Label"},
                "allowed_chat_refs": {
                    "type": "array",
                    "items": {"type": "string"},
                    "title": "Allowed Chat Refs",
                },
                "is_revoked": {"type": "boolean", "title": "Is Revoked"},
                "no_download": {"type": "boolean", "title": "No Download"},
            },
        }
    ),
    ("/api/admin/sessions/end-all", "post"): _json_body(
        {
            "type": "object",
            "title": "EndAllSessionsRequest",
            "description": "Optional JSON alternative to the keep_current query parameter.",
            "properties": {"keep_current": {"type": "boolean", "title": "Keep Current"}},
        },
        required=False,
    ),
    ("/api/admin/settings/{key}", "put"): _json_body(
        {
            "type": "object",
            "title": "SetSettingRequest",
            "properties": {"value": {"title": "Value"}},
            "required": ["value"],
        }
    ),
}


def apply_request_bodies(spec: dict) -> None:
    paths = spec.get("paths", {})
    for (route, method), body in REQUEST_BODIES.items():
        op = paths.get(route, {}).get(method)
        if isinstance(op, dict) and "requestBody" not in op:
            op["requestBody"] = body


def apply_v10_viewer_contracts(spec: dict) -> None:
    """Document the Rust v10 viewer additions (folder references, symmetric cursors) alongside the 9.x routes."""
    info = spec.get("info")
    if isinstance(info, dict):
        import tomllib
        from pathlib import Path

        manifest = Path(__file__).resolve().parents[4] / "pyproject.toml"
        version = tomllib.loads(manifest.read_text(encoding="utf-8"))["project"]["version"]
        info["version"] = version
    paths = spec.get("paths", {})
    chats = paths.get("/api/chats", {}).get("get", {})
    params = chats.setdefault("parameters", [])
    if not any(p.get("name") == "folder" for p in params):
        params.insert(
            next((i for i, p in enumerate(params) if p.get("name") == "viewer_auth"), len(params)),
            {
                "name": "folder",
                "in": "query",
                "required": False,
                "description": "Opaque account-qualified folder reference. Prefer this over folder_id.",
                "schema": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "Folder"},
            },
        )
    if not any(p.get("name") == "folder_account_id" for p in params):
        index = next((i for i, p in enumerate(params) if p.get("name") == "folder"), len(params))
        params.insert(
            index,
            {
                "name": "folder_account_id",
                "in": "query",
                "required": False,
                "description": "Legacy account id paired with folder_id.",
                "schema": {"anyOf": [{"type": "integer"}, {"type": "null"}], "title": "Folder Account Id"},
            },
        )
    chats["description"] = (
        chats.get("description", "")
        + "\n\nv10 also accepts the opaque folder reference `folder`; `folder_id` remains for legacy clients."
    )
    folders = paths.get("/api/folders", {}).get("get", {})
    folders["description"] = (
        folders.get("description", "")
        + "\n\nv10 returns an opaque `ref` for each account-qualified folder. The numeric `id` is retained for legacy clients."
    )
    folder_response = folders.get("responses", {}).get("200", {})
    folder_schema = folder_response.get("content", {}).get("application/json", {}).get("schema")
    if folder_schema == {}:
        folder_response.setdefault("content", {}).setdefault("application/json", {})["schema"] = {
            "type": "object",
            "required": ["folders"],
            "properties": {
                "folders": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["ref", "id", "title", "sort_order", "chat_count"],
                        "properties": {
                            "ref": {"type": "string", "description": "Opaque account-qualified folder reference."},
                            "id": {"type": "integer"},
                            "title": {"type": "string"},
                            "emoticon": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                            "sort_order": {"type": "integer"},
                            "chat_count": {"type": "integer"},
                        },
                    },
                },
            },
        }
    messages = paths.get("/api/chats/{chat_ref}/messages", {}).get("get", {})
    params = messages.setdefault("parameters", [])
    if not any(p.get("name") == "after_date" for p in params):
        index = next((i for i, p in enumerate(params) if p.get("name") == "after_id"), len(params))
        params.insert(
            index,
            {
                "name": "after_date",
                "in": "query",
                "required": False,
                "description": "UTC date paired with after_id for a symmetric date-and-id cursor.",
                "schema": {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "After Date"},
            },
        )
    messages["description"] = (
        messages.get("description", "")
        + "\n\nv10 clients should pair before_date with before_id and after_date with after_id. Jump windows use the same date-and-id ordering in both directions."
    )


def main() -> None:
    sys.path.insert(0, str(ROOT))
    with tempfile.TemporaryDirectory() as tmp:
        os.environ["BACKUP_PATH"] = tmp
        os.environ["SESSION_DIR"] = tmp
        os.environ["DATABASE_PATH"] = str(Path(tmp) / "telegram_backup.db")
        os.environ.pop("TRANSCRIPTION_WEBHOOK_SECRET", None)
        from telegram_archive.web.main import app

        spec = app.openapi()
    apply_request_bodies(spec)
    apply_v10_viewer_contracts(spec)
    OUT.write_text(
        json.dumps(spec, separators=(",", ":"), ensure_ascii=False),
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
