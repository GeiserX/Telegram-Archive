# SPDX-License-Identifier: GPL-3.0-or-later
"""The one named v10 difference in viewer payloads: explicit timestamps, booleans and ids.

v10 writes every API timestamp in UTC with a ``Z``, every API boolean as a JSON
boolean, and a 64-bit Telegram id as a string of digits. 9.14.2 wrote most timestamps
with no offset, one in the backup's local time, many booleans as ``0`` or ``1``, and
``avatar_photo_id`` as a JSON number that a browser rounds. This module maps a 9.14.2 (Python) payload to the
payload v10 must send, so the differential harness compares Python and Rust with this
one difference named and nothing else relaxed.

Only the fields listed in ``ROUTES`` and ``FRAMES`` change. Every other key, value,
type, null and list order passes through untouched. A listed field that holds a value
of an unexpected type raises ``ShapeError`` with its path, so a surprise is reported,
never smoothed over. Nulls stay null and absent keys stay absent.

Canonical v10 timestamp: ``YYYY-MM-DDTHH:MM:SS[.ffffff]Z``. The fraction has six
digits and appears only when the microseconds are not zero, as Python's
``isoformat()`` writes it. Precision below a microsecond is cut, never rounded.
"""

import copy
import json
import re
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta, tzinfo
from zoneinfo import ZoneInfo

DIFFERENCE = "v10-api-types"

# Field kinds.
UTC_TIME = "utc-time"  # naive values are UTC; an offset is converted to UTC
LOCAL_TIME = "local-time"  # naive values are in the backup's time zone (backup_tz)
BOOLEAN = "boolean"  # 0 or 1 becomes false or true; a boolean stays as it is
ID_STRING = "id-string"  # an integer becomes its decimal digits; a string of digits stays

# Path steps: a key name, ``ITEMS`` for every element of a list, ``VALUES`` for every
# value of an object whose keys are data (custom emoji ids).
ITEMS = "[]"
VALUES = "{}"


class ShapeError(ValueError):
    """A listed field held a value v10 has no rule for."""


@dataclass(frozen=True)
class Field:
    path: tuple[str, ...]
    kind: str

    @property
    def label(self) -> str:
        out = ""
        for step in self.path:
            out += step if step in (ITEMS, VALUES) else ("." if out else "") + step
        return out


_PART = re.compile(r"([^\[\]{}]*)((?:\[\]|\{\})*)")


def _steps(name: str) -> tuple[str, ...]:
    """``chats[].preview.date`` as ("chats", "[]", "preview", "date")."""
    steps = []
    for part in name.split("."):
        match = _PART.fullmatch(part)
        if match is None or not part:
            raise ValueError(f"bad field name {name!r}")
        key, markers = match.groups()
        if key:
            steps.append(key)
        steps.extend(markers[i : i + 2] for i in range(0, len(markers), 2))
    return tuple(steps)


def _fields(kind: str, *names: str) -> tuple[Field, ...]:
    return tuple(Field(_steps(name), kind) for name in names)


def _under(prefix: str, fields: tuple[Field, ...]) -> tuple[Field, ...]:
    head = _steps(prefix)
    return tuple(Field(head + field.path, field.kind) for field in fields)


TRANSCRIPT_VIEW = _fields(UTC_TIME, "requested_at", "completed_at")
TRANSCRIPT_ROW = _fields(UTC_TIME, "requested_at", "completed_at", "created_at", "job_stored_at") + _fields(
    BOOLEAN, "diarize"
)
MEDIA = (
    _fields(BOOLEAN, "downloaded", "no_download")
    + _under("transcripts[]", TRANSCRIPT_VIEW)
    + _under("transcript", TRANSCRIPT_VIEW)
)
SNAPSHOT = _fields(UTC_TIME, "observed_at") + _fields(BOOLEAN, "differs_from_first")
# One message as the messages, pinned and by-date routes and the new_message frame give it.
MESSAGE = (
    _fields(
        UTC_TIME,
        "date",
        "edit_date",
        "created_at",
        "deleted_at",
        "sender_account_deleted_at",
    )
    + _fields(
        BOOLEAN,
        "is_outgoing",
        "is_pinned",
        "is_deleted",
        "text_may_be_truncated",
    )
    + _under("media", MEDIA)
    + _fields(UTC_TIME, "removed_reactions[].removed_at", "removed_reactions[].back_at")
    + _fields(UTC_TIME, "reaction_history[].observed_at")
    + _under("snapshots.poll", SNAPSHOT)
    + _under("snapshots.preview", SNAPSHOT)
)
CHAT_ROW = (
    _fields(UTC_TIME, "account_deleted_at", "created_at", "updated_at", "last_message_date")
    + _fields(BOOLEAN, "is_forum", "is_archived")
    + _fields(ID_STRING, "avatar_photo_id")
)
VERSION = (
    _fields(UTC_TIME, "date", "captured_at")
    + _fields(BOOLEAN, "media_only")
    + _fields(BOOLEAN, "media[].downloaded", "media[].no_download")
    + _fields(UTC_TIME, "media[].first_seen", "media[].date", "media[].captured_at")
)
LISTENER = _fields(LOCAL_TIME, "active_since") + _fields(UTC_TIME, "last_update_at", "last_rate_limit_at")

