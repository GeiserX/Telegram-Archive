# SPDX-License-Identifier: GPL-3.0-or-later
"""The v10 compose file and env examples keep Telegram secrets away from the viewer.

The stock v10 stack splits settings in two: ``.env`` is read by both
containers, ``telegram.env`` by the backup only. These tests read the shipped
files as text (no Docker, no YAML library) and replay what Compose would hand
each container for synthetic filled-in examples.
"""

import fnmatch
import re
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
VERSION = "10.0.0"

# Names that belong to the Telegram login: credentials, sessions, proxy and
# every per-account setting. They live in telegram.env and never reach the viewer.
TELEGRAM_ONLY = re.compile(r"^(TELEGRAM_\w+|TG_ACCOUNT_\d+_\w+|SESSION_DIR)$")

# 9.x names v10 translates or ignores. A v10 example never writes them.
LEGACY = {
    "INCLUDE_CHAT_IDS",
    "EXCLUDE_CHAT_IDS",
    "INCLUDE_FOLDER_IDS",
    "DATABASE_PATH",
    "DATABASE_DIR",
    "LISTEN_ALBUMS",
    "AVATAR_REFRESH_HOURS",
    "MASS_OPERATION_BUFFER_DELAY",
    "ALEMBIC_CONFIG",
    "PYTHON_DOTENV_DISABLED",
    "TELEGRAM_PHONE_CODE_HASH",
    "SESSION_PATH",
    "SQLITE_PATH",
    "MEDIA_PATH",
}

ASSIGNMENT = re.compile(r"^(# ?)?([A-Z][A-Z0-9_]*)=(.*)$")


def _read(name: str) -> str:
    return (REPO / name).read_text(encoding="utf-8")


def assignments(text: str) -> list[tuple[bool, str, str]]:
    """Every ``NAME=value`` line as (active, name, value), commented ones included."""
    out = []
    for line in text.splitlines():
        match = ASSIGNMENT.match(line)
        if match:
            out.append((match.group(1) is None, match.group(2), match.group(3)))
    return out


def parse_dotenv(text: str) -> dict[str, str]:
    """The subset of Compose's env_file syntax the examples use."""
    values: dict[str, str] = {}
    lines = iter(text.splitlines())
    for line in lines:
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        name, _, value = line.partition("=")
        if value.startswith('"'):
            while not (len(value) > 1 and value.endswith('"')):
                value += "\n" + next(lines)
            value = value[1:-1]
        elif value.startswith("'"):
            value = value[1:-1]
        values[name.strip()] = value
    return values


def uncomment(text: str) -> str:
    """A synthetic user file: every example assignment set, in example order."""
    return "\n".join(f"{name}={value or 'synthetic'}" for _, name, value in assignments(text))


def services(compose: str) -> dict[str, list[str]]:
    """Active (uncommented) lines of each service block, keyed by service name."""
    blocks: dict[str, list[str]] = {}
    current = None
    inside = False
    for line in compose.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if not line.startswith(" "):
            inside = line.startswith("services:")
            current = None
            continue
        if inside and re.match(r"^  [\w-]+:\s*$", line):
            current = line.strip()[:-1]
            blocks[current] = []
        elif inside and current:
            blocks[current].append(line)
    return blocks


def section(lines: list[str], key: str) -> list[str]:
    """Lines nested under ``key:`` at service level (four-space indent)."""
    out, inside = [], False
    for line in lines:
        if re.match(r"^    [\w<-]+:", line):
            inside = line.strip().startswith(f"{key}:")
            continue
        if inside:
            out.append(line.strip())
    return out


def anchors(compose: str) -> dict[str, dict[str, str]]:
    """Top-level YAML anchors (``x-name: &anchor``) that hold flat env maps."""
    found: dict[str, dict[str, str]] = {}
    current: str | None = None
    for line in compose.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        if not line.startswith(" "):
            match = re.match(r"^x-[\w-]+:\s*&([\w-]+)\s*$", line)
            current = match.group(1) if match else None
            if current:
                found[current] = {}
            continue
        if current and re.match(r"^  [\w<-]+:", line):
            key, _, raw = line.strip().partition(":")
            value = raw.strip().strip('"')
            if key == "<<" and value.startswith("*"):
                found[current].update(found.get(value[1:], {}))
            else:
                found[current][key] = value
    return found


