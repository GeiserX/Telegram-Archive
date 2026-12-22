"""What a text or a number from Telegram becomes before the database takes it.

PostgreSQL refuses a U+0000 and a value wider than its column; SQLite stores
both. Every write method of the adapter passes its values through
``clean_values`` before it compares, hashes or writes them, so the stored value
and the one the next read is compared with are the same. The limits come from
the models. Ids are never changed: a wrong id is worse than a row left out.
"""

import json
import logging
import math
import re
from contextlib import contextmanager
from functools import cache
from typing import Any

from sqlalchemy import BigInteger, Integer, String, Table, func, literal_column, select
from sqlalchemy.engine import Connection
from sqlalchemy.exc import DBAPIError

from ..message_utils import chat_id_for_log

logger = logging.getLogger(__name__)

REPLACEMENT = "\ufffd"
_SURROGATE = re.compile("[\ud800-\udfff]")
# One JSON escape at a time, so an escaped backslash before "u0000" and a valid
# surrogate pair (the last branch) are read as what they are.
_JSON_ESCAPE = re.compile(
    r"\\(?:(u0000|u[dD][89abAB][0-9a-fA-F]{2}(?!\\u[dD][c-fC-F])|u[dD][c-fC-F][0-9a-fA-F]{2})"
    r"|u[dD][89abAB][0-9a-fA-F]{2}\\u[dD][c-fC-F][0-9a-fA-F]{2}|.)"
)

# PostgreSQL limits the search data of one message, not its text. A text it
# refuses for that is stored up to here, which always fits: a character needs
# at most four bytes, and the search data holds it at most twice.
SEARCHABLE_TEXT_LENGTH = 100_000


def _sqlstate(error: BaseException) -> str:
    orig = getattr(error, "orig", None)
    # asyncpg writes the archive, psycopg2 the merge command.
    return getattr(orig, "sqlstate", None) or getattr(orig, "pgcode", None) or ""


def is_text_too_big(error: BaseException) -> bool:
    """PostgreSQL's program_limit_exceeded: the text does not fit its search column."""
    return _sqlstate(error) == "54000"


def is_data_error(error: BaseException) -> bool:
    """True when the database refused a VALUE, so other rows can still be written.

    PostgreSQL's class 22 and 54000, asyncpg's own check of a value (a
    ``ValueError``), a text that is not valid Unicode, and a number SQLite
    cannot hold. Anything else, also an unknown error, is not one.
    """
    if isinstance(error, DBAPIError):
        cause = getattr(error.orig, "__cause__", None)
        return _sqlstate(error).startswith("22") or is_text_too_big(error) or isinstance(cause, ValueError)
    return isinstance(error, (UnicodeEncodeError, OverflowError))


def error_class(error: BaseException) -> str:
    """The name of the driver's own error, for a log line. Its text can quote the refused value."""
    orig = getattr(error, "orig", None) or error
    return type(orig.__cause__ or orig).__name__


def safe_detail(error: BaseException, detail: object) -> object:
    """``detail`` for a log line, or the class alone when the error's text can quote a message."""
    return error_class(error) if is_data_error(error) else detail


def log_set_aside(what: str, chat_id: int, message_id: int, reason: str, config: Any = None) -> None:
    """The only trace of a value the database refused: no text and no name."""
    logger.warning(
        f"The database refused a {what}, set aside: message {message_id}{chat_id_for_log(chat_id, config)}, {reason}"
    )


@contextmanager
def setting_aside(what: str, chat_id: int, message_id: int, config: Any = None):
    """Log a write the database refuses for its value and go on. Every other error is raised."""
    try:
        yield
    except Exception as e:
        if not is_data_error(e):
            raise
        log_set_aside(what, chat_id, message_id, error_class(e), config)


def clean_json_text(value: str) -> str:
    """Serialized JSON without the escapes PostgreSQL's jsonb refuses, at any depth."""
    value = value.replace("\x00", REPLACEMENT)
    if not any(escape in value for escape in ("\\u0000", "\\ud", "\\uD")):
        return value
    return _JSON_ESCAPE.sub(lambda match: "\\ufffd" if match[1] else match[0], value)


def clean_json(value: Any) -> Any:
    """``clean_json_text`` for a value that is not serialized yet; the same object when it is clean."""
    text = json.dumps(value)
    cleaned = clean_json_text(text)
    return value if cleaned == text else json.loads(cleaned)


@cache
def _rules(table: Table) -> dict[str, tuple[str, int | None, bool]]:
    """Column name to (kind, limit, may be empty). A column of another type has no rule."""
    rules = {}
    for column in table.c:
        if column.primary_key or column.name == "id" or column.name.endswith("_id"):
            rules[column.name] = ("id", None, False)
        elif column.info.get("json"):
            rules[column.name] = ("json", None, False)
        elif isinstance(column.type, String):
            rules[column.name] = ("text", column.type.length, False)
        elif isinstance(column.type, Integer):
            limit = 2**63 - 1 if isinstance(column.type, BigInteger) else 2**31 - 1
            rules[column.name] = ("number", limit, bool(column.nullable))
    return rules


def _clean_number(value: Any, limit: int, may_be_empty: bool) -> int | None:
    if isinstance(value, float) and math.isfinite(value):
        value = round(value)
    if not isinstance(value, int):
        return None if may_be_empty else 0
    if -limit - 1 <= value <= limit:
        return value
    return None if may_be_empty else max(-limit - 1, min(limit, value))


def clean_values(model: Any, values: dict[str, Any], *, postgresql: bool) -> dict[str, Any]:
    """``values`` as the columns of ``model`` (or a table) can hold them. Other keys stay as they are.

    On SQLite only a lone surrogate changes, which it cannot store either.
    """
    rules = _rules(getattr(model, "__table__", model))
    cleaned = dict(values)
    for key, value in values.items():
        kind, limit, may_be_empty = rules.get(key, ("id", None, False))
        if value is None or kind == "id":
            continue
        if kind == "text":
            if postgresql:
                value = str(value).replace("\x00", REPLACEMENT)[:limit]
        elif postgresql:
            value = clean_json_text(value) if kind == "json" else _clean_number(value, limit, may_be_empty)
        if isinstance(value, str) and not value.isascii():
            value = _SURROGATE.sub(REPLACEMENT, value)
        cleaned[key] = value
    return cleaned


def storable_rows(target: Connection, table: Table, rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Rows of another archive as ``target`` can hold them, for the copy commands."""
    if target.dialect.name != "postgresql":
        return rows
    rows = [clean_values(table, row, postgresql=True) for row in rows]
    # Only these two tables have a search column.
    if table.name in ("messages", "media_transcripts"):
        for row in rows:
            text = row["text"] or ""
            if len(text) <= SEARCHABLE_TEXT_LENGTH:
                continue
            try:
                with target.begin_nested():
                    target.execute(select(func.length(func.to_tsvector(literal_column("'simple'"), text))))
            except DBAPIError as e:
                if not is_text_too_big(e):
                    raise
                row["text"] = text[:SEARCHABLE_TEXT_LENGTH]
                logger.warning("A row of %s has too much text for the search index; stored shortened", table.name)
    return rows