CHAT = "/api/chats/{chat_ref}"

# (method, route template) -> the fields that change or must already be booleans.
ROUTES: dict[tuple[str, str], tuple[Field, ...]] = {
    ("GET", "/api/auth/check"): _fields(
        BOOLEAN,
        "authenticated",
        "auth_required",
        "no_download",
        "proxy_auth",
        "setup_required",
        "oidc_enabled",
    ),
    ("POST", "/api/login"): _fields(BOOLEAN, "success"),
    ("POST", "/api/logout"): _fields(BOOLEAN, "success"),
    ("POST", "/auth/token"): _fields(BOOLEAN, "success", "no_download"),
    ("GET", "/api/stats"): _fields(UTC_TIME, "stats_calculated_at", "last_backup_time")
    + _fields(LOCAL_TIME, "listener_active_since")
    + _fields(
        BOOLEAN,
        "show_stats",
        "listener_active",
        "backup_in_progress",
        "push_enabled",
        "enable_notifications",
    ),
    ("GET", "/api/status"): _fields(UTC_TIME, "backup.last_run", "stats_calculated_at")
    + _fields(BOOLEAN, "backup.in_progress", "listeners[].active")
    + _under("listeners[]", LISTENER),
    ("GET", "/api/chats"): _under("chats[]", CHAT_ROW)
    + _fields(UTC_TIME, "chats[].preview.date")
    + _fields(BOOLEAN, "chats[].preview.outgoing", "has_more"),
    ("GET", CHAT): CHAT_ROW,
    ("GET", CHAT + "/messages"): _under("[]", MESSAGE),
    ("GET", CHAT + "/pinned"): _under("[]", MESSAGE),
    ("GET", CHAT + "/messages/by-date"): MESSAGE,
    ("GET", CHAT + "/messages/{message_id}/versions"): _under("[]", VERSION),
    ("GET", CHAT + "/topics"): _fields(UTC_TIME, "topics[].date", "topics[].last_message_date")
    + _fields(BOOLEAN, "topics[].is_closed", "topics[].is_pinned", "topics[].is_hidden"),
    ("GET", CHAT + "/stats"): _fields(UTC_TIME, "first_message_date", "last_message_date"),
    ("GET", CHAT + "/avatars"): _fields(UTC_TIME, "[].seen_at") + _fields(BOOLEAN, "[].available"),
    ("GET", CHAT + "/media"): _fields(UTC_TIME, "items[].message_date", "items[].deleted_at")
    + _fields(BOOLEAN, "items[].is_deleted", "has_more")
    + _under("items[]", MEDIA),
    ("GET", "/api/search/messages"): _fields(UTC_TIME, "results[].date", "results[].chat.account_deleted_at")
    + _fields(
        BOOLEAN,
        "results[].is_deleted",
        "results[].chat.is_forum",
        "has_more",
        "indexed",
        "total_capped",
    ),
    ("GET", "/api/tags/{tag}"): _fields(UTC_TIME, "results[].date")
    + _fields(BOOLEAN, "results[].is_outgoing", "has_more", "truncated", "total_capped"),
    ("GET", "/api/changes"): _fields(UTC_TIME, "changes[].date", "next_before"),
    ("GET", "/api/custom-emoji"): _fields(BOOLEAN, "{}.text_color", "{}.ready"),
    ("GET", "/api/transcription/status"): _fields(BOOLEAN, "enabled", "configured"),
    ("GET", "/api/media/{media_id}/transcripts"): _under("[]", TRANSCRIPT_ROW),
    ("POST", "/api/media/{media_id}/transcripts"): TRANSCRIPT_ROW,
    ("GET", CHAT + "/media/{media_key}/transcripts"): _under("[]", TRANSCRIPT_VIEW),
    ("POST", CHAT + "/media/{media_key}/transcripts"): TRANSCRIPT_VIEW,
    ("POST", "/media/open/{chat_ref}/{media_key}"): _fields(BOOLEAN, "ok"),
    ("POST", "/media/open-path/{chat_ref}/{media_key}"): _fields(BOOLEAN, "ok"),
    ("GET", "/api/push/config"): _fields(BOOLEAN, "enabled"),
    ("GET", "/api/notifications/settings"): _fields(BOOLEAN, "enabled"),
    ("GET", "/api/admin/viewers"): _fields(UTC_TIME, "viewers[].created_at", "viewers[].updated_at")
    + _fields(BOOLEAN, "viewers[].is_active", "viewers[].no_download"),
    ("POST", "/api/admin/viewers"): _fields(BOOLEAN, "is_active", "no_download"),
    ("PUT", "/api/admin/viewers/{viewer_id}"): _fields(BOOLEAN, "is_active"),
    ("DELETE", "/api/admin/viewers/{viewer_id}"): _fields(BOOLEAN, "success"),
    ("GET", "/api/admin/chats"): _fields(UTC_TIME, "chats[].account_deleted_at"),
    ("GET", "/api/admin/audit"): _fields(UTC_TIME, "logs[].created_at"),
    ("GET", "/api/admin/tokens"): _fields(
        UTC_TIME, "tokens[].expires_at", "tokens[].last_used_at", "tokens[].created_at"
    )
    + _fields(BOOLEAN, "tokens[].is_revoked", "tokens[].no_download"),
    ("POST", "/api/admin/tokens"): _fields(UTC_TIME, "expires_at", "created_at") + _fields(BOOLEAN, "no_download"),
    ("PUT", "/api/admin/tokens/{token_id}"): _fields(UTC_TIME, "expires_at")
    + _fields(BOOLEAN, "is_revoked", "no_download"),
    ("DELETE", "/api/admin/tokens/{token_id}"): _fields(BOOLEAN, "success"),
    ("POST", "/api/admin/sessions/end-all"): _fields(BOOLEAN, "success", "current_session_ended"),
}

