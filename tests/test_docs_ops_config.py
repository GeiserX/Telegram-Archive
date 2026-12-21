"""Checks for operations, config, and CLI doc accuracy (#933, #964, #973, #979, #994)."""

from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
UPGRADING = ROOT / "docs" / "operations" / "upgrading.md"
TROUBLESHOOTING = ROOT / "docs" / "operations" / "troubleshooting.md"
CHOOSING_CHATS = ROOT / "docs" / "configuration" / "choosing-chats.md"
WEBHOOK = ROOT / "docs" / "configuration" / "event-webhook.md"
CLI = ROOT / "docs" / "reference" / "cli.md"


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
    assert (
        "docker compose run --rm --no-deps telegram-backup python -m telegram_archive status --json"
        in section
    )
    assert (
        "docker compose run --rm --no-deps telegram-backup python -m telegram_archive stats"
        in section
    )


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
            "prints help and exits",
        ):
            for line in text.splitlines():
                if legacy in line:
                    assert "9.x" in line, f"{doc_name} quotes {legacy!r} without 9.x mark: {line}"
    assert "expected an integer" in ts
    assert "expected an integer" in cc
    assert "HeartbeatFailed" in ts


def test_v10_quoted_texts_match_code():
    wh = WEBHOOK.read_text(encoding="utf-8")
    assert "`event webhook disabled`" not in wh
    assert "`webhook disabled`" in wh

    cli = CLI.read_text(encoding="utf-8")
    assert "Placeholders:" in cli
    assert "Left alone:" in cli

    up = UPGRADING.read_text(encoding="utf-8")
    assert "ix_media_transcripts_event_at" in up
