"""Upgrade guide covers the viewer-first start order during migration (#1013)."""

from pathlib import Path

UPGRADING = Path(__file__).resolve().parent.parent / "docs" / "operations" / "upgrading.md"


def _start_capture_section() -> str:
    text = UPGRADING.read_text(encoding="utf-8")
    marker = "Then start the backup and wait for its startup migration"
    start = text.index(marker)
    end = text.index("### Roll back to 9.x", start)
    return text[start:end]


def test_upgrading_start_capture_covers_viewer_first_order() -> None:
    section = _start_capture_section()
    assert "DATABASE_TIMEOUT" in section, (
        "Start capture passage must explain viewer-first login hang up to DATABASE_TIMEOUT"
    )
    assert "whichever service reaches the database first" in section.lower() or (
        "starting both services together" in section.lower()
    ), "Start capture passage must state that starting both services together is not safe"
