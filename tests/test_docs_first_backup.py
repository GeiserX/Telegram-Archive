"""Every log line that the first-backup page shows is one that the Rust code writes."""

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PAGE = ROOT / "docs" / "getting-started" / "first-backup.md"
CRATES = ("ta-backup", "ta-capture", "ta-cli", "ta-command", "ta-config", "ta-db", "ta-schedule", "ta-telegram")
LINE = re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d - telegram_archive\.[a-z_.]+ - (?:INFO|WARNING|ERROR) - (.+)")


def _forms():
    """The string literals of the crates, each as a pattern for the text it prints."""
    forms = set()
    for crate in CRATES:
        for path in (ROOT / "rust" / "crates" / crate / "src").rglob("*.rs"):
            if "test" in path.name or "tests" in path.parts:
                continue
            # One line at a time: a lone quote, as in '"', then costs one line only.
            for code in path.read_text(encoding="utf-8").splitlines():
                for text in re.findall(r'"((?:[^"\\]|\\.)*)"', code):
                    text = text.replace(r"\u{2192}", "→")
                    # A form that is nearly all values would match any line.
                    if len(re.sub(r"\{[^}]*\}", "", text).strip()) >= 6:
                        forms.add(".*".join(re.escape(part) for part in re.split(r"\{[^}]*\}", text)))
    return [re.compile(form) for form in forms]


def _written(text, forms):
    return any(form.fullmatch(text) for form in forms)


def test_the_example_log_lines_are_in_the_code():
    page = PAGE.read_text(encoding="utf-8")
    shown = [line for block in re.findall(r"```text\n(.*?)```", page, re.S) for line in block.splitlines()]
    assert len(shown) > 20
    forms = _forms()
    for line in shown:
        logged = LINE.fullmatch(line)
        text = logged[1] if logged else line
        assert _written(text, forms), f"no crate writes {line!r}"
    assert not _written("Backing up 2 chats after a filter", forms)


def test_the_lines_that_need_a_look_are_in_the_code():
    page = PAGE.read_text(encoding="utf-8")
    table = page.split("### Lines that need a look", 1)[1].split("\n## ", 1)[0]
    quoted = re.findall(r"^\| `([^`]+)`", table, re.M)
    assert len(quoted) == 5
    source = "\n".join(form.pattern for form in _forms())
    for line in quoted:
        for part in re.split(r"\.\.\.|3600", line):
            if part.strip():
                assert re.escape(part.strip()) in source, f"no crate writes {line!r}"


def test_the_page_describes_10_0():
    page = PAGE.read_text(encoding="utf-8")
    assert "Python image" not in page
    assert "python -m telegram_archive" not in page
