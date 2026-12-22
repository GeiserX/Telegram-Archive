"""Red-first checks for G2 round 2 Codex review findings (items 1-3, 5-7, 9-12)."""

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
UPGRADING = ROOT / "docs" / "operations" / "upgrading.md"
UNRAID = ROOT / "docs" / "getting-started" / "unraid.md"
DATABASE = ROOT / "docs" / "configuration" / "database.md"
TROUBLESHOOTING = ROOT / "docs" / "operations" / "troubleshooting.md"
API = ROOT / "docs" / "reference" / "api.md"
EXPOSING = ROOT / "docs" / "viewer" / "exposing.md"
ACCESS = ROOT / "docs" / "viewer" / "access.md"
JOURNEYS = ROOT / "docs" / "user-journeys.md"
OPENAPI = ROOT / "rust" / "crates" / "ta-viewer" / "api" / "openapi.json"
COMMANDS_RS = ROOT / "rust" / "crates" / "ta-config" / "src" / "v10" / "commands.rs"


def test_item1_no_9_14_2_only_targets_in_upgrading_unraid_database_and_cli():
    up = UPGRADING.read_text(encoding="utf-8")
    assert "Finish an interrupted import with 9.14.2" not in up

    unraid = UNRAID.read_text(encoding="utf-8")
    for bad in (
        "On 9.14.2,",
        "saved 9.14.2 templates",
        "telegram-archive-viewer:9.14.2",
        "start the 9.14.2 viewer",
    ):
        assert bad not in unraid, f"unraid.md still targets 9.14.2 alone: {bad}"
    assert "9.15.1" in unraid

    db = DATABASE.read_text(encoding="utf-8")
    for bad in (
        "Complete this move on 9.14.2",
        "from the 9.14.2 image",
        "telegram-archive:9.14.2",
    ):
        assert bad not in db, f"database.md still targets 9.14.2 alone: {bad}"
    assert "9.15.1" in db

    rs = COMMANDS_RS.read_text(encoding="utf-8")
    assert "rollback to 9.14.2)" not in rs
    assert "settings that 9.14.2\nwould not read" not in rs


def test_item2_troubleshooting_quotes_real_b1_db_type_error():
    ts = TROUBLESHOOTING.read_text(encoding="utf-8")
    expected = "error: DB_TYPE: unsupported value '<value>'. Set DB_TYPE to sqlite or postgresql, or set DATABASE_URL."
    assert expected in ts
    assert "DATABASE_URL" in ts and "precedence" in ts.lower()


def test_item3_troubleshooting_does_not_claim_9x_default_prints_help():
    ts = TROUBLESHOOTING.read_text(encoding="utf-8")
    assert "In 9.x the image's default command has no subcommand" not in ts


def test_item5_openapi_has_request_bodies_and_api_doc_matches():
    spec = json.loads(OPENAPI.read_text(encoding="utf-8"))
    with_body = sum(
        1
        for methods in spec.get("paths", {}).values()
        for op in methods.values()
        if isinstance(op, dict) and "requestBody" in op
    )
    assert with_body > 0, "Expected openapi.json to have paths with requestBody"
    api = API.read_text(encoding="utf-8")
    assert "has no request bodies" not in api
    assert "request schemas" in api.lower() or "request bodies" in api.lower()
    assert "validation-error" in api.lower() or "validation error" in api.lower()


def test_item6_oidc_public_routes_listed():
    exposing = EXPOSING.read_text(encoding="utf-8")
    api = API.read_text(encoding="utf-8")
    for route in ("/api/oidc/login", "/api/oidc/callback"):
        assert route in exposing, f"exposing.md missing {route}"
        assert route in api, f"api.md missing {route}"


def test_item7_polling_uses_after_date_and_after_id():
    api = API.read_text(encoding="utf-8")
    msg_row = [line for line in api.splitlines() if line.startswith("| `GET /api/chats/{chat_ref}/messages` |")]
    assert msg_row and "after_date" in msg_row[0]
    m = re.search(r"`/api/changes` lists(.*?)(?=^## |\Z)", api, re.M | re.S)
    assert m
    changes_sec = m.group(1)
    assert "after_date" in changes_sec
    assert "after_id" in changes_sec


def test_item9_user_journeys_has_no_editorial_instructions():
    text = JOURNEYS.read_text(encoding="utf-8")
    for bad in (
        "The lead fills these rows",
        "The lead adds the scorer output",
        "the lead adds them",
        "before this page lands",
        "Every finding below is open with status `NEEDS-FIX`",
    ):
        assert bad not in text, f"user-journeys.md still has editorial text: {bad}"


def test_item10_oidc_secret_length_states_bytes():
    for path in (ACCESS, UPGRADING):
        text = path.read_text(encoding="utf-8")
        assert "at least 32 bytes (32 ASCII characters)" in text, f"{path.name} missing 32 bytes wording"


def test_item11_upgrading_postgres_index_paragraph_is_accurate():
    up = UPGRADING.read_text(encoding="utf-8")
    para = [line for line in up.splitlines() if "ix_media_transcripts_event_at" in line]
    assert para
    line = para[0]
    assert line.count("Do not stop it") <= 1, f"Repeated 'Do not stop it': {line}"
    assert "invalid" in line.lower()
    assert "earlier" in line.lower() or "migrate" in line.lower()