def environment(lines: list[str], env_anchors: dict[str, dict[str, str]] | None = None) -> dict[str, str]:
    resolved: dict[str, str] = {}
    for entry in section(lines, "environment"):
        key, _, raw = entry.partition(":")
        value = raw.strip().strip('"')
        if key == "<<" and value.startswith("*"):
            if env_anchors:
                resolved.update(env_anchors.get(value[1:], {}))
        else:
            resolved[key] = value
    return resolved


def env_files(lines: list[str]) -> list[str]:
    return [entry.split(":", 1)[1].strip() for entry in section(lines, "env_file") if entry.startswith("- path:")]


def container_env(compose: str, service: str, files: dict[str, str]) -> dict[str, str]:
    """What Compose hands the container: env_file in order, then environment: wins."""
    block = services(compose)[service]
    env: dict[str, str] = {}
    for name in env_files(block):
        env.update(parse_dotenv(files.get(name, "")))
    project = parse_dotenv(files.get(".env", ""))
    for key, value in environment(block, anchors(compose)).items():
        if fallback := re.fullmatch(r"\$\{([A-Z_]+):-(.*)\}", value):
            env[key] = project.get(fallback[1]) or fallback[2]
        elif value:
            env[key] = value
        elif key in project:
            env[key] = project[key]
    return env


def ignored(rules: str, path: str) -> bool:
    """Last matching rule wins, as in .gitignore and .dockerignore."""
    result = False
    parts = path.split("/")
    for raw in rules.splitlines():
        rule = raw.strip()
        if not rule or rule.startswith("#"):
            continue
        negate = rule.startswith("!")
        rule = rule.lstrip("!").rstrip("/")
        anchored = "/" in rule and not rule.startswith("**/")
        rule = rule.removeprefix("**/")
        if anchored:
            hit = fnmatch.fnmatch(path, rule) or any(
                fnmatch.fnmatch("/".join(parts[:i]), rule) for i in range(1, len(parts))
            )
        else:
            hit = any(fnmatch.fnmatch(part, rule) for part in parts)
        if hit:
            result = not negate
    return result


class ComposeTest(unittest.TestCase):
    compose = _read("docker-compose.yml")
    env_example = _read(".env.example")
    telegram_example = _read("telegram.env.example")

    def setUp(self):
        self.blocks = services(self.compose)
        self.backup = self.blocks["telegram-backup"]
        self.viewer = self.blocks["telegram-viewer"]

    def test_images_are_the_release(self):
        self.assertIn(f"image: drumsergio/telegram-archive:{VERSION}", self.backup[1])
        self.assertIn(f"image: drumsergio/telegram-archive-viewer:{VERSION}", self.viewer[1])
        pins = re.findall(r"drumsergio/telegram-archive(?:-viewer)?:(\S+)", self.compose)
        self.assertGreaterEqual(len(pins), 3)
        self.assertEqual(set(pins), {VERSION})

    def test_images_choose_their_own_command(self):
        for name, block in self.blocks.items():
            with self.subTest(service=name):
                self.assertFalse([line for line in block if line.strip().startswith("command:")])

    def test_both_services_share_the_hardening(self):
        anchor = self.compose.split("x-hardening: &hardening", 1)[1].split("\nservices:", 1)[0]
        for wanted in (
            "read_only: true",
            "- ALL",
            "no-new-privileges:true",
            "stop_grace_period: 90s",
            'max-size: "10m"',
        ):
            self.assertIn(wanted, anchor)
        for block in (self.backup, self.viewer):
            self.assertEqual(block[0].strip(), "<<: *hardening")
            self.assertIn("- /tmp", section(block, "tmpfs"))

    def test_only_the_backup_reads_telegram_env(self):
        self.assertEqual(env_files(self.backup), [".env", "telegram.env"])
        self.assertEqual(env_files(self.viewer), [])
        self.assertNotIn("telegram.env", "\n".join(self.viewer))
        for block in (self.backup, self.viewer):
            self.assertEqual(
                section(block, "env_file").count("required: false"),
                len(env_files(block)),
            )

    def test_compose_restates_no_settings(self):
        """Only container wiring is hardcoded. No Telegram value uses its own name in environment:."""
        env_anchors = anchors(self.compose)
        backup_env = environment(self.backup, env_anchors)
        viewer_env = environment(self.viewer, env_anchors)
        self.assertEqual(
            {k: v for k, v in backup_env.items() if v and not v.startswith("${")},
            {"BACKUP_PATH": "/data/backups"},
        )
        self.assertEqual(backup_env["VIEWER_HOST"], "${VIEWER_HOST:-telegram-viewer}")
        self.assertEqual(backup_env["VIEWER_PORT"], "${VIEWER_PORT:-8000}")
        self.assertEqual(
            {k: v for k, v in viewer_env.items() if v and not v.startswith("${")},
            {
                "BACKUP_PATH": "/data/backups",
                "VIEWER_HOST": "0.0.0.0",
                "VIEWER_PORT": "8000",
                "SESSION_DIR": "/tmp/session",
            },
        )
        self.assertEqual([k for k in backup_env if TELEGRAM_ONLY.match(k)], [])
        self.assertEqual([k for k in viewer_env if TELEGRAM_ONLY.match(k)], ["SESSION_DIR"])
        self.assertIn("DB_PATH", backup_env)
        self.assertIn("DB_PATH", viewer_env)

    def test_push_destination_is_independent_of_viewer_bind(self):
        for host, port in [("custom-viewer", "9000"), ("", "")]:
            files = {".env": f"VIEWER_HOST={host}\nVIEWER_PORT={port}\n"}
            backup = container_env(self.compose, "telegram-backup", files)
            viewer = container_env(self.compose, "telegram-viewer", files)
            self.assertEqual(backup["VIEWER_HOST"], host or "telegram-viewer")
            self.assertEqual(backup["VIEWER_PORT"], port or "8000")
            self.assertEqual(viewer["VIEWER_HOST"], "0.0.0.0")
            self.assertEqual(viewer["VIEWER_PORT"], "8000")

    def test_viewer_mounts_the_archive_only(self):
        volumes = section(self.viewer, "volumes")
        self.assertIn("source: ./data/backups", volumes)
        self.assertIn("target: /data/backups", volumes)
        self.assertIn("create_host_path: false", volumes)
        joined = "\n".join(volumes)
        self.assertNotIn("./data:/data", joined)
        self.assertNotIn("session", joined)
        self.assertIn("- /data:mode=0755,uid=0,gid=0", section(self.viewer, "tmpfs"))
        self.assertIn('- "127.0.0.1:8000:8000"', section(self.viewer, "ports"))

    def test_backup_keeps_the_whole_data_folder(self):
        self.assertEqual(section(self.backup, "volumes"), ["- ./data:/data"])
        self.assertIn("postgres_data:/var/lib/postgresql", self.compose)


