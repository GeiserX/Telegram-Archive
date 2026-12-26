# SPDX-License-Identifier: GPL-3.0-or-later
"""Render the stock Compose project with synthetic upgrade settings. No containers."""

import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
COMPOSE = (REPO / "docker-compose.yml").read_text(encoding="utf-8")
EXAMPLES = [(REPO / name).read_text(encoding="utf-8") for name in (".env.example", "telegram.env.example")]
POSTGRES = {
    "POSTGRES_HOST": "postgres",
    "POSTGRES_PORT": "5432",
    "POSTGRES_DB": "telegram_backup",
    "POSTGRES_USER": "telegram",
}
DB = {"DB_TYPE": "sqlite", "DB_PATH": "/data/backups/telegram_backup.db", **POSTGRES}
VIEWER = {
    "ALLOW_ANONYMOUS_VIEWER": "false",
    "AUTH_PROXY_DEFAULT_ACCESS": "none",
    "AUTH_SESSION_DAYS": "30",
    "CORS_ORIGINS": "*",
    "LOG_LEVEL": "INFO",
    "PUSH_NOTIFICATIONS": "basic",
    "SHOW_STATS": "true",
    "TRANSCRIPTION_ASK_MAX_OPEN": "50",
    "TRANSCRIPTION_ASK_RATE_LIMIT": "30",
    "TRANSCRIPTION_ENABLED": "true",
    "TRUST_PROXY_HEADERS": "false",
    "VAPID_CONTACT": "mailto:admin@example.com",
    "VIEWER_TIMEZONE": "Europe/Madrid",
}

# The names whose values the Compose file of 9.16.1 took from the shell, a stack UI or .env.
SHARED_9X = [
    "DATABASE_URL",
    "DB_PATH",
    "DB_TYPE",
    "INTERNAL_PUSH_SECRET",
    "LOG_LEVEL",
    "POSTGRES_DB",
    "POSTGRES_HOST",
    "POSTGRES_PASSWORD",
    "POSTGRES_PORT",
    "POSTGRES_USER",
    "TRANSCRIPTION_ENABLED",
    "TRANSCRIPTION_URL",
]
BACKUP_9X = [
    "BATCH_SIZE",
    "CHANNELS_EXCLUDE_CHAT_IDS",
    "CHANNELS_INCLUDE_CHAT_IDS",
    "CHAT_IDS",
    "CHAT_TYPES",
    "CHECKPOINT_INTERVAL",
    "DELETION_MODE",
    "DOWNLOAD_CHAT_DESCRIPTION",
    "DOWNLOAD_MEDIA",
    "ENABLE_LISTENER",
    "EVENT_WEBHOOK_ENABLED",
    "GLOBAL_EXCLUDE_CHAT_IDS",
    "GLOBAL_INCLUDE_CHAT_IDS",
    "GROUPS_EXCLUDE_CHAT_IDS",
    "GROUPS_INCLUDE_CHAT_IDS",
    "LOG_CHAT_TITLES",
    "MAX_MEDIA_SIZE_MB",
    "PRIVATE_EXCLUDE_CHAT_IDS",
    "PRIVATE_INCLUDE_CHAT_IDS",
    "SCHEDULE",
    "SESSION_NAME",
    "SKIP_TOPIC_IDS",
    "SYNC_DELETIONS_EDITS",
    "SYNC_DELETIONS_EDITS_DAYS",
    "SYNC_DELETIONS_EDITS_OLDER_PER_RUN",
    "TELEGRAM_API_HASH",
    "TELEGRAM_API_ID",
    "TELEGRAM_PHONE",
    "TELEGRAM_PROXY_ADDR",
    "TELEGRAM_PROXY_PASSWORD",
    "TELEGRAM_PROXY_PORT",
    "TELEGRAM_PROXY_RDNS",
    "TELEGRAM_PROXY_SECRET",
    "TELEGRAM_PROXY_TYPE",
    "TELEGRAM_PROXY_USERNAME",
    "VERIFY_MEDIA",
    "VIEWER_HOST",
    "VIEWER_PORT",
]
VIEWER_9X = [
    "ALLOW_ANONYMOUS_VIEWER",
    "AUTH_PROXY_ADMIN_USERS",
    "AUTH_PROXY_DEFAULT_ACCESS",
    "AUTH_PROXY_HEADER",
    "AUTH_SESSION_DAYS",
    "CORS_ORIGINS",
    "DISPLAY_CHAT_IDS",
    "OIDC_ADMIN_USERS",
    "OIDC_CLIENT_ID",
    "OIDC_CLIENT_SECRET",
    "OIDC_DEFAULT_ACCESS",
    "OIDC_ISSUER",
    "OIDC_REDIRECT_URI",
    "OIDC_SCOPES",
    "OIDC_USERNAME_CLAIM",
    "OIDC_USER_MAP",
    "PUSH_NOTIFICATIONS",
    "SECURE_COOKIES",
    "SHOW_STATS",
    "TRANSCRIPTION_ASK_MAX_OPEN",
    "TRANSCRIPTION_ASK_RATE_LIMIT",
    "TRUST_PROXY_HEADERS",
    "VAPID_CONTACT",
    "VAPID_PRIVATE_KEY",
    "VAPID_PUBLIC_KEY",
    "VIEWER_CHAT_BACKGROUND",
    "VIEWER_DEFAULT_THEME",
    "VIEWER_PASSWORD",
    "VIEWER_TIMEZONE",
    "VIEWER_USERNAME",
]
# telegram.env can hold these, and a line under environment: would hide its value.
SECOND_NAMES = {name for name in BACKUP_9X if name.startswith("TELEGRAM_")}
# Names that the 9.16.1 file did not pass, so a shell value can newly change them.
# Each one needs a reason. Every other setting keeps its 9.16.1 source.
NEW_SHARED = {
    # Both services must agree. A file that is not in the container stops the start.
    "DATABASE_URL_FILE",
    "INTERNAL_PUSH_SECRET_FILE",
    "POSTGRES_PASSWORD_FILE",
}
NEW_VIEWER = {
    # 9.x cannot read a setting from a file. A missing file stops the start.
    "DISPLAY_CHAT_IDS_FILE",
    "OIDC_CLIENT_SECRET_FILE",
    "VAPID_PRIVATE_KEY_FILE",
    "VIEWER_PASSWORD_FILE",
    # The 10.0 viewer converts the backup's local times, so it needs the backup's zone.
    "TZ",
}


