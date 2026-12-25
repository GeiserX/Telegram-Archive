# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the v10 configuration loader as a process and check the approved semantics.

Every value is synthetic. Each test builds a disposable directory and passes a
minimal environment, so no real setting, credential or session reaches the
binary. Every ``config`` command must leave that directory unchanged.

Required: ``TA_UPGRADE_CLI``, the absolute path of a built ``telegram-archive``.
Optional:

- ``TA_UPGRADE_ENTRYPOINTS``: a directory with ``start-archive.sh`` and
  ``start-viewer.sh``. It enables the legacy command tests.
- ``TA_UPGRADE_REVISION``: the schema revision in the database marker (``044``).
- ``TA_UPGRADE_SANDBOX=1``: on macOS, run each process under ``sandbox-exec``
  with networking denied and writes allowed only inside the test directory.
- ``TA_UPGRADE_SCRATCH``: the parent of the disposable directories.

Run from the checkout root::

    TA_UPGRADE_CLI=$PWD/rust/target/debug/telegram-archive \\
        python3 -m unittest rust.parity.upgrade.test_v10_config
"""

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from dataclasses import dataclass
from pathlib import Path

CLI = os.environ.get("TA_UPGRADE_CLI", "")
ENTRYPOINTS = os.environ.get("TA_UPGRADE_ENTRYPOINTS", "")
REVISION = os.environ.get("TA_UPGRADE_REVISION", "044")
SANDBOX = os.environ.get("TA_UPGRADE_SANDBOX") == "1" and sys.platform == "darwin"
SCRATCH = os.environ.get("TA_UPGRADE_SCRATCH") or None
TIMEOUT = 60

# A container forces container mode, which skips native .env discovery.
IN_CONTAINER = Path("/.dockerenv").exists() or Path("/run/.containerenv").exists()
IS_ROOT = hasattr(os, "geteuid") and os.geteuid() == 0

API_HASH = "5eed" * 8
PHONE = "+15550142857"
PHONE_MIDDLE = "5501428"
ACCOUNT_PHONE = "+15550163749"
CANARY = "syncanary"
MARKER = ".telegram-archive-database.json"

RENAMED_LISTS = [
    ("INCLUDE_CHAT_IDS", "GLOBAL_INCLUDE_CHAT_IDS"),
    ("EXCLUDE_CHAT_IDS", "GLOBAL_EXCLUDE_CHAT_IDS"),
    ("INCLUDE_FOLDER_IDS", "GLOBAL_INCLUDE_FOLDER_IDS"),
]
IGNORED = ["LISTEN_ALBUMS", "AVATAR_REFRESH_HOURS", "MASS_OPERATION_BUFFER_DELAY", "ALEMBIC_CONFIG"]
STRICT_BOOLEANS = ["ALLOW_ANONYMOUS_VIEWER", "TRUST_PROXY_HEADERS", "DB_ECHO"]

MISMATCH = "Viewer and backup database locations or revisions differ."
MATCHES = (
    "notice: The PostgreSQL host, port, database and schema revision match those the backup recorded. "
    "This check does not connect to PostgreSQL."
)
UNVERIFIED = "The backup database location could not be verified."
LEGACY_PYTHON = "Running the legacy Python command as archive-tg."
LEGACY_UVICORN = "Running the legacy Uvicorn command as archive-tg viewer."

_binary_dir = None
_binary = None


def setUpModule():
    global _binary_dir, _binary
    if not CLI:
        raise unittest.SkipTest("set TA_UPGRADE_CLI to the absolute path of a built telegram-archive")
    source = Path(CLI)
    if not source.is_absolute() or not source.is_file() or not os.access(source, os.X_OK):
        raise unittest.SkipTest("TA_UPGRADE_CLI must be an absolute path to an executable file")
    _binary_dir = os.path.realpath(tempfile.mkdtemp(prefix="ta-v10-bin-", dir=SCRATCH))
    _binary = place_binary(source, Path(_binary_dir))


def tearDownModule():
    if _binary_dir:
        shutil.rmtree(_binary_dir, ignore_errors=True)


def place_binary(source, directory):
    """Link or copy the binary, so native discovery never starts in the checkout."""
    directory.mkdir(parents=True, exist_ok=True)
    target = directory / "telegram-archive"
    try:
        os.link(source, target)
    except OSError:
        shutil.copy2(source, target)
    return target


@dataclass
class Result:
    code: int
    out: str
    err: str

    @property
    def text(self):
        return self.out + self.err

    def json(self):
        return json.loads(self.out)


def snapshot(root):
    """Names, kinds, sizes, modes, mtimes and content digests below root."""
    state = {}
    for path in sorted(root.rglob("*")):
        info = path.lstat()
        entry = (stat.S_IFMT(info.st_mode), stat.S_IMODE(info.st_mode), info.st_size, info.st_mtime_ns)
        if stat.S_ISREG(info.st_mode) and info.st_size <= 4 * 1024 * 1024 and os.access(path, os.R_OK):
            entry += (hashlib.sha256(path.read_bytes()).hexdigest(),)
        state[str(path.relative_to(root))] = entry
    root_info = root.stat()
    state["."] = (root_info.st_mtime_ns,)
    return state


def sandbox_profile(root):
    real = os.path.realpath(root)
    return (
        "(version 1)(allow default)(deny network*)"
        '(deny file-write* (subpath "/"))'
        f'(allow file-write* (subpath "{real}") (subpath "/dev"))'
    )


def docs_table(text):
    """Parse `config docs` into {name: (default, used_by, kind, section)}."""
    rows = {}
    section = ""
    pattern = re.compile(r"^\| `([^`]+)` \| (.*?) \| (backup, viewer|backup|viewer|—) \| ([^|]*) \|")
    for line in text.splitlines():
        if line.startswith("## "):
            section = line[3:].strip()
            continue
        match = pattern.match(line)
        if match:
            name, default, used, kind = match.groups()
            rows[name] = (default, used, kind, section)
    return rows


def settings(result):
    return {entry["name"]: entry for entry in result.json().get("settings", [])}


def lines_starting(text, prefix):
    return [line for line in text.splitlines() if line.startswith(prefix)]


def migrate_sections(text):
    """Split `config migrate` output into its .env and telegram.env parts."""
    marker = "# ===== telegram.env"
    head, _, tail = text.partition(marker)
    return head, marker + tail


class Case(unittest.TestCase):
    """One disposable directory and one minimal environment per test."""

    def setUp(self):
        # Canonical paths keep discovery and marker comparisons stable on macOS.
        self.root = Path(os.path.realpath(tempfile.mkdtemp(prefix="ta-v10-cfg-", dir=SCRATCH)))
        self.addCleanup(self._remove)
        for name in ("home", "tmp", "work", "data"):
            (self.root / name).mkdir()
        self.backup_path = self.root / "data" / "backups"
        self.base = {
            "HOME": str(self.root / "home"),
            "TMPDIR": str(self.root / "tmp"),
            "PATH": "/usr/bin:/bin",
            "BACKUP_PATH": str(self.backup_path),
            "HEARTBEAT_FILE": str(self.root / "heartbeat"),
        }

    def _remove(self):
        for path in [self.root, *self.root.rglob("*")]:
            if path.is_dir() and not path.is_symlink():
                try:
                    path.chmod(0o700)
                except OSError:
                    pass
        shutil.rmtree(self.root, ignore_errors=True)

    def backup_env(self, **extra):
        env = dict(self.base, TELEGRAM_API_ID="12345", TELEGRAM_API_HASH=API_HASH, TELEGRAM_PHONE=PHONE)
        env.update(extra)
        return env

    def viewer_env(self, **extra):
        env = dict(self.base, ALLOW_ANONYMOUS_VIEWER="true")
        env.update(extra)
        return env

    def write(self, relative, content):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, bytes):
            path.write_bytes(content)
        else:
            path.write_text(content, encoding="utf-8")
        return path

    def run_cli(self, args, env, *, container=True, cwd=None, binary=None, unchanged=True, argv0=None):
        env = {key: value for key, value in env.items() if value is not None}
        if container:
            env["TA_CONTAINER_MIGRATE"] = "1"
        command = [str(binary or _binary), *args] if argv0 is None else [*argv0, *args]
        if SANDBOX:
            command = ["/usr/bin/sandbox-exec", "-p", sandbox_profile(self.root), *command]
        before = snapshot(self.root) if unchanged else None
        try:
            done = subprocess.run(
                command,
                cwd=cwd or self.root / "work",
                env=env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                timeout=TIMEOUT,
            )
        except subprocess.TimeoutExpired:
            self.fail(f"{args!r} did not finish within {TIMEOUT} s")
        result = Result(
            done.returncode,
            done.stdout.decode("utf-8", "replace"),
            done.stderr.decode("utf-8", "replace"),
        )
        if unchanged:
            self.assertEqual(before, snapshot(self.root), f"{args!r} changed the scratch directory")
        return result

    def config(self, args, env, role="backup", **kwargs):
        prefix = ["viewer"] if role == "viewer" else []
        return self.run_cli([*prefix, "config", *args], env, **kwargs)

    def docs(self):
        result = self.run_cli(["config", "docs"], self.base)
        self.assertEqual(result.code, 0, result.err)
        return docs_table(result.out)


class CommandSurface(Case):
    def test_version_and_docs_need_no_settings(self):
        result = self.run_cli(["--version"], {"PATH": "/usr/bin:/bin"})
        self.assertEqual(result.code, 0, result.err)
        self.assertTrue(result.out.startswith("Archive-TG "))
        clean = self.run_cli(["config", "docs"], self.base)
        broken = self.run_cli(["config", "docs"], dict(self.base, BATCH_SIZE="broken", CHAT_IDS="abc"))
        self.assertEqual(clean.code, 0, clean.err)
        self.assertEqual(clean.out, broken.out)
        self.assertIn("# Environment variables", clean.out)

    def test_docs_hold_the_v10_names_and_list_ignored_names(self):
        table = self.docs()
        for old, new in [*RENAMED_LISTS, ("DATABASE_PATH", "DB_PATH"), ("DATABASE_DIR", "DB_PATH")]:
            self.assertIn(new, table)
            self.assertNotIn(old, table, f"{old} must not be documented as a v10 setting")
        for name in IGNORED:
            self.assertEqual(table[name][3], "Ignored names", name)
        for name in ("TELEGRAM_API_HASH", "VIEWER_PASSWORD", "DATABASE_URL", "OIDC_CLIENT_SECRET"):
            self.assertIn("secret", table[name][2], name)
            self.assertIn("_FILE", table[name][2], name)
        self.assertIn("TG_ACCOUNT_<N>_API_HASH", table)

    def test_usage_mistakes_exit_two(self):
        env = self.backup_env()
        for args in (
            ["check", "--for", "8"],
            ["check", "--for"],
            ["check", "--loose"],
            ["show", "--yaml"],
            ["migrate", "--write"],
            ["docs", "extra"],
            ["unknown"],
        ):
            result = self.config(args, env)
            self.assertEqual(result.code, 2, f"{args}: {result.text}")
            self.assertEqual(result.out, "", args)
        result = self.run_cli(["--env-file", "a.env", "--env-file", "b.env", "config", "check"], env)
        self.assertEqual(result.code, 2, result.text)
        result = self.run_cli(["viewer", "unexpected"], self.viewer_env())
        self.assertEqual(result.code, 2, result.text)

    def test_help_exits_zero(self):
        for args in (["--help"], ["check", "--help"], ["help"]):
            result = self.config(args, self.backup_env())
            self.assertEqual(result.code, 0, f"{args}: {result.text}")
            self.assertIn("usage: archive-tg config", result.out)


class CheckExitCodes(Case):
    def test_valid_warning_and_strict(self):
        env = self.backup_env()
        result = self.config(["check"], env)
        self.assertEqual(result.code, 0, result.text)
        self.assertIn("config check (backup): valid (0 errors", result.out)
        warned = self.config(["check"], dict(env, LISTEN_ALBUMS="garbage"))
        self.assertEqual(warned.code, 0, warned.text)
        self.assertIn("warning: LISTEN_ALBUMS is ignored in v10. Remove it.", warned.out)
        strict = self.config(["check", "--strict"], dict(env, LISTEN_ALBUMS="garbage"))
        self.assertEqual(strict.code, 1, strict.text)
        self.assertIn("invalid under --strict", strict.out)

    def test_session_name_requires_a_filename_before_startup(self):
        default = self.config(["check"], self.backup_env())
        self.assertEqual(default.code, 0, default.text)
        for invalid in ("", "work/", ".", "..", "work/.", "work/.."):
            with self.subTest(name=invalid):
                result = self.config(["check"], self.backup_env(SESSION_NAME=invalid))
                self.assertEqual(result.code, 1, result.text)
                self.assertIn("SESSION_NAME", result.text)

    def test_backup_check_requires_credentials(self):
        result = self.config(["check"], self.base)
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("missing required Telegram credentials", result.out)

    def test_ignored_names_with_bad_values_do_not_stop_startup(self):
        for role, env in (("backup", self.backup_env()), ("viewer", self.viewer_env())):
            values = {name: "not a valid value" for name in IGNORED}
            result = self.config(["check"], dict(env, **values), role=role)
            self.assertEqual(result.code, 0, f"{role}: {result.text}")
            for name in values:
                self.assertIn(f"{name} is ignored in v10", result.out, f"{role} {name}")


class RoleDifferences(Case):
    def test_backup_never_validates_viewer_settings(self):
        env = self.backup_env(
            AUTH_SESSION_DAYS="abc",
            MAX_WS_CONNECTIONS="-1",
            MAX_WS_SUBSCRIPTIONS_PER_CONNECTION="x",
            ALLOW_ANONYMOUS_VIEWER="1",
            TRUST_PROXY_HEADERS="yes",
            OIDC_ISSUER="https://id.invalid",
        )
        result = self.config(["check"], env)
        self.assertEqual(result.code, 0, result.text)
        for name in ("AUTH_SESSION_DAYS", "MAX_WS", "ALLOW_ANONYMOUS_VIEWER", "TRUST_PROXY_HEADERS", "OIDC"):
            self.assertNotIn(name, result.out)

    def test_viewer_never_validates_backup_settings(self):
        env = self.viewer_env(
            BATCH_SIZE="bad",
            DELETION_MODE="maybe",
            CHAT_IDS="abc",
            SCHEDULE="not cron",
            TG_ACCOUNT_1_API_ID="x",
            TG_ACCOUNT_3_LABEL="gap",
            TELEGRAM_PROXY_TYPE="socks5",
        )
        result = self.config(["check"], env, role="viewer")
        self.assertEqual(result.code, 0, result.text)
        self.assertIn("config check (viewer): valid", result.out)
        for name in ("BATCH_SIZE", "DELETION_MODE", "CHAT_IDS", "SCHEDULE", "TG_ACCOUNT_", "PROXY"):
            self.assertNotIn(f"error: {name}", result.out)

    def test_each_role_reports_its_own_problems(self):
        viewer = self.config(["check"], self.viewer_env(AUTH_SESSION_DAYS="abc"), role="viewer")
        self.assertEqual(viewer.code, 1, viewer.text)
        self.assertIn("AUTH_SESSION_DAYS", viewer.out)
        backup = self.config(["check"], self.backup_env(BATCH_SIZE="bad"))
        self.assertEqual(backup.code, 1, backup.text)
        self.assertIn("BATCH_SIZE", backup.out)

    def test_shared_settings_are_checked_by_both_roles(self):
        for role, env in (("backup", self.backup_env()), ("viewer", self.viewer_env())):
            result = self.config(["check"], dict(env, DATABASE_TIMEOUT="loud"), role=role)
            self.assertEqual(result.code, 0, f"{role}: {result.text}")
            self.assertIn("DATABASE_TIMEOUT is invalid. Using 60.", result.out, role)
            result = self.config(["check"], dict(env, DB_ECHO="1"), role=role)
            self.assertEqual(result.code, 1, f"{role}: {result.text}")
            self.assertIn("DB_ECHO", result.out, role)

    def test_only_the_backup_reads_log_level(self):
        result = self.config(["check"], self.backup_env(LOG_LEVEL="loud"))
        self.assertEqual(result.code, 0, result.text)
        self.assertIn("LOG_LEVEL is invalid. Using INFO.", result.out)
        result = self.config(["check"], self.viewer_env(LOG_LEVEL="loud"), role="viewer")
        self.assertEqual(result.code, 0, result.text)
        self.assertNotIn("LOG_LEVEL", result.text)

    def test_show_all_lists_only_the_settings_of_the_role(self):
        table = self.docs()
        backup_only = {name for name, row in table.items() if row[1] == "backup" and "<" not in name}
        viewer_only = {name for name, row in table.items() if row[1] == "viewer" and "<" not in name}
        self.assertTrue(backup_only and viewer_only)
        viewer = settings(self.config(["show", "--all", "--json"], self.viewer_env(), role="viewer"))
        backup = settings(self.config(["show", "--all", "--json"], self.backup_env()))
        self.assertFalse(backup_only & viewer.keys(), backup_only & viewer.keys())
        self.assertFalse(viewer_only & backup.keys(), viewer_only & backup.keys())
        self.assertIn("BACKUP_PATH", viewer)
        self.assertIn("BACKUP_PATH", backup)
        self.assertIn("AUTH_SESSION_DAYS", viewer)
        self.assertIn("BATCH_SIZE", backup)

    def test_booleans_that_9x_read_as_false_stop_startup(self):
        for name in STRICT_BOOLEANS:
            role = "backup" if name == "DB_ECHO" else "viewer"
            base = self.backup_env() if role == "backup" else self.viewer_env()
            for value in ("1", "yes", "on", " TRUE "):
                result = self.config(["check"], dict(base, **{name: value}), role=role)
                self.assertEqual(result.code, 1, f"{name}={value!r}: {result.text}")
                shown = value if value == value.strip() else f'"{value}"'
                self.assertIn(
                    f"{name}={shown}: 9.x read this value as false; set true or false explicitly.", result.out
                )
            for value in ("true", "TRUE", "false", "0", "no", ""):
                result = self.config(["check"], dict(base, **{name: value}), role=role)
                self.assertNotIn("9.x read this value as false", result.out, f"{name}={value!r}")

    def test_secure_cookies_keeps_three_states(self):
        for value in ("true", "false", "0", "auto", ""):
            result = self.config(["check"], self.viewer_env(SECURE_COOKIES=value), role="viewer")
            self.assertEqual(result.code, 0, f"SECURE_COOKIES={value!r}: {result.text}")

    def test_viewer_cross_checks(self):
        result = self.config(["check"], self.viewer_env(VIEWER_USERNAME="synthetic"), role="viewer")
        self.assertIn("Set VIEWER_PASSWORD with VIEWER_USERNAME.", result.out)
        # As in 9.x, an incomplete OIDC setup leaves single sign-on off and
        # password login on, so it is a warning, not an error.
        result = self.config(["check"], self.viewer_env(OIDC_ISSUER="https://id.invalid"), role="viewer")
        self.assertEqual(result.code, 0, result.text)
        self.assertIn(
            "OIDC_* is set but incomplete, single sign-on is OFF; "
            "missing: OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, OIDC_REDIRECT_URI",
            result.text,
        )
        # The 9.x Compose file passes every name, and gives three optional ones a default.
        stock = dict.fromkeys(
            ["OIDC_ISSUER", "OIDC_CLIENT_ID", "OIDC_CLIENT_SECRET", "OIDC_REDIRECT_URI"]
            + ["OIDC_ADMIN_USERS", "OIDC_USER_MAP"],
            "",
        )
        stock |= {"OIDC_SCOPES": "openid email profile", "OIDC_USERNAME_CLAIM": "email", "OIDC_DEFAULT_ACCESS": "none"}
        result = self.config(["check"], self.viewer_env(**stock), role="viewer")
        self.assertEqual(result.code, 0, result.text)
        self.assertNotIn("OIDC", result.text)
        session = self.root / "data" / "session"
        session.mkdir()
        empty = self.config(["check"], self.viewer_env(), role="viewer")
        self.assertEqual(empty.code, 0, empty.text)
        self.assertNotIn("The viewer can see a session directory.", empty.out)
        (session / "telegram_backup.session").write_text("", encoding="utf-8")
        result = self.config(["check"], self.viewer_env(), role="viewer")
        self.assertIn("The viewer can see a session directory.", result.out)


class Renames(Case):
    def test_list_renames_follow_9x_priority(self):
        for old, new in RENAMED_LISTS:
            with self.subTest(old=old):
                alone = self.config(["show", "--json"], self.backup_env(**{old: "11,12,13"}))
                self.assertEqual(alone.code, 0, alone.text)
                entry = settings(alone)[new]
                self.assertEqual(entry["count"], 3)
                self.assertIn(f"{old} (renamed", entry["source"])
                self.assertNotIn(old, settings(alone))
                self.assertTrue(any(f"Translated {old} to {new}" in w for w in alone.json()["warnings"]))

                both = self.config(["show", "--json"], self.backup_env(**{old: "11", new: "21,22"}))
                entry = settings(both)[new]
                self.assertEqual(entry["count"], 2)
                self.assertEqual(entry["source"], "environment")
                self.assertTrue(any(f"Ignoring {old}. Use {new}" in w for w in both.json()["warnings"]))

                empty_new = self.config(["show", "--json"], self.backup_env(**{old: "11", new: ""}))
                self.assertEqual(settings(empty_new)[new]["count"], 1)

    def test_database_renames_follow_9x_priority(self):
        work = self.root / "work"
        cases = [
            (
                {"DATABASE_DIR": str(work / "dir"), "DB_PATH": str(work / "unused.db")},
                work / "dir" / "telegram_backup.db",
            ),
            (
                {"DATABASE_PATH": str(work / "picked.db"), "DATABASE_DIR": str(work / "dir"), "DB_PATH": "x.db"},
                work / "picked.db",
            ),
            ({"DATABASE_PATH": str(work / "old.db"), "DB_PATH": str(work / "new.db")}, work / "old.db"),
            ({"DATABASE_DIR": "", "DB_PATH": str(work / "kept.db")}, work / "kept.db"),
        ]
        for role in ("backup", "viewer"):
            for values, expected in cases:
                with self.subTest(role=role, values=values):
                    env = self.backup_env(**values) if role == "backup" else self.viewer_env(**values)
                    result = self.config(["show", "--json"], env, role=role)
                    self.assertEqual(result.code, 0, result.text)
                    self.assertEqual(settings(result)["DB_PATH"]["value"], str(expected))
                    self.assertNotIn("DATABASE_DIR", settings(result))
                    self.assertNotIn("DATABASE_PATH", settings(result))

    def test_migrate_writes_only_v10_names(self):
        env = self.backup_env(
            INCLUDE_CHAT_IDS="1,2",
            EXCLUDE_CHAT_IDS="3",
            INCLUDE_FOLDER_IDS="4",
            DATABASE_DIR=str(self.root / "work" / "db"),
        )
        result = self.config(["migrate"], env)
        self.assertEqual(result.code, 0, result.text)
        for old, new in RENAMED_LISTS:
            self.assertFalse(lines_starting(result.out, f"{old}="), old)
            self.assertTrue(lines_starting(result.out, f"{new}="), new)
        self.assertIn("GLOBAL_INCLUDE_CHAT_IDS=1,2", result.out)
        self.assertIn(f"DB_PATH={self.root / 'work' / 'db' / 'telegram_backup.db'}", result.out)
        self.assertIn("# was DATABASE_DIR (renamed", result.out)
        self.assertFalse(lines_starting(result.out, "DATABASE_DIR="))

    def test_renamed_targets_survive_a_rollback(self):
        env = self.backup_env(INCLUDE_CHAT_IDS="1", DATABASE_DIR=str(self.root / "work"))
        result = self.config(["check", "--for", "9"], env)
        self.assertEqual(result.code, 0, result.text)
        self.assertIn("rollback: 9.14.2 and later 9.x (including 9.15.x) read every setting here", result.out)

    def test_old_names_through_files(self):
        ids = self.write("secrets/include", "5\n6\n")
        result = self.config(["show", "--json"], self.backup_env(INCLUDE_CHAT_IDS_FILE=str(ids)))
        self.assertEqual(result.code, 0, result.text)
        entry = settings(result)["GLOBAL_INCLUDE_CHAT_IDS"]
        self.assertEqual(entry["count"], 2)
        self.assertIn("INCLUDE_CHAT_IDS_FILE", entry["source"])
        result = self.config(["check"], self.backup_env(DATABASE_DIR_FILE=str(ids)))
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("DATABASE_DIR_FILE is unsupported", result.out)


class Grouping(Case):
    def test_one_report_names_every_problem(self):
        env = self.backup_env(
            BATCH_SIZE="bad",
            DELETION_MODE="maybe",
            CHAT_IDS="1,abc",
            TG_ACCOUNT_1_API_ID="x",
            TG_ACCOUNT_3_LABEL="gap",
            GROUPS_INCLUDE_CHAT_IDS_FILE="relative/path",
            BATCH_SIZE_FILE=str(self.root / "work"),
        )
        result = self.config(["check"], env)
        self.assertEqual(result.code, 1, result.text)
        for name in (
            "BATCH_SIZE",
            "DELETION_MODE",
            "CHAT_IDS",
            "TG_ACCOUNT_1_API_HASH",
            "TG_ACCOUNT_1_PHONE_NUMBER",
            "TG_ACCOUNT_2_API_ID",
            "TG_ACCOUNT_3_API_HASH",
            "GROUPS_INCLUDE_CHAT_IDS_FILE",
            "BATCH_SIZE_FILE is unsupported",
        ):
            self.assertIn(name, result.out)
        self.assertEqual(len(lines_starting(result.out, "config check (backup): invalid")), 1)
        self.assertGreaterEqual(len(lines_starting(result.out, "error: ")), 8)

    def test_viewer_groups_its_problems(self):
        env = self.viewer_env(
            AUTH_SESSION_DAYS="x",
            MAX_WS_CONNECTIONS="-2",
            VIEWER_PORT="0",
            OIDC_ISSUER="https://id.invalid",
            VIEWER_PASSWORD_FILE=str(self.root / "absent"),
        )
        result = self.config(["check"], env, role="viewer")
        self.assertEqual(result.code, 1, result.text)
        for name in (
            "AUTH_SESSION_DAYS",
            "MAX_WS_CONNECTIONS",
            "VIEWER_PORT",
            "OIDC_CLIENT_ID",
            "VIEWER_PASSWORD_FILE",
        ):
            self.assertIn(name, result.out)

    def test_an_incomplete_proxy_does_not_hide_later_problems(self):
        # Approved: collect every problem, then stop once with the whole list.
        cases = [
            {"TELEGRAM_PROXY_TYPE": "socks5", "ENABLE_LISTENER": "maybe"},
            {
                "TELEGRAM_PROXY_TYPE": "mtproxy",
                "TELEGRAM_PROXY_ADDR": "proxy.invalid",
                "TELEGRAM_PROXY_PORT": "443",
                "LOG_CHAT_TITLES": "maybe",
            },
        ]
        for values in cases:
            with self.subTest(values=values):
                result = self.config(["check"], self.backup_env(**values))
                self.assertEqual(result.code, 1, result.text)
                self.assertIn("TELEGRAM_PROXY", result.out)
                later = "ENABLE_LISTENER" if "ENABLE_LISTENER" in values else "LOG_CHAT_TITLES"
                self.assertIn(later, result.out, "a proxy error stopped the collection")


class UnknownNames(Case):
    def test_close_names_get_a_hint(self):
        for role, env in (("backup", self.backup_env()), ("viewer", self.viewer_env())):
            result = self.config(["check"], dict(env, LISTEN_DELETION="true", VIEWER_PASWORD="x"), role=role)
            self.assertEqual(result.code, 0, f"{role}: {result.text}")
            self.assertIn("LISTEN_DELETION is not a setting. Did you mean LISTEN_DELETIONS?", result.out)
            self.assertIn("VIEWER_PASWORD is not a setting. Did you mean VIEWER_PASSWORD?", result.out)

    def test_foreign_names_stay_quiet(self):
        env = self.backup_env(SYNTHETIC_UNRELATED_NAME="1", LANG="C", HOSTNAME="box", lower_case_name="1")
        result = self.config(["check"], env)
        self.assertEqual(result.code, 0, result.text)
        for name in ("SYNTHETIC_UNRELATED_NAME", "LANG", "HOSTNAME", "lower_case_name"):
            self.assertNotIn(name, result.out)

    def test_account_names_keep_their_strict_check(self):
        for name in ("TG_ACCOUNT_1_API_HASHH", "TG_ACCOUNT_01_API_ID", "TG_ACCOUNT_X_API_ID"):
            result = self.config(["check"], self.backup_env(**{name: "1"}))
            self.assertEqual(result.code, 1, f"{name}: {result.text}")
            self.assertIn(name, result.out)
            viewer = self.config(["check"], self.viewer_env(**{name: "1"}), role="viewer")
            self.assertEqual(viewer.code, 0, f"viewer {name}: {viewer.text}")

    def test_file_suffix_on_a_setting_without_file_support(self):
        path = self.write("value", "7\n")
        result = self.config(["check"], self.backup_env(BATCH_SIZE_FILE=str(path)))
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("BATCH_SIZE_FILE is unsupported. Set BATCH_SIZE directly.", result.out)


class BackupOnlyIsolation(Case):
    def unsplit(self):
        """A 9.x env file that both containers read, with backup files the viewer cannot open."""
        fifo = self.root / "data" / "fifo"
        os.mkfifo(fifo)
        directory = self.root / "data" / "directory"
        directory.mkdir()
        return self.viewer_env(
            TELEGRAM_API_ID="12345",
            TELEGRAM_API_HASH=f"{CANARY}-hash",
            TELEGRAM_PHONE=PHONE,
            TELEGRAM_PROXY_PASSWORD_FILE=str(fifo),
            TELEGRAM_PHONE_CODE_HASH_FILE=str(self.root / "absent"),
            TG_ACCOUNT_1_API_HASH_FILE=str(directory),
            TG_ACCOUNT_1_API_ID="1001",
            TG_ACCOUNT_1_PHONE_NUMBER=ACCOUNT_PHONE,
            EVENT_WEBHOOK_URL_FILE="relative/never/read",
            TRANSCRIPTION_API_KEY=f"{CANARY}-key",
            BATCH_SIZE="bad",
            CHAT_IDS_FILE=str(fifo),
        )

    def test_viewer_never_reads_backup_inputs(self):
        env = self.unsplit()
        result = self.config(["check"], env, role="viewer")
        self.assertEqual(result.code, 0, result.text)
        self.assertEqual(lines_starting(result.out, "error: "), [])
        for name in (
            "TELEGRAM_API_HASH",
            "TELEGRAM_PROXY_PASSWORD_FILE",
            "TG_ACCOUNT_1_API_HASH_FILE",
            "TRANSCRIPTION_API_KEY",
        ):
            self.assertIn(f"{name} reached the viewer", result.out)
        self.assertNotIn("BATCH_SIZE", result.out)
        self.assertNotIn(CANARY, result.text)
        self.assertNotIn(PHONE_MIDDLE, result.text)

    def test_viewer_output_holds_no_backup_names(self):
        env = self.unsplit()
        table = self.docs()
        backup_only = {name for name, row in table.items() if row[1] == "backup"}
        for args in (["show", "--json"], ["show", "--all", "--json"]):
            shown = settings(self.config(args, env, role="viewer"))
            leaked = {name for name in shown if name in backup_only or name.startswith("TG_ACCOUNT_")}
            self.assertFalse(leaked, f"{args}: {leaked}")
        migrate = self.config(["migrate"], env, role="viewer")
        self.assertEqual(migrate.code, 0, migrate.text)
        _, telegram = migrate_sections(migrate.out)
        self.assertIn("# (nothing to set)", telegram)
        # The fixed telegram.env usage note names the TELEGRAM_* pattern; no
        # line may set or ask for a TELEGRAM_ setting.
        self.assertIsNone(re.search(r"^#? ?TELEGRAM_\w*=", migrate.out, re.M), migrate.out)

    def test_backup_never_reads_viewer_inputs(self):
        fifo = self.root / "data" / "fifo"
        os.mkfifo(fifo)
        env = self.backup_env(
            VIEWER_PASSWORD_FILE=str(fifo),
            OIDC_CLIENT_SECRET_FILE=str(self.root / "absent"),
            VAPID_PRIVATE_KEY_FILE="relative",
            VIEWER_USERNAME="synthetic",
        )
        for args in (["check"], ["show"], ["migrate"]):
            result = self.config(args, env)
            self.assertEqual(result.code, 0, f"{args}: {result.text}")
        migrate = self.config(["migrate"], env)
        self.assertIn("# VIEWER_PASSWORD_FILE=", migrate.out)
        self.assertIn("VIEWER_USERNAME=synthetic", migrate.out)
        self.assertNotIn(str(fifo), migrate.out)
        self.assertNotIn(str(self.root / "absent"), migrate.out)


class FileInputs(Case):
    def test_list_and_secret_files(self):
        ids = self.write("secrets/ids", "1,2\r\n3\n")
        secret = self.write("secrets/hash", f"{CANARY}-from-file\n")
        env = self.backup_env(
            GROUPS_INCLUDE_CHAT_IDS_FILE=str(ids),
            TELEGRAM_API_HASH="",
            TELEGRAM_API_HASH_FILE=str(secret),
        )
        result = self.config(["show", "--json"], env)
        self.assertEqual(result.code, 0, result.text)
        shown = settings(result)
        self.assertEqual(shown["GROUPS_INCLUDE_CHAT_IDS"]["count"], 3)
        self.assertIn("GROUPS_INCLUDE_CHAT_IDS_FILE", shown["GROUPS_INCLUDE_CHAT_IDS"]["source"])
        self.assertTrue(shown["TELEGRAM_API_HASH"]["redacted"])
        self.assertIsNone(shown["TELEGRAM_API_HASH"]["value"])
        self.assertNotIn(CANARY, result.text)
        check = self.config(["check"], env)
        self.assertEqual(check.code, 0, check.text)

    def test_account_secrets_from_files(self):
        secret = self.write("secrets/account", f"{CANARY}-account\n")
        env = dict(
            self.base,
            TG_ACCOUNT_1_API_ID="1001",
            TG_ACCOUNT_1_API_HASH_FILE=str(secret),
            TG_ACCOUNT_1_PHONE_NUMBER=ACCOUNT_PHONE,
        )
        result = self.config(["check"], env)
        self.assertEqual(result.code, 0, result.text)
        self.assertNotIn(CANARY, result.text)

    def test_file_problems_name_the_variable_and_path_only(self):
        big = self.write("inputs/big", b"1" * (1024 * 1024 + 1))
        cases = {
            "empty list": (self.write("inputs/empty", " ,\n"), "empty list file"),
            "directory": (self.root / "data", "expected a regular file"),
            "missing": (self.root / "inputs" / "absent", "cannot read the file"),
            "utf8": (self.write("inputs/binary", b"\xff\xfe"), "expected UTF-8 text"),
            "nul": (self.write("inputs/nul", "1\x002"), "NUL"),
            "size": (big, "file exceeds 1 MiB"),
        }
        for label, (path, reason) in cases.items():
            with self.subTest(label=label):
                result = self.config(["check"], self.backup_env(CHAT_IDS_FILE=str(path)))
                self.assertEqual(result.code, 1, result.text)
                self.assertIn(f"CHAT_IDS_FILE ({path}): ", result.out)
                self.assertIn(reason, result.out)
        relative = self.config(["check"], self.backup_env(CHAT_IDS_FILE="inputs/empty"))
        self.assertIn("use an absolute path", relative.out)
        bad_ids = self.write("inputs/bad", f"1,{CANARY}\n")
        result = self.config(["check"], self.backup_env(CHAT_IDS_FILE=str(bad_ids)))
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("CHAT_IDS", result.out)
        self.assertNotIn(CANARY, result.text)

    @unittest.skipIf(IS_ROOT, "root reads every file")
    def test_unreadable_file(self):
        path = self.write("inputs/locked", "1\n")
        path.chmod(0)
        result = self.config(["check"], self.backup_env(CHAT_IDS_FILE=str(path)))
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("CHAT_IDS_FILE", result.out)
        self.assertIn("cannot read the file", result.out)

    def test_both_forms_set(self):
        path = self.write("inputs/ids", "1\n")
        result = self.config(["check"], self.backup_env(CHAT_IDS="2", CHAT_IDS_FILE=str(path)))
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("CHAT_IDS and CHAT_IDS_FILE are both set. Choose one.", result.out)
        empty_file = self.config(["show", "--json"], self.backup_env(CHAT_IDS="2", CHAT_IDS_FILE=""))
        self.assertEqual(empty_file.code, 0, empty_file.text)
        self.assertEqual(settings(empty_file)["CHAT_IDS"]["source"], "environment")

    def test_rollback_lists_file_inputs(self):
        path = self.write("inputs/ids", "1\n")
        result = self.config(["check", "--for", "9"], self.backup_env(CHAT_IDS_FILE=str(path)))
        self.assertEqual(result.code, 0, result.text)
        self.assertIn("rollback: 9.x cannot load CHAT_IDS_FILE", result.out)
        strict = self.config(["check", "--for", "9", "--strict"], self.backup_env(CHAT_IDS_FILE=str(path)))
        self.assertEqual(strict.code, 1, strict.text)

    def test_rollback_lists_values_9x_rejects(self):
        # Approved: --for 9 lists every v10-only setting that would stop 9.14.2.
        # 9.14.2 rejects the chat type "none" and new lines inside an id list.
        for values, name in (
            ({"CHAT_TYPES": "none"}, "CHAT_TYPES"),
            ({"GLOBAL_INCLUDE_CHAT_IDS": "1\n2"}, "GLOBAL_INCLUDE_CHAT_IDS"),
        ):
            with self.subTest(name=name):
                result = self.config(["check", "--for", "9"], self.backup_env(**values))
                self.assertEqual(result.code, 0, result.text)
                rollback = "\n".join(lines_starting(result.out, "rollback: "))
                self.assertIn(name, rollback)

    def test_lists_accept_new_lines(self):
        result = self.config(["show", "--json"], self.backup_env(GLOBAL_INCLUDE_CHAT_IDS="1\n2,3\n"))
        self.assertEqual(result.code, 0, result.text)
        self.assertEqual(settings(result)["GLOBAL_INCLUDE_CHAT_IDS"]["count"], 3)

    def test_empty_chat_types_stays_empty_with_a_warning(self):
        result = self.config(["check"], self.backup_env(CHAT_TYPES=""))
        self.assertEqual(result.code, 0, result.text)
        self.assertIn("CHAT_TYPES selects no types. Write none", result.out)


class NoSideEffects(Case):
    def test_commands_create_nothing(self):
        env = self.backup_env(
            DB_PATH=str(self.root / "data" / "never" / "telegram_backup.db"),
            SESSION_DIR=str(self.root / "data" / "never-session"),
            MEDIA_PATH=str(self.root / "data" / "never-media"),
            THUMBNAIL_CACHE_DIR=str(self.root / "data" / "never-thumbs"),
        )
        for role in ("backup", "viewer"):
            for args in (["check"], ["check", "--for", "9"], ["show"], ["show", "--all", "--json"], ["migrate"]):
                self.config(args, env, role=role)
        self.assertFalse(self.backup_path.exists())
        self.assertFalse((self.root / "heartbeat").exists())

    @unittest.skipIf(IS_ROOT, "root ignores directory modes")
    def test_read_only_archive(self):
        self.backup_path.mkdir(parents=True)
        db = self.backup_path / "telegram_backup.db"
        db.write_bytes(b"")
        self.backup_path.chmod(0o555)
        (self.root / "data").chmod(0o555)
        for role, env in (("backup", self.backup_env()), ("viewer", self.viewer_env())):
            for args in (["check"], ["show", "--json"], ["migrate"]):
                result = self.config(args, env, role=role)
                self.assertEqual(result.code, 0, f"{role} {args}: {result.text}")
        self.assertFalse((self.backup_path / MARKER).exists())

    def test_failed_start_creates_and_discloses_nothing(self):
        env = self.backup_env(BATCH_SIZE="bad", TELEGRAM_API_HASH=f"{CANARY}-start")
        for args in (["schedule"], ["backup"], ["stats"]):
            result = self.run_cli(args, env)
            self.assertEqual(result.code, 1, f"{args}: {result.text}")
            self.assertIn("BATCH_SIZE", result.err)
            self.assertNotIn(CANARY, result.text)
            self.assertNotIn(PHONE_MIDDLE, result.text)
        viewer = self.run_cli(["viewer"], self.viewer_env(ALLOW_ANONYMOUS_VIEWER="1", VIEWER_PASSWORD=f"{CANARY}-v"))
        self.assertEqual(viewer.code, 1, viewer.text)
        self.assertIn("ALLOW_ANONYMOUS_VIEWER", viewer.err)
        self.assertNotIn(CANARY, viewer.text)
        self.assertFalse(self.backup_path.exists())


class Precedence(Case):
    def test_container_mode_ignores_the_working_directory_file(self):
        self.write("work/.env", "BATCH_SIZE=6\n")
        result = self.config(["show", "--json"], self.backup_env())
        self.assertNotIn("BATCH_SIZE", settings(result))

    def test_explicit_file_in_container_mode(self):
        path = self.write("conf/explicit.env", "BATCH_SIZE=8\nLOG_CHAT_TITLES=true\n")
        result = self.run_cli(["--env-file", str(path), "config", "show", "--json"], self.backup_env())
        shown = settings(result)
        self.assertEqual(shown["BATCH_SIZE"]["value"], "8")
        self.assertEqual(shown["BATCH_SIZE"]["source"], "--env-file")
        process = self.run_cli(["--env-file", str(path), "config", "show", "--json"], self.backup_env(BATCH_SIZE="7"))
        self.assertEqual(settings(process)["BATCH_SIZE"]["value"], "7")
        self.assertEqual(settings(process)["BATCH_SIZE"]["source"], "environment")
        viewer = self.run_cli(["viewer", f"--env-file={path}", "config", "show", "--json"], self.viewer_env())
        self.assertEqual(viewer.code, 0, viewer.text)

    def test_missing_explicit_file_stops(self):
        result = self.run_cli(["--env-file", str(self.root / "absent.env"), "config", "check"], self.backup_env())
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("Cannot read settings from", result.out)

    def test_file_value_wins_over_an_empty_process_value(self):
        path = self.write("inputs/ids", "4,5\n")
        conf = self.write("conf/explicit.env", f"CHAT_IDS_FILE={path}\n")
        result = self.run_cli(["--env-file", str(conf), "config", "show", "--json"], self.backup_env(CHAT_IDS=""))
        self.assertEqual(result.code, 0, result.text)
        self.assertEqual(settings(result)["CHAT_IDS"]["count"], 2)

    @unittest.skipIf(IN_CONTAINER, "container mode is forced here")
    def test_native_sources(self):
        self.write("work/.env", "BATCH_SIZE=6\nLOG_CHAT_TITLES=true\n")
        result = self.config(["show", "--json"], self.backup_env(), container=False)
        shown = settings(result)
        self.assertEqual(shown["BATCH_SIZE"]["value"], "6")
        self.assertEqual(shown["BATCH_SIZE"]["source"], ".env")
        override = settings(self.config(["show", "--json"], self.backup_env(BATCH_SIZE="7"), container=False))
        self.assertEqual(override["BATCH_SIZE"]["value"], "7")
        self.assertEqual(override["BATCH_SIZE"]["source"], "environment")
        explicit = self.write("conf/alt.env", "BATCH_SIZE=8\n")
        chosen = settings(
            self.run_cli(["--env-file", str(explicit), "config", "show", "--json"], self.backup_env(), container=False)
        )
        self.assertEqual(chosen["BATCH_SIZE"]["value"], "8")
        self.assertNotIn("LOG_CHAT_TITLES", chosen, "an explicit file must replace ./.env")

    @unittest.skipIf(IN_CONTAINER, "container mode is forced here")
    def test_native_warning_without_any_file(self):
        hint = "No local .env found"
        # An environment that already configures v10 needs no file.
        native = self.config(["check", "--strict"], self.backup_env(), container=False)
        self.assertEqual(native.code, 0, native.text)
        self.assertNotIn(hint, native.out)
        # No settings at all, or a 9.x name, looks like an upgrade in progress.
        for env in (dict(PATH="/usr/bin:/bin", HOME=self.base["HOME"]), self.backup_env(INCLUDE_CHAT_IDS="1")):
            result = self.config(["check"], env, container=False)
            self.assertIn(hint, result.out, sorted(env))
        quiet = self.config(["check"], self.backup_env(INCLUDE_CHAT_IDS="1"))
        self.assertNotIn(hint, quiet.out)

    @unittest.skipIf(IN_CONTAINER, "container mode is forced here")
    def test_native_upgrade_names_the_skipped_checkout(self):
        old = self.root / "old"
        self.write("old/telegram_archive/config.py", "")
        self.write("old/pyproject.toml", "")
        self.write("old/.env", f"BATCH_SIZE=9\nTELEGRAM_API_HASH={CANARY}-old\n")
        binary = place_binary(_binary, old / "bin")
        env = self.backup_env()
        result = self.config(["check"], env, container=False, binary=binary)
        self.assertIn(f"Skipped a 9.x checkout file at {old / '.env'}", result.out)
        self.assertNotIn(CANARY, result.text)
        shown = settings(self.config(["show", "--json"], env, container=False, binary=binary))
        self.assertNotIn("BATCH_SIZE", shown)
        chosen = self.run_cli(
            ["--env-file", str(old / ".env"), "config", "show", "--json"], env, container=False, binary=binary
        )
        self.assertNotIn("Skipped a 9.x checkout", chosen.text)
        self.assertEqual(settings(chosen)["BATCH_SIZE"]["value"], "9")
        inside = self.config(["show", "--json"], env, container=False, binary=binary, cwd=old)
        self.assertNotIn("Skipped a 9.x checkout", inside.text)
        self.assertEqual(settings(inside)["BATCH_SIZE"]["value"], "9")
        contained = self.config(["check"], env, binary=binary)
        self.assertNotIn("Skipped a 9.x checkout", contained.out)


class Redaction(Case):
    def secret_names(self):
        table = self.docs()
        return sorted(name for name, row in table.items() if "secret" in row[2] and "<" not in name)

    def outputs(self, env, role):
        results = []
        for args in (["check"], ["check", "--for", "9"], ["show"], ["show", "--all"], ["show", "--json"], ["migrate"]):
            results.append(self.config(args, env, role=role))
        return results

    def assert_clean(self, results, *planted):
        for result in results:
            for value in (CANARY, PHONE_MIDDLE, *planted):
                self.assertNotIn(value, result.text)

    def test_inline_secrets_never_print(self):
        names = self.secret_names()
        self.assertGreaterEqual(len(names), 10, names)
        for role in ("backup", "viewer"):
            planted = {name: f"{CANARY}-{index:03d}" for index, name in enumerate(names)}
            base = self.backup_env() if role == "backup" else self.viewer_env()
            self.assert_clean(self.outputs(dict(base, **planted), role))
            self.assert_clean(self.outputs(dict(base, BATCH_SIZE="bad", **planted), role))

    def test_file_secrets_never_print(self):
        names = self.secret_names()
        for role in ("backup", "viewer"):
            env = self.backup_env() if role == "backup" else self.viewer_env()
            env = {k: v for k, v in env.items() if k not in names}
            for index, name in enumerate(names):
                path = self.write(f"secrets/{role}-{index}", f"{CANARY}-file-{index:03d}\n")
                env[f"{name}_FILE"] = str(path)
            self.assert_clean(self.outputs(env, role))

    def test_valid_secrets_show_as_set(self):
        env = self.backup_env(
            TELEGRAM_PROXY_TYPE="socks5",
            TELEGRAM_PROXY_ADDR="proxy.invalid",
            TELEGRAM_PROXY_PORT="1080",
            TELEGRAM_PROXY_USERNAME="synthetic-user",
            TELEGRAM_PROXY_PASSWORD=f"{CANARY}-proxy",
            DATABASE_URL=f"postgresql://synthetic:{CANARY}-db@db.invalid:5432/archive",
            TRANSCRIPTION_API_KEY=f"{CANARY}-transcription",
            EVENT_WEBHOOK_URL=f"https://hooks.invalid/{CANARY}",
            INTERNAL_PUSH_SECRET=f"{CANARY}-push",
            GLOBAL_INCLUDE_CHAT_IDS="1,2,3",
        )
        results = self.outputs(env, "backup")
        for result in results:
            self.assertEqual(result.code, 0, result.text)
        self.assert_clean(results)
        shown = settings(self.config(["show", "--json"], env))
        for name in ("TELEGRAM_API_HASH", "TELEGRAM_PROXY_PASSWORD", "DATABASE_URL", "INTERNAL_PUSH_SECRET"):
            self.assertTrue(shown[name]["redacted"], name)
            self.assertIsNone(shown[name]["value"], name)
        self.assertTrue(shown["TELEGRAM_PHONE"]["redacted"])
        self.assertTrue(shown["TELEGRAM_PHONE"]["value"].startswith("+15"))
        self.assertTrue(shown["TELEGRAM_PHONE"]["value"].endswith("857"))
        self.assertEqual(shown["GLOBAL_INCLUDE_CHAT_IDS"]["count"], 3)
        text = self.config(["show"], env).out
        self.assertRegex(text, r"TELEGRAM_API_HASH\s+<set>\s+environment")
        self.assertRegex(text, r"GLOBAL_INCLUDE_CHAT_IDS\s+3 ids\s+environment")

    def test_migrate_places_and_redacts(self):
        path = self.write("secrets/password", f"{CANARY}-viewer\n")
        env = self.backup_env(
            TELEGRAM_PROXY_TYPE="socks5",
            TELEGRAM_PROXY_ADDR="proxy.invalid",
            TELEGRAM_PROXY_PORT="1080",
            TRANSCRIPTION_API_KEY=f"{CANARY}-transcription",
            EVENT_WEBHOOK_URL=f"https://hooks.invalid/{CANARY}",
            VIEWER_PASSWORD_FILE=str(path),
            VIEWER_USERNAME="synthetic",
            BATCH_SIZE="100",
            LISTEN_ALBUMS="true",
            TRANSCRIPTION_HOTWORDS="alpha beta",
            GLOBAL_INCLUDE_CHAT_IDS="1,2",
        )
        result = self.config(["migrate"], env)
        self.assertEqual(result.code, 0, result.text)
        shared, telegram = migrate_sections(result.out)
        self.assertIn("# TELEGRAM_API_HASH=", telegram)
        self.assertIn("# TELEGRAM_PHONE=", telegram)
        self.assertIn("TELEGRAM_API_ID=12345", telegram)
        self.assertIn("TELEGRAM_PROXY_ADDR=proxy.invalid", telegram)
        self.assertIn("# TRANSCRIPTION_API_KEY=", telegram)
        self.assertIn("# EVENT_WEBHOOK_URL=", telegram)
        self.assertIn("# VIEWER_PASSWORD_FILE=", shared)
        self.assertIn("VIEWER_USERNAME=synthetic", shared)
        self.assertIn("TRANSCRIPTION_HOTWORDS='alpha beta'", result.out)
        self.assertIn("GLOBAL_INCLUDE_CHAT_IDS=1,2", result.out)
        self.assertFalse(lines_starting(shared, "TELEGRAM_") + lines_starting(shared, "# TELEGRAM_"))
        self.assertFalse(lines_starting(result.out, "BATCH_SIZE="), "defaults are left out")
        self.assertFalse(lines_starting(result.out, "LISTEN_ALBUMS="), "ignored names are left out")
        self.assertNotIn(str(path), result.out)
        self.assert_clean([result])

    def test_invalid_input_withholds_values(self):
        env = self.backup_env(BATCH_SIZE="bad", VIEWER_USERNAME="synthetic-visible")
        show = self.config(["show"], env)
        self.assertEqual(show.code, 1, show.text)
        self.assertEqual(show.out, "")
        self.assertIn("settings withheld", show.err)
        js = self.config(["show", "--json"], env)
        self.assertEqual(js.code, 1, js.text)
        self.assertFalse(js.json()["valid"])
        self.assertNotIn("settings", js.json())
        migrate = self.config(["migrate"], env)
        self.assertEqual(migrate.code, 1, migrate.text)
        self.assertEqual(migrate.out, "")
        self.assertIn("nothing printed until", migrate.err)


class DatabaseIdentity(Case):
    def setUp(self):
        super().setUp()
        self.backup_path.mkdir(parents=True)
        self.db = self.backup_path / "telegram_backup.db"
        self.db.write_bytes(b"")

    def marker(self, value):
        path = self.backup_path / MARKER
        path.write_text(value if isinstance(value, str) else json.dumps(value), encoding="utf-8")

    def sqlite_marker(self, file=None, revision=REVISION):
        path = Path(file or self.db)
        info = path.stat()
        return {
            "kind": "sqlite",
            "file": os.path.realpath(path),
            "revision": revision,
            "identity": {"device": info.st_dev, "inode": info.st_ino},
        }

    def check(self, env=None, *args):
        return self.config(["check", *args], env or self.viewer_env(DB_PATH=str(self.db)), role="viewer")

    def test_missing_marker_warns(self):
        result = self.check()
        self.assertEqual(result.code, 0, result.text)
        self.assertIn(UNVERIFIED, result.out)
        self.assertEqual(self.check(None, "--strict").code, 1)

    def test_path_only_does_not_prove_identity(self):
        marker = self.sqlite_marker()
        del marker["identity"]
        self.marker(marker)
        self.assertIn(UNVERIFIED, self.check().out)

    @unittest.skipUnless(os.name == "posix", "device and inode identity")
    def test_same_path_different_mount(self):
        self.marker(self.sqlite_marker())
        self.db.rename(self.db.with_name("original.db"))
        self.db.write_bytes(b"")
        self.assertIn(MISMATCH, self.check().out)

    @unittest.skipUnless(os.name == "posix", "device and inode identity")
    def test_matching_sqlite_marker(self):
        self.marker(self.sqlite_marker())
        result = self.check()
        self.assertEqual(result.code, 0, result.text)
        self.assertNotIn(UNVERIFIED, result.out)
        self.assertNotIn(MISMATCH, result.out)
        self.assertNotIn("Viewer SQLite file not found", result.out)

    def test_copied_archive_and_old_revision_differ(self):
        copy = self.backup_path / "copy.db"
        copy.write_bytes(b"")
        self.marker(self.sqlite_marker())
        result = self.check(self.viewer_env(DB_PATH=str(copy)))
        self.assertIn(MISMATCH, result.out)
        self.marker(self.sqlite_marker(revision="043"))
        self.assertIn(MISMATCH, self.check().out)

    def test_malformed_markers(self):
        for value in ("{not json", json.dumps({"kind": "sqlite"}), json.dumps({"kind": "other", "revision": REVISION})):
            with self.subTest(value=value):
                self.marker(value)
                result = self.check()
                self.assertEqual(result.code, 0, result.text)
                self.assertIn(UNVERIFIED, result.out)
        (self.backup_path / MARKER).unlink()
        (self.backup_path / MARKER).mkdir()
        self.assertIn(UNVERIFIED, self.check().out)

    def test_two_postgres_databases_under_one_mount(self):
        base = self.viewer_env(
            DB_TYPE="postgres",
            POSTGRES_HOST="db.invalid",
            POSTGRES_PASSWORD=f"{CANARY}-pg",
        )
        marker = {"kind": "postgres", "host": "db.invalid", "port": 5432, "database": "archive_a", "revision": REVISION}
        self.marker(marker)
        same = self.check(dict(base, POSTGRES_DB="archive_a"))
        self.assertEqual(same.code, 0, same.text)
        self.assertNotIn(MISMATCH, same.out)
        # Offline, the schema cannot be read. Everything else agrees, and the check says so once.
        self.assertEqual(same.out.count(MATCHES), 1)
        self.assertNotIn(UNVERIFIED, same.out)
        other = self.check(dict(base, POSTGRES_DB="archive_b"))
        self.assertIn(MISMATCH, other.out)
        self.assertNotIn(MATCHES, other.out)
        url = self.viewer_env(DATABASE_URL=f"postgresql://synthetic:{CANARY}@db.invalid:5432/archive_a")
        by_url = self.check(url)
        self.assertEqual(by_url.code, 0, by_url.text)
        self.assertNotIn(MISMATCH, by_url.out)
        self.assertIn(MATCHES, by_url.out)
        self.marker(dict(marker, revision="043"))
        old = self.check(dict(base, POSTGRES_DB="archive_a"))
        self.assertIn(MISMATCH, old.out)
        (self.backup_path / MARKER).unlink()
        missing = self.check(dict(base, POSTGRES_DB="archive_a"))
        self.assertIn(UNVERIFIED, missing.out)
        for result in (old, missing):
            self.assertNotIn(MATCHES, result.out)
        for result in (same, other, by_url, old, missing):
            self.assertNotIn(CANARY, result.text)

    @unittest.skipIf(IS_ROOT, "root ignores directory modes")
    def test_read_only_mount(self):
        self.marker(self.sqlite_marker())
        self.backup_path.chmod(0o555)
        result = self.check()
        self.assertEqual(result.code, 0, result.text)
        self.assertNotIn(MISMATCH, result.out)

    def test_backup_check_never_publishes(self):
        result = self.config(["check"], self.backup_env(DB_PATH=str(self.db)))
        self.assertEqual(result.code, 0, result.text)
        self.assertFalse((self.backup_path / MARKER).exists())


@unittest.skipUnless(ENTRYPOINTS, "set TA_UPGRADE_ENTRYPOINTS to the directory with start-archive.sh")
class LegacyCommands(Case):
    """The image entry points. Every run that could reach Telegram or a database gets an invalid config."""

    def script(self, name):
        path = Path(ENTRYPOINTS) / name
        if not path.is_file():
            # A wrong TA_UPGRADE_ENTRYPOINTS must not pass as skipped tests.
            self.fail(f"{path} not found; TA_UPGRADE_ENTRYPOINTS must name the directory with {name}")
        return path

    def entry(self, script, args, env, alias=None, **kwargs):
        path = self.script(script)
        if alias:
            # The image links python, python3, uvicorn and alembic to the entry point for docker compose exec.
            link = self.root / "aliases" / script.removesuffix(".sh") / alias
            link.parent.mkdir(parents=True, exist_ok=True)
            if not link.exists():
                link.symlink_to(path)
            path = link
        env = dict(env, PATH=f"{_binary.parent}:/usr/bin:/bin")
        # A container sets TA_CONTAINER_MIGRATE through /.dockerenv detection.
        return self.run_cli(args, env, argv0=["/bin/sh", str(path)], **kwargs)

    def test_9x_backup_commands_run_with_a_notice(self):
        for argv in (["python", "-m", "telegram_archive"], ["python3", "-m", "src"]):
            result = self.entry("start-archive.sh", [*argv, "config", "check"], self.backup_env())
            self.assertEqual(result.code, 0, f"{argv}: {result.text}")
            self.assertIn("config check (backup): valid", result.out)
            self.assertIn(LEGACY_PYTHON, result.err)
        invalid = self.backup_env(BATCH_SIZE="bad")
        for argv in (
            ["python", "-m", "telegram_archive", "schedule"],
            ["python", "-m", "telegram_archive.setup_auth"],
            ["python", "-m", "telegram_archive.scheduler"],
            ["python", "-m", "telegram_archive.export_backup", "stats"],
        ):
            with self.subTest(argv=argv):
                result = self.entry("start-archive.sh", argv, invalid)
                self.assertEqual(result.code, 1, f"{argv}: {result.text}")
                self.assertIn(LEGACY_PYTHON, result.err)
                self.assertIn("BATCH_SIZE", result.err)

    def test_alembic_forms_map_to_migrate(self):
        # DB_ECHO=1 stays in the database-only settings, so migrate stops before opening the database.
        invalid = self.backup_env(DB_ECHO="1")
        for argv, notice in (
            (["alembic", "upgrade", "head"], "Running the legacy Alembic command as archive-tg migrate."),
            (["alembic", "current"], "archive-tg migrate --status"),
        ):
            with self.subTest(argv=argv):
                result = self.entry("start-archive.sh", argv, invalid)
                self.assertEqual(result.code, 1, f"{argv}: {result.text}")
                self.assertIn(notice, result.err)
                self.assertIn("DB_ECHO", result.err)
        refused = self.entry("start-archive.sh", ["alembic", "downgrade", "base"], invalid)
        self.assertEqual(refused.code, 2, refused.text)

    def test_exec_aliases_never_sign_in(self):
        invalid = self.backup_env(BATCH_SIZE="bad")
        for alias, args in (
            ("python", ["-m", "telegram_archive", "auth"]),
            ("python", ["-m", "telegram_archive.setup_auth"]),
            ("python3", ["-m", "telegram_archive", "unknown-command"]),
        ):
            with self.subTest(alias=alias, args=args):
                result = self.entry("start-archive.sh", args, invalid, alias=alias)
                self.assertEqual(result.code, 2, f"{alias} {args}: {result.text}")
        result = self.entry("start-archive.sh", ["-m", "telegram_archive", "stats"], invalid, alias="python")
        self.assertEqual(result.code, 1, result.text)
        self.assertIn(LEGACY_PYTHON, result.err)
        result = self.entry("start-archive.sh", ["upgrade", "head"], self.backup_env(DB_ECHO="1"), alias="alembic")
        self.assertEqual(result.code, 1, result.text)
        self.assertIn("DB_ECHO", result.err)

    def test_legacy_health_check(self):
        result = self.entry("start-archive.sh", ["python3", "/app/scripts/healthcheck_backup.py"], self.backup_env())
        self.assertIn("Running the legacy health check as archive-tg check-health.", result.err)
        self.assertIn(result.code, (0, 1), result.text)

    def test_unknown_forms_exit_two(self):
        for argv in (
            ["python", "-m", "bogus"],
            ["python", "script.py"],
            ["python", "-m", "telegram_archive.listener", "extra"],
            ["uvicorn", "telegram_archive.web.main:app"],
            ["viewer"],
        ):
            result = self.entry("start-archive.sh", argv, self.backup_env())
            self.assertEqual(result.code, 2, f"{argv}: {result.text}")
        for argv in (
            ["python", "-m", "telegram_archive", "schedule"],
            ["uvicorn", "other:app"],
            ["telegram-archive", "stats"],
            ["alembic", "upgrade", "head"],
        ):
            result = self.entry("start-viewer.sh", argv, self.viewer_env())
            self.assertEqual(result.code, 2, f"{argv}: {result.text}")

    def test_9x_viewer_commands(self):
        result = self.entry("start-viewer.sh", ["config", "check"], self.viewer_env())
        self.assertEqual(result.code, 0, result.text)
        self.assertIn("config check (viewer)", result.out)
        invalid = self.viewer_env(ALLOW_ANONYMOUS_VIEWER="1")
        for argv, alias in (
            (["uvicorn", "telegram_archive.web.main:app", "--host", "198.51.100.7", "--port", "8000"], None),
            (["python", "-m", "uvicorn", "src.web.main:app", "--host=198.51.100.7", "--port=8000"], None),
            (["telegram_archive.web.main:app", "--host", "198.51.100.7", "--port", "8000"], "uvicorn"),
        ):
            with self.subTest(argv=argv, alias=alias):
                result = self.entry("start-viewer.sh", argv, invalid, alias=alias)
                self.assertEqual(result.code, 1, f"{argv}: {result.text}")
                self.assertIn(LEGACY_UVICORN, result.err)
                self.assertIn("ALLOW_ANONYMOUS_VIEWER", result.err)
                self.assertNotIn("198.51.100.7", result.err)
        version = self.entry("start-viewer.sh", ["--version"], self.viewer_env())
        self.assertTrue(version.out.startswith("Archive-TG "), version.text)

    def test_config_globals_match_native_under_python(self):
        self.write("work/settings", "BATCH_SIZE=8\n")
        self.write("work/invalid", "DB_TYPE=unknown_backend\n")
        env = self.backup_env(TA_CONTAINER="1")
        for options, code in (
            (["--data-dir", "sample"], 0),
            (["--data-dir", "sample", "--env-file", "settings"], 0),
            (["--env-file", "settings", "--data-dir", "sample"], 0),
            (["--data-dir=sample", "--env-file=settings"], 0),
            (["--env-file=invalid", "--data-dir=sample"], 1),
        ):
            args = [*options, "config", "check"]
            native = self.run_cli(args, env, container=False)
            self.assertEqual(native.code, code)
            for alias in (None, "python", "python3"):
                with self.subTest(options=options, alias=alias):
                    argv = ["-m", "telegram_archive", *args]
                    if not alias:
                        argv.insert(0, "python")
                    result = self.entry("start-archive.sh", argv, env, alias=alias, container=False)
                    self.assertEqual(result.code, native.code, result.err)
                    self.assertEqual(result.out, native.out)
                    notice, _, err = result.err.partition("\n")
                    self.assertTrue(notice.startswith(LEGACY_PYTHON))
                    self.assertEqual(err, native.err)

    def test_exec_alias_checks_the_command_after_global_options(self):
        for command, reason in (("unknown-command", "Unsupported Python"), ("auth", "Sign-in does not run")):
            with self.subTest(command=command):
                result = self.entry(
                    "start-archive.sh",
                    ["-m", "telegram_archive", "--env-file", "config", "--data-dir", "stats", command],
                    self.base,
                    alias="python",
                    container=False,
                )
                self.assertEqual(result.code, 2)
                self.assertIn(reason, result.err)
                self.assertNotIn(LEGACY_PYTHON, result.err)


class ArchiveDiagnostics(Case):
    def check_bad_backend(self, options, *, binary=None, notice=False):
        # As in 9.x, --data-dir creates its two folders before the settings are read, and nothing else.
        folders = {"work/sample", "work/sample/backups", "work/sample/session"}
        before = set(snapshot(self.root))
        self.run_cli([*options, "stats"], self.base, container=False, binary=binary, unchanged=False)
        self.assertEqual(set(snapshot(self.root)), before | folders)
        for cmd, prefix in (
            (["stats"], "Stats failed: DB_TYPE: unsupported value 'unknown_backend'."),
            (["check-media"], "Media check failed: ValueError"),
            (["export-chat", "--chat", "7", "-o", "test.json"], "Export failed: ValueError"),
        ):
            with self.subTest(options=options, cmd=cmd):
                result = self.run_cli([*options, *cmd], self.base, container=False, binary=binary)
                self.assertEqual(result.code, 1)
                self.assertEqual(result.out, "")
                self.assertEqual(result.err.count("(beside the venv)"), int(notice))
                self.assertNotIn("Database:", result.err)
                failures = lines_starting(result.err, prefix)
                self.assertEqual(len(failures), 1, result.err)
                if cmd[0] != "stats":
                    self.assertEqual(failures[0], prefix)
                    self.assertNotIn("unknown_backend", result.err)

    def test_bad_backend_preserves_command_diagnostics(self):
        self.write("work/settings", "DB_TYPE=unknown_backend\n")
        self.check_bad_backend(["--data-dir", "sample", "--env-file", "settings"])
        self.check_bad_backend(["--env-file=settings", "--data-dir=sample"])

    @unittest.skipIf(IN_CONTAINER, "container mode is forced here")
    def test_venv_notice_and_explicit_file_with_command_diagnostics(self):
        binary = place_binary(_binary, self.root / "project/.venv/bin")
        self.write("project/.env", "DB_TYPE=unknown_backend\n")
        self.check_bad_backend(["--data-dir", "sample"], binary=binary, notice=True)
        self.write("work/settings", "DB_TYPE=unknown_backend\n")
        self.check_bad_backend(["--data-dir", "sample", "--env-file", "settings"], binary=binary)


if __name__ == "__main__":
    unittest.main()