class SettingsSplitTest(unittest.TestCase):
    env_example = _read(".env.example")
    telegram_example = _read("telegram.env.example")
    compose = _read("docker-compose.yml")

    def test_examples_split_telegram_settings_out(self):
        for _, name, _ in assignments(self.env_example):
            self.assertIsNone(TELEGRAM_ONLY.match(name), f".env.example sets {name}")
        names = [name for _, name, _ in assignments(self.telegram_example)]
        self.assertTrue(names)
        for name in names:
            if name not in {"TRANSCRIPTION_API_KEY", "EVENT_WEBHOOK_URL", "EVENT_WEBHOOK_HEADERS"}:
                self.assertRegex(name, TELEGRAM_ONLY)

    def test_env_example_restates_nothing(self):
        """A copied .env.example changes no default: every line is commented out."""
        self.assertEqual([name for active, name, _ in assignments(self.env_example) if active], [])
        self.assertGreater(len(assignments(self.env_example)), 100)

    def test_telegram_example_sets_only_the_login(self):
        active = [name for active, name, _ in assignments(self.telegram_example) if active]
        self.assertEqual(active, ["TELEGRAM_API_ID", "TELEGRAM_API_HASH", "TELEGRAM_PHONE"])

    def test_examples_use_v10_names_once(self):
        seen: dict[str, str] = {}
        for file, text in (
            (".env.example", self.env_example),
            ("telegram.env.example", self.telegram_example),
        ):
            for _, name, _ in assignments(text):
                with self.subTest(file=file, name=name):
                    self.assertNotIn(name, LEGACY)
                    self.assertIsNone(seen.get(name), f"{name} is set twice")
                    self.assertNotIn(
                        name,
                        {"BACKUP_PATH", "VIEWER_HOST", "VIEWER_PORT"},
                        "compose wires it",
                    )
                    seen[name] = file

    def test_no_value_keeps_an_inline_comment(self):
        """docker run --env-file keeps ``100  # MB`` as the value."""
        for file, text in (
            (".env.example", self.env_example),
            ("telegram.env.example", self.telegram_example),
        ):
            for _, name, value in assignments(text):
                with self.subTest(file=file, name=name):
                    self.assertNotRegex(value, r"\s#")

    def test_synthetic_install_keeps_secrets_out_of_the_viewer(self):
        files = {
            ".env": uncomment(self.env_example),
            "telegram.env": uncomment(self.telegram_example),
        }
        viewer = container_env(self.compose, "telegram-viewer", files)
        backup = container_env(self.compose, "telegram-backup", files)
        self.assertEqual([name for name in viewer if TELEGRAM_ONLY.match(name)], ["SESSION_DIR"])
        self.assertEqual(viewer["SESSION_DIR"], "/tmp/session")
        for name in (
            "TELEGRAM_API_ID",
            "TELEGRAM_API_HASH",
            "TELEGRAM_PHONE",
            "TELEGRAM_PROXY_PASSWORD",
            "TG_ACCOUNT_2_API_HASH_FILE",
        ):
            self.assertIn(name, backup)
            self.assertNotIn(name, viewer)
        self.assertIn("GLOBAL_INCLUDE_CHAT_IDS", backup)
        self.assertNotIn("GLOBAL_INCLUDE_CHAT_IDS", viewer)
        for name in ("VIEWER_PASSWORD", "DB_PATH"):
            self.assertIn(name, viewer)
            self.assertIn(name, backup)

    def test_a_single_9x_env_file_still_wires_both_containers(self):
        """Backup-only values stay out of the viewer even with an unsplit 9.x file."""
        legacy = (
            "TELEGRAM_API_ID=12345678\nTELEGRAM_API_HASH=synthetic-only\n"
            "TELEGRAM_PHONE=+15550100001\nBACKUP_PATH=/data/backups\n"
            "TRANSCRIPTION_API_KEY=synthetic\nEVENT_WEBHOOK_HEADERS=synthetic\nTG_ACCOUNT_1_API_HASH_FILE=/fake\n"
            "VIEWER_HOST=telegram-viewer\nVIEWER_PORT=8000\n"
            'GROUPS_INCLUDE_CHAT_IDS="-1001234567890\n-1009876543210"\n'
        )
        viewer = container_env(self.compose, "telegram-viewer", {".env": legacy})
        backup = container_env(self.compose, "telegram-backup", {".env": legacy})
        self.assertEqual(viewer["VIEWER_HOST"], "0.0.0.0")
        self.assertEqual(backup["VIEWER_HOST"], "telegram-viewer")
        self.assertEqual(backup["GROUPS_INCLUDE_CHAT_IDS"], "-1001234567890\n-1009876543210")
        for key in [
            "TELEGRAM_API_HASH",
            "TG_ACCOUNT_1_API_HASH_FILE",
            "TRANSCRIPTION_API_KEY",
            "EVENT_WEBHOOK_HEADERS",
            "GROUPS_INCLUDE_CHAT_IDS",
        ]:
            self.assertIn(key, backup)
            self.assertNotIn(key, viewer)


