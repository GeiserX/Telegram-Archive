"""Checks for operations, config, and CLI doc accuracy (#933, #964, #973, #979, #994)."""

import re
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
UPGRADING = ROOT / "docs" / "operations" / "upgrading.md"
TROUBLESHOOTING = ROOT / "docs" / "operations" / "troubleshooting.md"
CHOOSING_CHATS = ROOT / "docs" / "configuration" / "choosing-chats.md"
WEBHOOK = ROOT / "docs" / "configuration" / "event-webhook.md"
CLI = ROOT / "docs" / "reference" / "cli.md"
INTEGRITY_RS = ROOT / "rust" / "crates" / "ta-media" / "src" / "integrity.rs"
SERVICES_RS = ROOT / "rust" / "crates" / "ta-config" / "src" / "services.rs"
MIGRATE_RS = ROOT / "rust" / "crates" / "ta-db" / "src" / "migrate.rs"


def test_upgrading_does_not_target_9_14_2_alone():
    text = UPGRADING.read_text(encoding="utf-8")
    for bad in ("Stay on 9.14.2", "Restore the 9.14.2", "extra 9.14.2 viewers"):
        assert bad not in text, f"upgrading.md still targets 9.14.2 alone: {bad}"
    assert "drumsergio/telegram-archive:9.15.1" in text
    assert "drumsergio/telegram-archive-viewer:9.15.1" in text


def test_upgrading_step1_uses_run_no_deps():
    text = UPGRADING.read_text(encoding="utf-8")
    m = re.search(r"#### 1\. Stop 9\.x.*?\{ #record-100 \}(.*?)#### 2\.", text, re.S)
    assert m, "Missing #record-100 section"
    section = m.group(1)
    assert "docker compose run --rm --no-deps telegram-backup alembic current" in section
    assert "docker compose run --rm --no-deps telegram-backup python -m telegram_archive status --json" in section
    assert "docker compose run --rm --no-deps telegram-backup python -m telegram_archive stats" in section


def test_troubleshooting_bash_blocks_use_archive_tg_not_legacy_python():
    text = TROUBLESHOOTING.read_text(encoding="utf-8")
    blocks = re.findall(r"```bash\n(.*?)```", text, re.S)
    for block in blocks:
        assert "python -m telegram_archive" not in block, f"Legacy command in bash block:\n{block}"


def test_troubleshooting_and_choosing_chats_mark_9x_and_quote_v10():
    ts = TROUBLESHOOTING.read_text(encoding="utf-8")
    cc = CHOOSING_CHATS.read_text(encoding="utf-8")
    for doc_name, text in (("troubleshooting.md", ts), ("choosing-chats.md", cc)):
        for legacy in (
            "invalid literal for int()",
            "Could not write heartbeat",
            "unrecognised database configuration",
        ):
            for line in text.splitlines():
                if legacy in line:
                    assert "9.x" in line, f"{doc_name} quotes {legacy!r} without 9.x mark: {line}"
    assert "error: <VAR>: expected an integer." in ts
    assert "error: <VAR>: expected an integer." in cc
    assert "Scheduler: HeartbeatFailed" in ts


def test_troubleshooting_splits_db_type_and_database_url_errors():
    ts = TROUBLESHOOTING.read_text(encoding="utf-8")
    db_type_rows = [line for line in ts.splitlines() if line.startswith("| `error: DB_TYPE: unsupported value`")]
    assert db_type_rows, "Missing DB_TYPE troubleshooting row"
    assert "postgresql+psycopg2://" not in db_type_rows[0], (
        "DB_TYPE row must not list an unsupported DATABASE_URL scheme as a cause in 10.0"
    )
    url_rows = [
        line for line in ts.splitlines() if line.startswith("| `error: DATABASE_URL: invalid archive database URL`")
    ]
    assert url_rows, "Missing separate DATABASE_URL troubleshooting row"
    assert "postgresql+psycopg2://" in url_rows[0]


def _assert_v10_quoted_texts(wh_text: str, cli_text: str, up_text: str) -> None:
    services = SERVICES_RS.read_text(encoding="utf-8")
    webhook_suffix = "webhook disabled"
    assert f', {webhook_suffix}"' in services, "Rust services.rs missing expected webhook suffix"
    assert f"`event {webhook_suffix}`" not in wh_text, "event-webhook.md still quotes old prefix"
    assert f"ends with `{webhook_suffix}`" in wh_text, "event-webhook.md missing exact webhook suffix"

    integrity = INTEGRITY_RS.read_text(encoding="utf-8")
    for label, note in (
        ("Left alone:", "(an entry this process cannot read)"),
        (
            "Placeholders:",
            "(locations, contacts and polls have no file; an old .bin path on them is left as it is)",
        ),
    ):
        assert f'"{label}"' in integrity and note in integrity
        pattern = rf"{re.escape(label)}\s+<n>\s+{re.escape(note)}"
        assert re.search(pattern, cli_text), f"cli.md missing full check-media line for {label}"

    migrate = MIGRATE_RS.read_text(encoding="utf-8")
    sqlite_template = (
        "Building index {name} on {table}. This can take several minutes on large archives. Do not stop it."
    )
    assert sqlite_template in migrate, "migrate.rs missing SQLite Building index template"
    doc_sqlite = sqlite_template.replace("{name}", "<name>").replace("{table}", "<table>")
    assert doc_sqlite in up_text, f"upgrading.md missing exact SQLite message: {doc_sqlite}"
    pg_prefix = "Building index ix_media_transcripts_event_at on media_transcripts"
    assert pg_prefix in up_text, f"upgrading.md missing exact PostgreSQL index message prefix: {pg_prefix}"


def test_v10_quoted_texts_match_code():
    _assert_v10_quoted_texts(
        WEBHOOK.read_text(encoding="utf-8"),
        CLI.read_text(encoding="utf-8"),
        UPGRADING.read_text(encoding="utf-8"),
    )


def test_negative_control_altered_v10_messages_fail():
    wh = WEBHOOK.read_text(encoding="utf-8")
    cli = CLI.read_text(encoding="utf-8")
    up = UPGRADING.read_text(encoding="utf-8")

    with pytest.raises(AssertionError, match="missing exact PostgreSQL index message prefix"):
        _assert_v10_quoted_texts(
            wh, cli, up.replace("Building index ix_media_transcripts_event_at", "WRONG ix_media_transcripts_event_at")
        )

    with pytest.raises(AssertionError, match="missing full check-media line for Placeholders:"):
        _assert_v10_quoted_texts(wh, cli.replace("locations, contacts and polls", "altered text"), up)

    with pytest.raises(AssertionError, match="missing exact webhook suffix"):
        _assert_v10_quoted_texts(wh.replace("ends with `webhook disabled`", "ends with `wrong text`"), cli, up)
