# SPDX-License-Identifier: GPL-3.0-or-later
"""Render the stock Compose project with synthetic upgrade settings. No containers."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
COMPOSE = (REPO / "docker-compose.yml").read_text(encoding="utf-8")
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
    "MAX_WS_CONNECTIONS": "200",
    "MAX_WS_SUBSCRIPTIONS_PER_CONNECTION": "16",
    "OIDC_DEFAULT_ACCESS": "none",
    "OIDC_SCOPES": "openid email profile",
    "OIDC_USERNAME_CLAIM": "email",
    "PUSH_NOTIFICATIONS": "basic",
    "SHOW_STATS": "true",
    "STATS_CALCULATION_HOUR": "3",
    "TRANSCRIPTION_ASK_MAX_OPEN": "50",
    "TRANSCRIPTION_ASK_RATE_LIMIT": "30",
    "TRANSCRIPTION_ENABLED": "true",
    "TRUST_PROXY_HEADERS": "false",
    "VAPID_CONTACT": "mailto:admin@example.com",
    "VIEWER_TIMEZONE": "Europe/Madrid",
}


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

    def test_alternate_file_replaces_legacy_paths_and_file_secrets(self):
        services = render(
            "DATABASE_PATH=/data/backups/old.db\nDATABASE_DIR=/data/old\n"
            "DATABASE_URL_FILE=/run/secrets/url\nPOSTGRES_PASSWORD_FILE=/run/secrets/db\n"
            "INTERNAL_PUSH_SECRET_FILE=/run/secrets/push\n",
            alternate="DB_PATH=/data/backups/new.db\nPOSTGRES_PASSWORD=example\nINTERNAL_PUSH_SECRET=example\n",
        )
        self.assert_database(services, {"DB_PATH": "/data/backups/new.db", "POSTGRES_PASSWORD": "example"})
        for role, settings in services.items():
            # Even empty aliases would trigger warnings from the v10 config loader.
            with self.subTest(role=role):
                self.assertIsNone(settings.get("DATABASE_PATH"))
                self.assertIsNone(settings.get("DATABASE_DIR"))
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

    def test_blank_chat_types_stays_blank(self):
        self.assertEqual(render("CHAT_TYPES=\n")["telegram-backup"].get("CHAT_TYPES"), "")


if __name__ == "__main__":
    unittest.main()