def uncomment(compose: str, comment: str) -> str:
    """Enable the commented block below each `comment`, up to the next line of prose."""
    out, inside = [], False
    for line in compose.splitlines():
        code = re.fullmatch(r"( *)# ((?: *- | +|[a-z][\w-]*:(?: |$)).*)", line)
        if inside and code:
            line = code.group(1) + code.group(2)
        elif not (inside and line.strip() == "#"):
            inside = line.strip() == comment
        out.append(line)
    return "\n".join(out) + "\n"


def render(
    dotenv: str = "",
    *,
    shell: dict[str, str] | None = None,
    alternate: str | None = None,
    telegram: str = "",
    compose: str = COMPOSE,
) -> dict[str, dict[str, str | None]]:
    # Keep the caller's project, settings and credentials out of the render.
    keep = ("PATH", "HOME", "USERPROFILE", "SYSTEMROOT", "PROGRAMFILES", "PROGRAMDATA", "TEMP", "TMPDIR")
    env = {k: os.environ[k] for k in keep if k in os.environ}
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / "docker-compose.yml").write_text(compose, encoding="utf-8")
        (root / ".env").write_text(dotenv, encoding="utf-8")
        if telegram:
            (root / "telegram.env").write_text(telegram, encoding="utf-8")
        args = ["docker", "compose", "-p", "upgrade"]
        if alternate is not None:
            (root / "alternate.env").write_text(alternate, encoding="utf-8")
            args.extend(["--env-file", "alternate.env"])
        output = subprocess.check_output([*args, "config", "--format", "json"], cwd=root, env=env | (shell or {}))
        return {name: service["environment"] for name, service in json.loads(output)["services"].items()}