# WebSocket event frame type -> the fields that change. Control frames have none.
FRAMES: dict[str, tuple[Field, ...]] = {
    "new_message": _under("message", MESSAGE),
    "edit": _fields(UTC_TIME, "edit_date") + _fields(BOOLEAN, "edit_hide") + _under("media", MEDIA),
    "delete": _fields(UTC_TIME, "deleted_at"),
    "pin": _fields(BOOLEAN, "pinned"),
}

# Left as 9.14.2 wrote them, on purpose. Listed so the doc and the tests can check it.
UNCHANGED = (
    "raw_data and every key inside it (stored Telegram data)",
    "GET /api/chats/{chat_ref}/export, both formats (a file format shared with the export command)",
    "calendar dates (YYYY-MM-DD) such as messages/dates and query parameters echoed back",
    "counts and ids that only look like flags (version_count, use_count, reaction_history_omitted)",
)

_TIME = re.compile(r"(\d{4}-\d{2}-\d{2})[T ](\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?(Z|[+-]\d{2}:\d{2})?")
_SEGMENT = re.compile(r"\{[^/{}]+\}")


def canonical_time(value: datetime) -> str:
    """An aware datetime in the one v10 form."""
    if value.tzinfo is None:
        raise ShapeError("canonical_time needs an aware datetime")
    value = value.astimezone(UTC)
    text = value.strftime("%Y-%m-%dT%H:%M:%S")
    if value.microsecond:
        text += f".{value.microsecond:06d}"
    return text + "Z"


