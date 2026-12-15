"""Every user-facing image pin must name the version being released.

docker-compose.yml sat on 8.1.0 - the last amd64-only release - while main
was three releases ahead (#417): nothing made the pins move with a release,
so they drifted until an arm64 user hit the one tag that could not run on
his machine. A release bumps telegram_archive/__init__.py; these assertions make the
same commit move every shipped pin with it, so the release PR goes red
until compose and README both point at the release. The one-off Python migration helper requires the final compatible Python image.

docs/UPGRADING-8.0.md is deliberately not covered: it documents the one-off
7.x -> 8.0 migration and its 8.0.1 pins are the point.
"""

import re
from pathlib import Path

from telegram_archive import __version__

REPO = Path(__file__).resolve().parent.parent

# A drumsergio/archive-tg[-viewer] or, before 10.0.0, drumsergio/telegram-archive[-viewer]
# reference immediately followed by a tag. Bare-name references (Docker Hub
# URLs, badge links, image tables) carry no ":" and are exempt by
# construction; every tagged reference in the covered files is
# whitespace-delimited.
PIN = re.compile(r"drumsergio/(archive-tg|telegram-archive)(?:-viewer)?:(\S+)")

PINNED_FILES = (
    "docker-compose.yml",
    "README.md",
)


def _pins(name: str) -> list[tuple[str, int, str]]:
    return [(name, lineno, tag) for name, lineno, _, tag in _named_pins(name)]


def _named_pins(name: str) -> list[tuple[str, int, str, str]]:
    text = (REPO / name).read_text(encoding="utf-8")
    return [
        (name, lineno, match.group(1), match.group(2))
        for lineno, line in enumerate(text.splitlines(), start=1)
        for match in PIN.finditer(line)
    ]


def test_every_pinned_file_actually_contains_pins():
    """Guard the guard: a rename or rewrite that drops every reference would
    otherwise turn the version assertion into vacuous green."""
    for name in PINNED_FILES:
        assert _pins(name), f"{name} no longer pins any image; update PINNED_FILES"


def test_shipped_image_pins_match_the_released_version():
    stale = [pin for name in PINNED_FILES for pin in _pins(name) if pin[2] != __version__]
    assert not stale, (
        f"image pins must equal telegram_archive.__version__ ({__version__}); stale (file, line, tag): {stale}"
    )


def test_legacy_migration_script_stays_on_a_python_image():
    pins = _pins("scripts/migrate-sqlite-to-postgres.py")
    assert len(pins) == 2
    assert {tag for _, _, tag in pins} == {"9.14.2"}


def test_no_pin_asks_the_new_names_for_a_9x_image():
    """The archive-tg names start at 10.0.0; a 9.x tag there does not exist."""
    files = (*PINNED_FILES, "scripts/migrate-sqlite-to-postgres.py")
    wrong = [
        (path, lineno, tag)
        for file in files
        for path, lineno, repo, tag in _named_pins(file)
        if repo == "archive-tg" and not re.match(r"(?:[1-9][0-9]+)\.", tag)
    ]
    assert not wrong, f"drumsergio/archive-tg has no image before 10.0.0: {wrong}"


def test_legacy_migration_script_names_the_old_repository():
    assert {repo for _, _, repo, _ in _named_pins("scripts/migrate-sqlite-to-postgres.py")} == {"telegram-archive"}
