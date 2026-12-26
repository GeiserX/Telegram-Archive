"""The pages, the API reference and the command list say what 10.0 does."""

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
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
    assert "9.16.2" in unraid

    db = DATABASE.read_text(encoding="utf-8")
    for bad in (
        "Complete this move on 9.14.2",
        "from the 9.14.2 image",
        "telegram-archive:9.14.2",
    ):
        assert bad not in db, f"database.md still targets 9.14.2 alone: {bad}"
    assert "9.16.2" in db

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


def _missing_from_the_api_page(page):
    def plain(text):
        return re.sub(r"\{[^{}]*\}", "{}", text)  # `{id}` here, `{viewer_id}` in the document

    # Blank fenced examples, so a ``` line cannot pair with an inline backtick.
    page = re.sub(r"^```.*?^```", "", page, flags=re.M | re.S)
    sections = re.split(r"^## ", page, flags=re.M)
    missing = []
    for path, operations in json.loads(OPENAPI.read_text(encoding="utf-8"))["paths"].items():
        route = re.compile(re.escape(plain(path)) + r"(?![\w/{-])")
        about = "".join(section for section in sections if route.search(plain(section)))
        if not about:
            missing.append(path)
            continue
        # A table row speaks for its own route. The text of the section speaks for all of them.
        rows = [line for line in about.splitlines() if line.startswith("|")]
        own = [line for line in rows if route.search(plain(line))]
        if own:
            about = "\n".join(own + [line for line in about.splitlines() if not line.startswith("|")])
        words = set(re.findall(r"\w+", " ".join(re.findall(r"`([^`\n]+)`", about))))
        shared = operations.get("parameters", [])
        for method, operation in operations.items():
            if method != "parameters":
                for parameter in shared + operation.get("parameters", []):
                    if parameter["in"] == "query" and parameter["name"] not in words:
                        missing.append(f"{method} {path} {parameter['name']}")
    return missing


def test_api_page_names_every_path_and_query_parameter_of_the_openapi_document():
    page = API.read_text(encoding="utf-8")
    missing = _missing_from_the_api_page(page)
    assert not missing, f"docs/reference/api.md does not name: {missing}"
    # The messages route beside it names `limit` too, and must not hide the gap.
    row = next(line for line in page.splitlines() if "/messages/{message_id}/versions` |" in line)
    assert any(
        "versions limit" in gap for gap in _missing_from_the_api_page(page.replace(row, row.replace("`limit`", "")))
    )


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
