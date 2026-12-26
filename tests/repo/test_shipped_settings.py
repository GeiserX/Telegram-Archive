"""Check the shipped defaults against the Rust settings registry.

Compose keeps selected 9.x defaults for blank settings. Check that these
match the application and that the example leaves them unset.
The reference page is generated from the Rust settings registry.
"""

import re
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
COMPOSE = (REPO / "docker-compose.yml").read_text(encoding="utf-8")
ENV_EXAMPLE = (REPO / ".env.example").read_text(encoding="utf-8")
REFERENCE = (REPO / "docs" / "reference" / "environment-variables.md").read_text(encoding="utf-8")

CONFIG = REPO / "rust" / "crates" / "ta-config" / "src"
REGISTRY = (CONFIG / "v10" / "registry" / "table.rs").read_text(encoding="utf-8")

# The defaults of the listener switches, from rust/crates/ta-config/src/v10/registry/table.rs.
LISTENER_FLAGS = {
    "LISTEN_EDITS": True,
    "LISTEN_DELETIONS": False,
    "LISTEN_NEW_MESSAGES": True,
    "LISTEN_NEW_MESSAGES_MEDIA": True,
    "LISTEN_CHAT_ACTIONS": True,
    "LISTEN_REACTIONS": True,
}

# SCHEDULE when it is unset, from ListenerConfig::parse in rust/crates/ta-config/src/listener.rs.
SCHEDULE_WITH_LISTENER = "0 3 * * *"
SCHEDULE_WITHOUT_LISTENER = "0 */6 * * *"


def _code_default(name: str) -> str | None:
    """NAME's default in the Rust registry, None when it has none."""
    matches = re.findall(rf'"{name}",\s*(?:Some\("([^"]*)"\)|(None)),', REGISTRY)
    assert len(matches) == 1, f"{name}: expected one registry row, found {matches}"
    default, none = matches[0]
    return None if none else default


def _compose_default(name: str, value: str):
    assert f"      {name}: ${{{name}:-{value}}}" in COMPOSE.splitlines()


def _no_compose_override(name: str):
    """The shipped stack leaves the setting unset, so the program picks its default."""
    assert not re.search(rf"^\s*{name}:", COMPOSE, re.MULTILINE), name


def _env_example_value(name: str, *, commented: bool = True) -> str:
    prefix = r"#\s*" if commented else ""
    matches = re.findall(rf"^{prefix}{name}=([^#\n]*?)\s*(?:#.*)?$", ENV_EXAMPLE, re.MULTILINE)
    assert len(matches) == 1, f"{name}: expected one .env.example line, found {matches}"
    return matches[0]


def _reference_default(name: str) -> str:
    """The Default cell of NAME's row in the settings reference."""
    matches = re.findall(rf"^\| `{name}` \| ([^|]*) \|", REFERENCE, re.MULTILINE)
    assert len(matches) == 1, f"{name}: expected one reference row, found {matches}"
    return matches[0]


def _bool(text: str) -> bool:
    assert text in ("true", "false"), text
    return text == "true"


class TestShippedDefaults(unittest.TestCase):
    def test_the_listener_is_on_everywhere(self):
        default = _bool(_code_default("ENABLE_LISTENER"))
        self.assertIs(default, True)
        _compose_default("ENABLE_LISTENER", "true")
        self.assertIs(_bool(_env_example_value("ENABLE_LISTENER")), default)
        self.assertEqual(_reference_default("ENABLE_LISTENER"), f"`{str(default).lower()}`")

    def test_listener_switches_match_the_code(self):
        for name, default in LISTENER_FLAGS.items():
            with self.subTest(name=name):
                self.assertIs(_bool(_code_default(name)), default)
                _no_compose_override(name)
                self.assertIs(_bool(_env_example_value(name, commented=True)), default)
                self.assertEqual(_reference_default(name), f"`{str(default).lower()}`")

    def test_compose_leaves_the_schedule_to_the_code(self):
        """The code picks daily or six-hourly based on ENABLE_LISTENER."""
        _compose_default("SCHEDULE", "")
        self.assertIsNone(_code_default("SCHEDULE"))
        listener = (CONFIG / "listener.rs").read_text(encoding="utf-8")
        choice = listener.split('match env.raw("SCHEDULE") {', 1)[1].split("}", 1)[0]
        self.assertIn(f'"" if enable_listener => "{SCHEDULE_WITH_LISTENER}",', choice)
        self.assertIn(f'"" => "{SCHEDULE_WITHOUT_LISTENER}",', choice)

    def test_env_example_sets_no_schedule(self):
        """A copied .env.example must not pin a schedule; its commented example is the default."""
        self.assertIsNone(re.search(r"^SCHEDULE=", ENV_EXAMPLE, re.MULTILINE))
        self.assertEqual(_env_example_value("SCHEDULE", commented=True), SCHEDULE_WITH_LISTENER)

    def test_the_reference_names_both_schedule_defaults(self):
        cell = _reference_default("SCHEDULE")
        self.assertEqual(cell, "unset")
        (row,) = [row for row in REFERENCE.splitlines() if row.startswith("| `SCHEDULE` |")]
        self.assertIn(f"{SCHEDULE_WITH_LISTENER} with the listener on", row)
        self.assertIn(f"{SCHEDULE_WITHOUT_LISTENER} with it off", row)

    def test_the_drain_interval_matches_the_code(self):
        default = _code_default("TRANSCRIPTION_DRAIN_INTERVAL_MINUTES")
        self.assertEqual(default, "15")
        _no_compose_override("TRANSCRIPTION_DRAIN_INTERVAL_MINUTES")
        self.assertEqual(_env_example_value("TRANSCRIPTION_DRAIN_INTERVAL_MINUTES", commented=True), default)
        self.assertEqual(_reference_default("TRANSCRIPTION_DRAIN_INTERVAL_MINUTES"), f"`{default}`")

    def test_the_sync_window_matches_the_code(self):
        """SYNC_DELETIONS_EDITS_DAYS (#608): 0, every stored message, in all four places."""
        default = float(_code_default("SYNC_DELETIONS_EDITS_DAYS"))
        self.assertEqual(default, 0.0)
        _compose_default("SYNC_DELETIONS_EDITS_DAYS", "0")
        self.assertEqual(float(_env_example_value("SYNC_DELETIONS_EDITS_DAYS")), default)
        self.assertEqual(_reference_default("SYNC_DELETIONS_EDITS_DAYS"), "`0`")

    def test_the_full_pass_budget_matches_the_code(self):
        """SYNC_DELETIONS_EDITS_OLDER_PER_RUN (#641): 0, off, in all four places."""
        default = int(_code_default("SYNC_DELETIONS_EDITS_OLDER_PER_RUN"))
        self.assertEqual(default, 0)
        _compose_default("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", "0")
        self.assertEqual(int(_env_example_value("SYNC_DELETIONS_EDITS_OLDER_PER_RUN")), default)
        self.assertEqual(_reference_default("SYNC_DELETIONS_EDITS_OLDER_PER_RUN"), "`0`")

    def test_compose_sets_no_non_empty_oidc_defaults(self):
        """Stock compose must not give OIDC_* keys non-empty defaults (#945)."""
        bad = [line.strip() for line in COMPOSE.splitlines() if re.match(r"^\s*OIDC_[A-Z0-9_]+:\s*\S", line)]
        self.assertEqual(bad, [], f"stock compose sets non-empty OIDC_* defaults: {bad}")