class IgnoreFilesTest(unittest.TestCase):
    SECRETS = (
        ".env",
        "telegram.env",
        "telegram.env.bak",
        "prod.env",
        "secrets/tg_api_hash",
        "deploy/telegram.env",
        "deploy/secrets/pg_password",
        "data/session/telegram_backup.session",
    )
    EXAMPLES = (".env.example", "telegram.env.example")

    def test_git_never_tracks_real_env_files(self):
        rules = _read(".gitignore")
        for path in self.SECRETS:
            self.assertTrue(ignored(rules, path), path)
        for path in self.EXAMPLES:
            self.assertFalse(ignored(rules, path), path)

    def test_build_contexts_never_receive_env_files(self):
        root = _read(".dockerignore")
        for path in self.SECRETS:
            self.assertTrue(ignored(root, path), path)
        for path in (
            "rust/Cargo.toml",
            "rust/crates/ta-config/src/lib.rs",
            "telegram_archive/web/static/app.js",
        ):
            self.assertFalse(ignored(root, path), path)

    def test_per_dockerfile_ignores_mirror_the_root(self):
        root = _read(".dockerignore")
        for mirror in sorted((REPO / "rust" / "docker").glob("*.dockerignore")):
            with self.subTest(file=mirror.name):
                self.assertEqual(mirror.read_text(encoding="utf-8"), root)

    def test_matcher_can_fail(self):
        """Guard the guard: a rule set without the new lines lets telegram.env through."""
        self.assertFalse(ignored(".env\n**/.env\n**/.env.*\n", "telegram.env"))
        self.assertTrue(ignored("*.env\n", "deploy/telegram.env"))
        self.assertFalse(ignored("*.env\n!telegram.env\n", "telegram.env"))


if __name__ == "__main__":
    unittest.main()
