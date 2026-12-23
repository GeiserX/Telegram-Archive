"""Checks for HTTP API reference, edit_hide contract, and CHANGELOG (#971 #974 #987 #989 #1000 #1001 #1004)."""

import json
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
API = ROOT / "docs" / "reference" / "api.md"
UPGRADING = ROOT / "docs" / "operations" / "upgrading.md"
CHANGELOG = ROOT / "docs" / "CHANGELOG.md"

NAIVE_ISO = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?$")
BOOL_KEYS = {
    "active",
    "in_progress",
    "is_active",
    "is_deleted",
    "is_outgoing",
    "is_revoked",
    "no_download",
    "outgoing",
}


def test_api_errors_table_documents_422_list_detail():
    text = API.read_text(encoding="utf-8")
    m = re.search(r"## Errors and headers\n(.*)", text, re.S)
    assert m, "Missing ## Errors and headers"
    section = m.group(1)
    assert "| 422 |" in section
    assert "list" in section.lower()
    assert "`loc`" in section


def test_api_chats_order_and_changes_new_messages_recipe():
    text = API.read_text(encoding="utf-8")
    chats_row = [line for line in text.splitlines() if line.startswith("| `GET /api/chats` |")]
    assert chats_row
    assert "last_message_date" in chats_row[0]
    m = re.search(r"`/api/changes` lists(.*?)(?=^## |\Z)", text, re.M | re.S)
    assert m
    changes_sec = m.group(1)
    assert "does not list new messages" in changes_sec.lower() or "no new messages" in changes_sec.lower()


def test_edit_hide_stays_integer_on_message_routes():
    up = UPGRADING.read_text(encoding="utf-8")
    assert "`edit_hide` is now `true`, `false` or `null`" not in up
    assert "stays `0`, `1` or `null`" in up
    api = API.read_text(encoding="utf-8")
    line11 = [line for line in api.splitlines() if "Flags are JSON booleans" in line]
    assert line11
    assert "edit_hide" in line11[0]
    assert "`0`, `1` or `null`" in line11[0]


def test_push_subscribe_invalid_keys_in_api_and_changelog():
    assert "Invalid subscription keys" in API.read_text(encoding="utf-8")
    assert "Invalid subscription keys" in CHANGELOG.read_text(encoding="utf-8")


def _assert_first_page_total_rule(row: str) -> None:
    assert re.search(r"\btotal\b", row), f"Missing distinct total field: {row}"
    assert re.search(r"\btotal_capped\b", row), f"Missing distinct total_capped field: {row}"
    pattern = r"`total` and `total_capped` appear on the first page, `offset=0`, and are `null` after it"
    assert re.search(pattern, row), f"Missing/reversed first-page total/null rule: {row}"


def test_api_documents_total_capped_and_oidc_enabled():
    text = API.read_text(encoding="utf-8")
    search_row = [line for line in text.splitlines() if line.startswith("| `GET /api/search/messages` |")]
    tags_row = [line for line in text.splitlines() if line.startswith("| `GET /api/tags/{tag}` |")]
    for row in (search_row[0], tags_row[0]):
        _assert_first_page_total_rule(row)
    m = re.search(r"### Check the session(.*?)### ", text, re.S)
    assert m and "oidc_enabled" in m.group(1)


def test_negative_control_reversed_total_rule_fails():
    reversed_row = (
        "| `GET /api/search/messages` | `q` | "
        "`{query, total, total_capped}` (`total` and `total_capped` are `null` on `offset=0` and appear after it) |"
    )
    with pytest.raises(AssertionError, match="Missing/reversed first-page total/null rule"):
        _assert_first_page_total_rule(reversed_row)


def _walk_json(obj, bad):
    if isinstance(obj, dict):
        for k, v in obj.items():
            if k in BOOL_KEYS and type(v) is int and v in (0, 1):
                bad.append(f"int flag {k}={v}")
            _walk_json(v, bad)
    elif isinstance(obj, list):
        for item in obj:
            _walk_json(item, bad)
    elif isinstance(obj, str) and NAIVE_ISO.match(obj):
        bad.append(f"naive timestamp {obj}")


def test_api_json_examples_use_utc_z_and_booleans():
    text = API.read_text(encoding="utf-8")
    assert "`is_deleted` set to 1" not in text
    bad = []
    for block in re.findall(r"```json\n(.*?)```", text, re.S):
        for chunk in [block.strip()]:
            if not chunk.startswith("{") and not chunk.startswith("["):
                chunk = "{" + chunk + "}"
            try:
                data = json.loads(chunk)
            except json.JSONDecodeError:
                # Multi-line NDJSON blocks (e.g. WebSocket commands)
                for line in chunk.splitlines():
                    line = line.strip()
                    if line:
                        _walk_json(json.loads(line), bad)
            else:
                _walk_json(data, bad)
    assert not bad, f"Stale 9.x values in api.md JSON examples: {bad}"


def test_api_by_date_fallback_and_notifications_settings_shapes():
    text = API.read_text(encoding="utf-8")
    by_date_row = [
        line for line in text.splitlines() if line.startswith("| `GET /api/chats/{chat_ref}/messages/by-date`")
    ]
    assert by_date_row
    assert not by_date_row[0].rstrip().endswith(", or 404 |")
    assert "before that day" in by_date_row[0]
    notif_row = [line for line in text.splitlines() if line.startswith("| `GET /api/notifications/settings` |")]
    assert notif_row
    assert "reason" in notif_row[0]