def _time(value, kind: str, zone: tzinfo, label: str):
    if value is None:
        return None
    if not isinstance(value, str):
        raise ShapeError(f"{label}: expected a timestamp string, found {type(value).__name__}")
    match = _TIME.fullmatch(value)
    if match is None:
        raise ShapeError(f"{label}: not an ISO 8601 timestamp")
    day, clock, fraction, offset = match.groups()
    micro = int((fraction or "0")[:6].ljust(6, "0"))
    try:
        parsed = datetime.fromisoformat(f"{day}T{clock}").replace(microsecond=micro)
    except ValueError as error:
        raise ShapeError(f"{label}: not a valid date and time") from error
    if offset == "Z":
        parsed = parsed.replace(tzinfo=UTC)
    elif offset is not None:
        sign = 1 if offset[0] == "+" else -1
        hours, minutes = int(offset[1:3]), int(offset[4:6])
        parsed = (parsed - sign * timedelta(hours=hours, minutes=minutes)).replace(tzinfo=UTC)
    elif kind == LOCAL_TIME:
        parsed = parsed.replace(tzinfo=zone)
    else:
        parsed = parsed.replace(tzinfo=UTC)
    return canonical_time(parsed)


def _boolean(value, label: str):
    if value is None or isinstance(value, bool):
        return value
    if isinstance(value, int) and value in (0, 1):
        return bool(value)
    raise ShapeError(f"{label}: expected 0, 1 or a boolean, found {value!r:.40}")


_DECIMAL = re.compile(r"-?[0-9]+")


def _id_string(value, label: str):
    if value is None:
        return value
    if isinstance(value, int) and not isinstance(value, bool):
        return str(value)
    if isinstance(value, str) and _DECIMAL.fullmatch(value):
        return value
    raise ShapeError(f"{label}: expected an integer or a string of digits, found {value!r:.40}")


def _apply(node, field: Field, steps: tuple[str, ...], zone: tzinfo, where: str):
    step, rest = steps[0], steps[1:]
    if step in (ITEMS, VALUES):
        if node is None:
            return
        wanted = list if step == ITEMS else dict
        if not isinstance(node, wanted):
            raise ShapeError(f"{where}: expected {wanted.__name__}, found {type(node).__name__}")
        keys = range(len(node)) if step == ITEMS else list(node)
        for key in keys:
            child = f"{where}[{key}]" if step == ITEMS else f"{where}.{key}"
            if rest:
                _apply(node[key], field, rest, zone, child)
            else:
                node[key] = _convert(node[key], field.kind, zone, child)
        return
    if node is None:
        return
    if not isinstance(node, dict):
        raise ShapeError(f"{where}: expected an object, found {type(node).__name__}")
    if step not in node:
        return
    child = f"{where}.{step}"
    if rest:
        _apply(node[step], field, rest, zone, child)
    else:
        node[step] = _convert(node[step], field.kind, zone, child)


def _convert(value, kind: str, zone: tzinfo, label: str):
    if kind == BOOLEAN:
        return _boolean(value, label)
    if kind == ID_STRING:
        return _id_string(value, label)
    return _time(value, kind, zone, label)


def _route(method: str, path: str) -> tuple[Field, ...] | None:
    path = path.partition("?")[0]
    key = (method.upper(), path)
    if key in ROUTES:
        return ROUTES[key]
    best = None
    for (route_method, template), fields in ROUTES.items():
        if route_method != key[0]:
            continue
        pattern = "".join(
            "[^/]+" if _SEGMENT.fullmatch(piece) else re.escape(piece) for piece in re.split(r"(\{[^/{}]+\})", template)
        )
        if re.fullmatch(pattern, path):
            literal = len(_SEGMENT.sub("", template))
            if best is None or literal > best[0]:
                best = (literal, fields)
    return best[1] if best else None


def _map(payload, fields: tuple[Field, ...], backup_tz: str):
    zone = UTC if backup_tz == "UTC" else ZoneInfo(backup_tz)
    result = copy.deepcopy(payload)
    if not fields or not isinstance(result, (dict, list)):
        return result
    for field in fields:
        _apply(result, field, field.path, zone, "$")
    return result


def expected_v10(
    method: str,
    path: str,
    payload: object,
    *,
    status: int = 200,
    backup_tz: str = "UTC",
) -> object:
    """The payload v10 must answer where 9.14.2 answered ``payload``.

    ``path`` is a route template (``/api/chats/{chat_ref}``) or a concrete path; a
    query string is ignored. ``method`` ``WS`` maps a WebSocket frame. A non-2xx
    ``status`` and a route with no listed fields return an unchanged copy.
    ``backup_tz`` is the IANA zone the 9.x backup wrote ``active_since`` in.
    """
    if method.upper() == "WS":
        return expected_v10_frame(payload, backup_tz=backup_tz)
    if not 200 <= status < 300:
        return copy.deepcopy(payload)
    return _map(payload, _route(method, path) or (), backup_tz)