class ComposeUpgradeTest(unittest.TestCase):
    def assert_database(self, services, expected):
        backup = services["telegram-backup"]
        viewer = services["telegram-viewer"]
        db_keys = {k for k in backup.keys() | viewer.keys() if k.startswith(("DATABASE_", "DB_", "POSTGRES_"))}
        keys = set(DB) | set(expected) | db_keys
        for key in sorted(keys):
            with self.subTest(setting=key):
                self.assertEqual(backup.get(key), viewer.get(key), key)
                if key in expected:
                    self.assertEqual(backup.get(key), expected[key], key)

    def test_unsplit_legacy_file(self):
        settings = dict(DB, DB_TYPE="postgresql", POSTGRES_HOST="db", POSTGRES_PORT="5433", POSTGRES_PASSWORD="example")
        services = render("TELEGRAM_API_HASH=legacy\n" + "".join(f"{k}={v}\n" for k, v in settings.items()))
        self.assert_database(services, settings)
        self.assertEqual(services["telegram-backup"]["TELEGRAM_API_HASH"], "legacy")
        self.assertNotIn("TELEGRAM_API_HASH", services["telegram-viewer"])

    def test_shell_overrides(self):
        overrides = {"DB_PATH": "/data/backups/alternate.db", "DATABASE_URL": "sqlite:////data/backups/other.db"}
        services = render(
            "DB_PATH=/data/backups/original.db\nDATABASE_URL=sqlite:////data/backups/old.db\n", shell=overrides
        )
        self.assert_database(services, overrides)

    def test_alternate_env_file(self):
        settings = dict(DB, DB_TYPE="postgresql", POSTGRES_HOST="other", POSTGRES_PASSWORD_FILE="/run/secrets/db")
        services = render(
            "DATABASE_URL=sqlite:////data/backups/old.db\nPOSTGRES_HOST=old\n",
            alternate="CHAT_IDS=17\n" + "".join(f"{k}={v}\n" for k, v in settings.items()),
        )
        self.assert_database(services, settings)
        self.assertFalse(services["telegram-backup"].get("DATABASE_URL"))
        self.assertEqual(services["telegram-backup"].get("CHAT_IDS"), "17")

    def test_a_shell_value_cannot_move_the_archive_with_an_older_name(self):
        other = {"DATABASE_PATH": "/data/backups/shadow.db", "DATABASE_DIR": "/data/shadow"}
        alternate = "".join(f"{name}={value}\n" for name, value in other.items())
        for source, own in (
            ({"shell": other}, "/data/a.db"),
            ({"alternate": f"DB_PATH=/data/a.db\n{alternate}"}, "/data/a.db"),
        ):
            services = render(f"DB_PATH={own}\n", **source)
            self.assert_database(services, {"DB_PATH": own})
            for role, settings in services.items():
                for name in other:
                    with self.subTest(source=[*source], role=role, setting=name):
                        self.assertIsNone(settings.get(name))
        # In .env an older name reaches the backup alone, as in 9.16.1.
        services = render("DATABASE_PATH=/data/backups/old.db\n", shell=other)
        self.assertEqual(services["telegram-backup"].get("DATABASE_PATH"), "/data/backups/old.db")
        self.assertIsNone(services["telegram-viewer"].get("DATABASE_PATH"))

    def test_alternate_file_replaces_file_secrets(self):
        services = render(
            "DATABASE_URL_FILE=/run/secrets/url\nPOSTGRES_PASSWORD_FILE=/run/secrets/db\n"
            "INTERNAL_PUSH_SECRET_FILE=/run/secrets/push\n",
            alternate="DB_PATH=/data/backups/new.db\nPOSTGRES_PASSWORD=example\nINTERNAL_PUSH_SECRET=example\n",
        )
        self.assert_database(services, {"DB_PATH": "/data/backups/new.db", "POSTGRES_PASSWORD": "example"})
        for role, settings in services.items():
            with self.subTest(role=role):
                self.assertEqual(settings.get("INTERNAL_PUSH_SECRET"), "example")
            for key in ("DATABASE_URL_FILE", "POSTGRES_PASSWORD_FILE", "INTERNAL_PUSH_SECRET_FILE"):
                with self.subTest(role=role, setting=key):
                    self.assertEqual(settings.get(key), "", key)

    def test_session_name_example_uses_the_project_environment(self):
        example = (REPO / ".env.example").read_text(encoding="utf-8").splitlines()
        login = (REPO / "telegram.env.example").read_text(encoding="utf-8").splitlines()
        line = "# SESSION_NAME=telegram_backup"
        self.assertEqual(example.count(line), 1, "SESSION_NAME in .env.example")
        self.assertNotIn(line, login)
        services = render("SESSION_NAME=archive", telegram="TELEGRAM_API_ID=123")
        self.assertEqual(services["telegram-backup"]["SESSION_NAME"], "archive")
        self.assertNotIn("SESSION_NAME", services["telegram-viewer"])

    def test_shell_whitelist_survives_exclusion_cleanup_settings(self):
        services = render("GLOBAL_EXCLUDE_CHAT_IDS=42\nEXCLUDE_DELETE_EXISTING=true\n", shell={"CHAT_IDS": "42"})
        backup = services["telegram-backup"]
        self.assertEqual(backup.get("CHAT_IDS"), "42")
        self.assertEqual(backup["GLOBAL_EXCLUDE_CHAT_IDS"], "42")
        self.assertEqual(backup["EXCLUDE_DELETE_EXISTING"], "true")

    def test_only_dotenv_turns_on_a_switch_that_deletes(self):
        switches = ("EXCLUDE_DELETE_EXISTING", "SKIP_MEDIA_DELETE_EXISTING", "YOUTUBE_VIDEOS_DELETE_EXISTING")
        for own, other in (("false", "true"), ("true", "false")):
            dotenv = "".join(f"{name}={own}\n" for name in switches)
            values = dict.fromkeys(switches, other)
            alternate = "".join(f"{name}={other}\n" for name in switches)
            for source, services in (
                ("shell", render(dotenv, shell=values)),
                ("--env-file", render(dotenv, alternate=alternate)),
            ):
                for name in switches:
                    with self.subTest(setting=name, own=own, source=source):
                        self.assertEqual(services["telegram-backup"].get(name), own)
        for name in switches:
            with self.subTest(setting=name, own=None):
                self.assertIsNone(render(shell=dict.fromkeys(switches, "true"))["telegram-backup"].get(name))

    def test_a_shell_value_changes_no_other_setting_than_in_9x(self):
        """Give every name in the shipped files a shell value and see which ones the containers take."""
        words = re.findall(r"\b[A-Z][A-Z0-9_]+\b", "\n".join([COMPOSE, *EXAMPLES]))
        names = {word for word in words if word not in ("PATH", "HOME") and not word.startswith("COMPOSE_")}
        self.assertGreater(len(names), 100)
        before, after = render(), render(shell={name: f"shell-{name}" for name in names})
        old = {
            "telegram-backup": {f"COMPOSE_{n}" if n in SECOND_NAMES else n for n in SHARED_9X + BACKUP_9X} | NEW_SHARED,
            "telegram-viewer": {*SHARED_9X, *VIEWER_9X} | NEW_SHARED | NEW_VIEWER,
        }
        for service, allowed in old.items():
            with self.subTest(service=service):
                now, base = after[service], before[service]
                self.assertEqual({name for name in now if now[name] != base.get(name)}, allowed)

    def test_capture_overrides(self):
        settings = {
            "SESSION_NAME": "alt",
            "GLOBAL_EXCLUDE_CHAT_IDS": "7",
            "ENABLE_LISTENER": "false",
            "BATCH_SIZE": "32",
        }
        backup = render("GLOBAL_EXCLUDE_CHAT_IDS=12\n", shell=settings)["telegram-backup"]
        for key, value in settings.items():
            with self.subTest(setting=key):
                self.assertEqual(backup.get(key), value, key)

    def test_blank_values(self):
        services = render("SESSION_NAME=\n" + "".join(f"{k}=\n" for k in DB | VIEWER))
        self.assert_database(services, DB)
        for key, default in VIEWER.items():
            with self.subTest(setting=key):
                self.assertEqual(services["telegram-viewer"].get(key), default, key)
        self.assertEqual(services["telegram-backup"].get("SESSION_NAME"), "telegram_backup")

    def test_postgres_service(self):
        self.assert_database(render("DB_TYPE=postgresql\n"), dict(POSTGRES, DB_TYPE="postgresql"))

    def test_the_postgres_comments_are_enough(self):
        text = COMPOSE
        for comment, places in {
            "# Uncomment to use PostgreSQL": 2,
            "# Reuse the 9.x postgres_data volume by keeping the same project directory or -p name.": 1,
            "# Uncomment for PostgreSQL persistent storage": 1,
        }.items():
            self.assertEqual(text.count(comment + "\n"), places, comment)
            text = uncomment(text, comment)
        shell = {"DB_TYPE": "postgresql", "POSTGRES_PASSWORD": "example"}
        services = render(shell=shell, compose=text)
        self.assertEqual(set(services), {"postgres", "telegram-backup", "telegram-viewer"})
        self.assertEqual(text.count("\n    depends_on:\n      postgres:\n"), 2)

        # The secrets lines need the block at the end of the file, and say so.
        comment = "# Only with the secrets block at the end of this file"
        self.assertEqual(text.count(comment + "\n"), 2)
        text = uncomment(text, comment)
        with self.assertRaises(subprocess.CalledProcessError):
            render(shell=shell, compose=text)
        render(shell=shell, compose=uncomment(text, "# readable by UID 1000."))

    def test_split_login_wins_only_in_backup(self):
        services = render(
            "TELEGRAM_API_HASH=legacy\nSESSION_NAME=archive\n",
            telegram="TELEGRAM_API_HASH=split\nTELEGRAM_API_ID=123\nTELEGRAM_PHONE=example\n",
        )
        backup = services["telegram-backup"]
        self.assertEqual(backup.get("SESSION_NAME"), "archive")
        self.assertEqual(backup.get("TELEGRAM_API_HASH"), "split")
        for key in ("TELEGRAM_API_ID", "TELEGRAM_API_HASH", "TELEGRAM_PHONE"):
            self.assertTrue(backup.get(key))
            self.assertNotIn(key, services["telegram-viewer"])

    @staticmethod
    def with_restricted_viewer() -> str:
        # Enable the shipped example and its secret without starting any services.
        start = COMPOSE.index("  # telegram-channel-viewer:")
        end = COMPOSE.index("\n\n", start)
        example = COMPOSE[start:end].replace("  # ", "  ")
        compose = COMPOSE[:start] + example + COMPOSE[end:]
        compose = compose.replace("\n# secrets:\n", "\nsecrets:\n")
        compose = compose.replace("#   channel_viewer_password:", "  channel_viewer_password:")
        return compose

    def test_legacy_settings_cannot_enable_viewer_commands_or_callback(self):
        settings = {
            "MEDIA_OPEN_CMD": "x",
            "MEDIA_OPEN_PATH_CMD": "y",
            "TRANSCRIPTION_WEBHOOK_SECRET": "whsec_example",
            "TRANSCRIPTION_WEBHOOK_SECRET_FILE": "/run/secrets/callback",
        }
        services = render(
            "TRANSCRIPTION_ENABLED=true\n" + "".join(f"{k}={v}\n" for k, v in settings.items()),
            compose=self.with_restricted_viewer(),
        )
        self.assertEqual(services["telegram-viewer"]["TRANSCRIPTION_ENABLED"], "true")
        for viewer in ("telegram-viewer", "telegram-channel-viewer"):
            for key in settings:
                with self.subTest(viewer=viewer, setting=key):
                    self.assertIsNone(services[viewer].get(key), key)

    def test_restricted_viewer_has_its_own_login(self):
        services = render(
            "TELEGRAM_API_HASH=example\nTELEGRAM_PROXY_PASSWORD=example\nTG_ACCOUNT_1_API_HASH=example\n"
            "TRANSCRIPTION_API_KEY=example\nVIEWER_USERNAME=main\nVIEWER_PASSWORD=main-password\n"
            "CORS_ORIGINS=\nVIEWER_TIMEZONE=\nLOG_LEVEL=\nPUSH_NOTIFICATIONS=\nVAPID_CONTACT=\n"
            "ALLOW_ANONYMOUS_VIEWER=true\nDISPLAY_CHAT_IDS_FILE=/run/secrets/main_chats\n",
            shell={"DB_PATH": "/data/backups/alternate.db"},
            compose=self.with_restricted_viewer(),
        )
        main = services["telegram-viewer"]
        restricted = services["telegram-channel-viewer"]
        for key in ("CORS_ORIGINS", "VIEWER_TIMEZONE", "LOG_LEVEL", "PUSH_NOTIFICATIONS", "VAPID_CONTACT"):
            with self.subTest(setting=key):
                self.assertEqual(restricted.get(key), VIEWER[key], key)
                self.assertEqual(main.get(key), VIEWER[key], key)
        self.assertEqual(main["VIEWER_PASSWORD"], "main-password")
        self.assertFalse(main.get("VIEWER_PASSWORD_FILE"))
        self.assertEqual(restricted["VIEWER_PASSWORD_FILE"], "/run/secrets/channel_viewer_password")
        self.assertEqual(restricted["VIEWER_USERNAME"], "public_viewer")
        self.assertEqual(restricted["DISPLAY_CHAT_IDS"], "-1001234567890,-1009876543210")
        for key in (
            "VIEWER_PASSWORD",
            "ALLOW_ANONYMOUS_VIEWER",
            "DISPLAY_CHAT_IDS_FILE",
            "TELEGRAM_API_HASH",
            "TELEGRAM_PROXY_PASSWORD",
            "TG_ACCOUNT_1_API_HASH",
            "TRANSCRIPTION_API_KEY",
        ):
            with self.subTest(setting=key):
                self.assertIsNone(restricted.get(key), key)
        self.assertEqual(restricted.get("DB_PATH"), main["DB_PATH"])

    def test_every_shell_value_of_9x_still_arrives(self):
        names = {"telegram-backup": SHARED_9X + BACKUP_9X, "telegram-viewer": SHARED_9X + VIEWER_9X}
        values = {name: f"shell-{name}" for name in SHARED_9X + BACKUP_9X + VIEWER_9X}
        for dotenv in ("", "".join(f"{name}=\n" for name in values)):
            for service, settings in render(dotenv, shell=values).items():
                for name in names[service]:
                    with self.subTest(service=service, setting=name, blank_dotenv=bool(dotenv)):
                        key = f"COMPOSE_{name}" if name in SECOND_NAMES else name
                        self.assertEqual(settings.get(key), values[name])

    def test_no_second_name_hides_telegram_env_or_reaches_the_viewer(self):
        self.assertEqual(len(SECOND_NAMES), 10)
        login = "".join(f"{name}=file-{name}\n" for name in sorted(SECOND_NAMES))
        services = render(telegram=login, shell={name: "shell" for name in SECOND_NAMES})
        for name in sorted(SECOND_NAMES):
            with self.subTest(setting=name):
                self.assertEqual(services["telegram-backup"][name], f"file-{name}")
                self.assertEqual(services["telegram-backup"][f"COMPOSE_{name}"], "shell")
                self.assertNotIn(name, services["telegram-viewer"])
        self.assertEqual([name for name in services["telegram-viewer"] if name.startswith("COMPOSE_")], [])

    def test_chat_types_follow_the_9x_file(self):
        # The shell wins over .env, and an unset or blank value is the default.
        default = "private,groups,channels"
        for dotenv, shell, wanted in (
            ("", {}, default),
            ("CHAT_TYPES=\n", {}, default),
            ("CHAT_TYPES=groups\n", {}, "groups"),
            ("CHAT_TYPES=groups\n", {"CHAT_TYPES": "private"}, "private"),
        ):
            with self.subTest(dotenv=dotenv, shell=shell):
                self.assertEqual(render(dotenv, shell=shell)["telegram-backup"]["CHAT_TYPES"], wanted)


if __name__ == "__main__":
    unittest.main()