# Fields v10 adds to a 9.14.2 answer. 9.14.2 cannot say the value, so the candidate's
# value is expected when it passes its check; the upgrade comparison still compares the
# Python copy with the Rust copy exactly. Both harnesses read this one table.
OPAQUE_REF = re.compile(r"[A-Za-z0-9_-]{22}")


def listed_account(value, accounts: set[int]) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value in accounts


def opaque_ref(value, accounts: set[int]) -> bool:
    return isinstance(value, str) and OPAQUE_REF.fullmatch(value) is not None


# Route -> (list field, object inside each row or None for the row itself, {key that
# object gains in v10: the check the candidate's value must pass}).
# Ledger row 103: each folder names its account so two accounts' folder 2 stay apart,
# first as account_id (F047), then as an opaque ref (#882).
# Ledger row 110: each search hit names the account of its chat (#996).
V10_ADDED = {
    "/api/folders": ("folders", None, {"account_id": listed_account, "ref": opaque_ref}),
    "/api/search/messages": ("results", "chat", {"account_id": listed_account}),
}


def listed_accounts(answer) -> set[int]:
    """The account ids one ``/api/accounts`` answer lists (``{"accounts": [...]}``)."""
    rows = answer.get("body") if isinstance(answer, dict) else None
    if isinstance(rows, dict):
        rows = rows.get("accounts")
    if not isinstance(rows, list):
        return set()
    return {
        row["id"]
        for row in rows
        if isinstance(row, dict) and isinstance(row.get("id"), int) and not isinstance(row["id"], bool)
    }


def expect_v10_added(url: str, expected: dict, candidate: dict, accounts: set[int]) -> dict:
    """``expected`` with each v10-added key whose candidate value passes its check."""
    route = V10_ADDED.get(url.partition("?")[0])
    if route is None or expected.get("status") != 200 or candidate.get("status") != 200:
        return expected
    field_name, inner, keys = route
    body, theirs = expected.get("body"), candidate.get("body")
    if not isinstance(body, dict) or not isinstance(theirs, dict):
        return expected
    rows, their_rows = body.get(field_name), theirs.get(field_name)
    if not isinstance(rows, list) or not isinstance(their_rows, list) or len(rows) != len(their_rows):
        return expected
    updated = copy.deepcopy(body)
    for row, their_row in zip(updated[field_name], their_rows, strict=True):
        if inner is not None:
            row = row.get(inner) if isinstance(row, dict) else None
            their_row = their_row.get(inner) if isinstance(their_row, dict) else None
        if not isinstance(row, dict) or not isinstance(their_row, dict):
            continue
        for key, valid in keys.items():
            if key not in row and key in their_row and valid(their_row[key], accounts):
                row[key] = their_row[key]
    result = {**expected, "body": updated}
    headers = expected.get("headers", {})
    if "content-length" in headers:
        (length,) = headers["content-length"]
        result["headers"] = {**headers, "content-length": [str(int(length) + _json_size(updated) - _json_size(body))]}
    return result


def expected_v10_frame(frame: object, *, backup_tz: str = "UTC") -> object:
    """The WebSocket frame v10 must send where 9.14.2 sent ``frame``."""
    kind = frame.get("type") if isinstance(frame, dict) else None
    return _map(frame, FRAMES.get(kind, ()), backup_tz)


def manifest() -> list[tuple[str, str, str, str]]:
    """Every listed field as (method, route or frame, field, kind), in a stable order."""
    rows = [(method, route, field.label, field.kind) for (method, route), fields in ROUTES.items() for field in fields]
    rows += [
        ("WS", f"/ws/updates {kind}", field.label, field.kind) for kind, fields in FRAMES.items() for field in fields
    ]
    return rows


def _load_openapi_generator():
    import importlib.util
    from pathlib import Path

    script = Path(__file__).resolve().parents[2] / "crates/ta-viewer/api/generate_openapi.py"
    spec = importlib.util.spec_from_file_location("_ta_generate_openapi", script)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_OPENAPI_GENERATOR = _load_openapi_generator()
OPENAPI_REQUEST_BODIES = _OPENAPI_GENERATOR.REQUEST_BODIES
# The v10 viewer contracts the generator documents on top of the 9.x routes
# (folder references, symmetric cursors). Their size change depends on the
# 9.x document, so the GET case measures it and the HEAD case reuses it.
_openapi_contracts_delta = None


def _json_size(data) -> int:
    return len(json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


_OPENAPI_BODY_DELTA = sum(
    len(',"requestBody":' + json.dumps(body, ensure_ascii=False, separators=(",", ":")))
    for body in OPENAPI_REQUEST_BODIES.values()
)


def _apply_v10_contracts(spec: dict) -> int:
    """Apply the generator's v10 route notes to a 9.x spec and return the byte growth.

    The growth is kept for HEAD /openapi.json, which has no body to measure.
    """
    global _openapi_contracts_delta
    before = _json_size(spec)
    _OPENAPI_GENERATOR.apply_v10_viewer_contracts(spec)
    _openapi_contracts_delta = _json_size(spec) - before
    return _openapi_contracts_delta


def _load_v10_docs_html() -> dict[str, bytes]:
    from pathlib import Path

    api_dir = Path(__file__).resolve().parents[2] / "crates/ta-viewer/api"
    swagger = (api_dir / "swagger.html").read_bytes() + b"    "
    # The viewer builds the ReDoc page from string pieces in docs.rs. Read
    # them from there so the title and spacing never drift from the binary.
    rust = (api_dir.parent / "src/docs.rs").read_text(encoding="utf-8")
    pieces = rust.split("const REDOC: &str = concat!(", 1)[1].split("\n);", 1)[0]
    redoc = "".join(
        raw if raw is not None else cooked.encode().decode("unicode_escape")
        for raw, cooked in (match.group(1, 2) for match in re.finditer(r'r#"(.*?)"#|"((?:[^"\\]|\\.)*)"', pieces, re.S))
    ).encode()
    if b"<title>" not in redoc or not redoc.endswith(b"</html>\n    "):
        raise RuntimeError("cannot read the ReDoc page from ta-viewer/src/docs.rs")
    return {"/docs": swagger, "/redoc": redoc}


_V10_DOCS_HTML = _load_v10_docs_html()


def expected_response(method, path, original):
    """Adjust only the 9.x side. Keep Content-Length strict after a JSON type change."""
    result = dict(original)
    clean_path = path.split("?", 1)[0]
    if clean_path in _V10_DOCS_HTML and original.get("status") == 200:
        import hashlib

        html = _V10_DOCS_HTML[clean_path]
        headers = original.get("headers", {})
        if "content-length" in headers:
            result["headers"] = {**headers, "content-length": [str(len(html))]}
        if method.upper() != "HEAD":
            result["body"] = hashlib.sha256(html).digest()
        return result
    if clean_path == "/openapi.json" and original.get("status") == 200:
        if isinstance(original.get("body"), dict):
            body = original["body"]
            updated = copy.deepcopy(body)
            delta = 0
            for (route, op_method), req_body in OPENAPI_REQUEST_BODIES.items():
                op = updated.get("paths", {}).get(route, {}).get(op_method)
                if isinstance(op, dict) and "requestBody" not in op:
                    op["requestBody"] = copy.deepcopy(req_body)
                    delta += len(',"requestBody":' + json.dumps(req_body, ensure_ascii=False, separators=(",", ":")))
            delta += _apply_v10_contracts(updated)
            if updated != body:
                result["body"] = updated
                headers = original.get("headers", {})
                if "content-length" in headers:
                    (old_length,) = headers["content-length"]
                    result["headers"] = {
                        **headers,
                        "content-length": [str(int(old_length) + delta)],
                    }
            return result
        if method.upper() == "HEAD":
            headers = original.get("headers", {})
            if "content-length" in headers:
                if _openapi_contracts_delta is None:
                    raise ShapeError("HEAD /openapi.json: no GET /openapi.json measured the v10 contracts yet")
                (old_length,) = headers["content-length"]
                result["headers"] = {
                    **headers,
                    "content-length": [str(int(old_length) + _OPENAPI_BODY_DELTA + _openapi_contracts_delta)],
                }
            return result
    if isinstance(original.get("body"), (dict, list)):
        body = original["body"]
        updated = expected_v10(method, path, body, status=original["status"])
        result["body"] = updated
        headers = original.get("headers", {})
        if "content-length" in headers:

            def size(data):
                return len(json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))

            (old_length,) = headers["content-length"]
            result["headers"] = {**headers, "content-length": [str(int(old_length) + size(updated) - size(body))]}
    if "event" in original:
        result["event"] = expected_v10_frame(original["event"])
    if "frames" in original:
        result["frames"] = [expected_v10_frame(frame) for frame in original["frames"]]
    return result
