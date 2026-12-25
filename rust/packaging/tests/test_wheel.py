# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline tests for rust/packaging/wheel.py and the telegram_archive shim.

A shell script stands in for the native program, so no Rust build, network or
Telegram account is needed. Run: python -m unittest discover -s rust/packaging/tests -v
"""

import asyncio
import ctypes
import importlib.util
import os
import platform
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
import zipfile
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("ta_wheel", HERE.parent / "wheel.py")
W = importlib.util.module_from_spec(spec)
spec.loader.exec_module(W)
SHIM = HERE.parent / "python"
spec = importlib.util.spec_from_file_location("ta_binary", SHIM / "telegram_archive" / "_binary.py")
B = importlib.util.module_from_spec(spec)
spec.loader.exec_module(B)

VERSION = "10.0.0"


def host_target():
    machine = platform.machine().lower()
    arch = {"amd64": "x86_64", "x86_64": "x86_64", "arm64": "aarch64", "aarch64": "aarch64"}.get(machine)
    if sys.platform == "darwin":
        return f"{arch}-apple-darwin"
    if sys.platform.startswith("linux"):
        return f"{arch}-unknown-linux-musl"
    return None


def fake_repo(root, version=VERSION):
    root = Path(root)
    (root / "telegram_archive" / "web" / "templates").mkdir(parents=True)
    (root / "telegram_archive" / "web" / "static" / "i18n").mkdir(parents=True)
    (root / "telegram_archive" / "web" / "templates" / "index.html").write_text("<html><body>viewer</body></html>\n")
    (root / "telegram_archive" / "web" / "static" / "app.js").write_text("console.log('synthetic');\n")
    (root / "telegram_archive" / "web" / "static" / "i18n" / "en.json").write_text("{}\n")
    (root / "telegram_archive" / "web" / "static" / ".hidden").write_text("skip me\n")
    (root / "telegram_archive" / "web" / "main.py").write_text("# reference viewer, never shipped\n")
    (root / "README.md").write_text("# Synthetic\n\nA synthetic readme.\n")
    (root / "LICENSE").write_text("GNU GENERAL PUBLIC LICENSE (synthetic copy)\n")
    (root / "pyproject.toml").write_text(
        textwrap.dedent(
            f"""\
            [project]
            name = "telegram-archive"
            version = "{version}"
            description = "Synthetic description."
            readme = "README.md"
            requires-python = ">=3.14"
            license = "GPL-3.0-or-later"
            license-files = ["LICENSE"]
            authors = [{{name = "Example Author", email = "author@example.org"}}]
            classifiers = ["Programming Language :: Python :: 3.14", "Topic :: System :: Archiving :: Backup"]
            dependencies = ["telethon>=1.44.0"]

            [project.urls]
            Homepage = "https://example.org/telegram-archive"
            """
        )
    )
    return root


def fake_program(path, version=VERSION):
    """A POSIX shell script that answers like telegram-archive and records backup runs."""
    path.write_text(
        textwrap.dedent(
            f"""\
            #!/bin/sh
            case "$1" in
              --version) echo "Archive-TG {version}"; exit 0 ;;
              --help) echo "usage: archive-tg [COMMAND] - Archive-TG"; exit 0 ;;
              viewer) echo "Usage: archive-tg viewer [config <check|show|migrate|docs>]"; exit 0 ;;
            esac
            printf '%s\\n' "$@" > "$TA_SYNTH_LOG"
            printf 'web=%s\\nmark=%s\\n' "${{VIEWER_WEB_DIR-}}" "${{SYNTH_MARK-}}" >> "$TA_SYNTH_LOG"
            exit "${{TA_SYNTH_EXIT:-0}}"
            """
        )
    )
    path.chmod(0o755)
    return path


def elf(machine=62, interp=False):
    """A minimal 64-bit little-endian ELF header with one program header."""
    header = bytearray(64)
    header[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<H", header, 18, machine)
    struct.pack_into("<Q", header, 32, 64)  # e_phoff
    struct.pack_into("<HH", header, 54, 56, 1)  # e_phentsize, e_phnum
    phdr = bytearray(56)
    struct.pack_into("<I", phdr, 0, 3 if interp else 1)  # PT_INTERP or PT_LOAD
    return bytes(header + phdr)


def macho(cpu=0x0100000C, minos=(11, 0)):
    """A thin 64-bit Mach-O header with one LC_BUILD_VERSION command."""
    command = struct.pack("<IIIIII", 0x32, 24, 1, (minos[0] << 16) | (minos[1] << 8), 0, 0)
    return struct.pack("<IiiIIIII", 0xFEEDFACF, cpu, 0, 2, 1, len(command), 0, 0) + command


def pe(machine=0x8664):
    data = bytearray(0x80)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 0x40)
    data[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<H", data, 0x44, machine)
    return bytes(data)


class Fixture(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.repo = fake_repo(self.tmp / "repo")
        self.program = fake_program(self.tmp / "telegram-archive")

    def build(self, target=None, out="dist", **kw):
        return W.build(
            self.repo,
            self.program,
            target or host_target() or "x86_64-unknown-linux-musl",
            self.tmp / out,
            unchecked=True,
            **kw,
        )


class VersionAndGate(Fixture):
    def test_gate_accepts_only_the_matching_stable_tag(self):
        self.assertEqual(W.gate("v10.0.0", self.repo), "10.0.0")
        for tag in ("10.0.0", "v10.0.1", "v10.0", "V10.0.0"):
            with self.subTest(tag=tag), self.assertRaises(W.PackagingError):
                W.gate(tag, self.repo)

    def test_gate_refuses_prereleases_and_9x(self):
        for version in ("10.0.0rc1", "10.1.0.dev3", "9.15.0"):
            repo = fake_repo(self.tmp / version, version)
            with self.subTest(version=version), self.assertRaises(W.PackagingError):
                W.gate(f"v{version}", repo)

    def test_non_canonical_version_is_refused(self):
        for version in ("10.0", "v10.0.0", "10.0.0-rc1", "010.0.0", "10.0.0+local"):
            repo = fake_repo(self.tmp / version.replace("+", "_"), version)
            with self.subTest(version=version), self.assertRaises(W.PackagingError):
                W.project(repo)

    def test_program_without_the_version_is_refused(self):
        # ta-export/build.rs silently bundles 9.14.2 when pyproject.toml is absent.
        fake_program(self.program, "9.14.2")
        with self.assertRaisesRegex(W.PackagingError, "does not contain version 10.0.0"):
            self.build()


class BinaryFormat(unittest.TestCase):
    def test_accepts_matching_formats(self):
        W.check_binary(elf(62), "x86_64-unknown-linux-musl")
        W.check_binary(elf(183), "aarch64-unknown-linux-musl")
        W.check_binary(macho(0x0100000C, (11, 0)), "aarch64-apple-darwin")
        W.check_binary(macho(0x01000007, (10, 12)), "x86_64-apple-darwin")
        W.check_binary(pe(), "x86_64-pc-windows-msvc")

    def test_refuses_wrong_or_dynamic_programs(self):
        cases = [
            (elf(62, interp=True), "x86_64-unknown-linux-musl", "dynamically linked"),
            (elf(183), "x86_64-unknown-linux-musl", "ELF machine"),
            (macho(0x01000007), "aarch64-apple-darwin", "CPU type"),
            (macho(0x0100000C, (14, 0)), "aarch64-apple-darwin", "MACOSX_DEPLOYMENT_TARGET"),
            (pe(0xAA64), "x86_64-pc-windows-msvc", "PE machine"),
            (b"#!/bin/sh\n", "x86_64-unknown-linux-musl", "ELF"),
            (b"\x7fELF\x02\x01", "x86_64-unknown-linux-musl", "truncated"),
        ]
        for data, target, message in cases:
            with self.subTest(message=message), self.assertRaisesRegex(W.PackagingError, message):
                W.check_binary(data, target)

    def test_build_checks_the_format_unless_told_not_to(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = fake_repo(Path(tmp) / "repo")
            program = fake_program(Path(tmp) / "telegram-archive")
            with self.assertRaises(W.PackagingError):
                W.build(repo, program, "x86_64-unknown-linux-musl", Path(tmp) / "dist")


class BuildAndCheck(Fixture):
    def test_two_builds_are_byte_identical(self):
        first = self.build(out="a")
        os.utime(self.repo / "README.md", (1, 1))  # file times must not leak in
        second = self.build(out="b")
        self.assertEqual(first.name, second.name)
        self.assertEqual(first.read_bytes(), second.read_bytes())

    def test_every_target_gets_its_tag_and_passes_check(self):
        for target, (tag, kind, _, _) in W.TARGETS.items():
            with self.subTest(target=target):
                wheel = self.build(target, out=target)
                self.assertEqual(wheel.name, f"telegram_archive-{VERSION}-py3-none-{tag}.whl")
                self.assertEqual(W.check(wheel, self.repo, unchecked=True), target)
                exe = "telegram-archive.exe" if kind == "pe" else "telegram-archive"
                with zipfile.ZipFile(wheel) as z:
                    self.assertIn(f"telegram_archive/_bin/{exe}", z.namelist())

    def test_assets_must_match_release_source(self):
        wheel = self.build()
        (self.repo / "telegram_archive/web/static/app.js").write_text("different")
        with self.assertRaisesRegex(W.PackagingError, "differs from the release source"):
            W.check(wheel, self.repo, unchecked=True)

    def test_a_crlf_checkout_builds_and_checks_the_same_wheels(self):
        shutil.copytree(W.SHIM, self.tmp / "shim", ignore=shutil.ignore_patterns("__pycache__"))
        with mock.patch.object(W, "SHIM", self.tmp / "shim"):
            wheel, wrapper = self.build(), W.build_wrapper(self.repo, self.tmp / "dist")
            for root in (self.repo, self.tmp / "shim"):
                for path in root.rglob("*"):
                    if path.is_file():
                        lf = path.read_bytes().replace(b"\r\n", b"\n")
                        path.write_bytes(lf.replace(b"\n", b"\r\n"))
            self.assertIn(b"\r\n", (self.repo / "LICENSE").read_bytes())
            self.assertEqual(self.build(out="crlf").read_bytes(), wheel.read_bytes())
            self.assertEqual(W.build_wrapper(self.repo, self.tmp / "crlf").read_bytes(), wrapper.read_bytes())
            W.check(wheel, self.repo, unchecked=True)
            W.check_wrapper(wrapper, self.repo)

    def test_binary_assets_keep_their_bytes(self):
        static = self.repo / "telegram_archive/web/static"
        assets = {"icon.png": b"\x89PNG\r\n\x1a\n", "nul.bin": b"a\r\n\0"}
        for name, data in assets.items():
            (static / name).write_bytes(data)
        wheel = self.build()
        W.check(wheel, self.repo, unchecked=True)
        with zipfile.ZipFile(wheel) as z:
            for name, data in assets.items():
                self.assertEqual(z.read(f"telegram_archive/web/static/{name}"), data)

    def test_a_wheel_with_crlf_text_is_refused(self):
        version, info, files = W.entries(self.repo, self.program, "x86_64-unknown-linux-musl", unchecked=True)
        for name in (
            "telegram_archive/web/templates/index.html",
            "telegram_archive/_binary.py",
            f"{info}/licenses/LICENSE",
        ):
            with self.subTest(name=name):
                changed = [(n, d.replace(b"\n", b"\r\n") if n == name else d, mode) for n, d, mode in files]
                # RECORD is right, so only the comparison with the source can refuse it.
                path = self.tmp / "crlf" / W.wheel_name(version, "x86_64-unknown-linux-musl")
                wheel = W._write(path, info, changed)
                with self.assertRaisesRegex(W.PackagingError, f"{name} differs from the release source"):
                    W.check(wheel, self.repo, unchecked=True)

    def test_the_wrapper_holds_only_metadata_and_one_exact_dependency(self):
        wheel = W.build_wrapper(self.repo, self.tmp / "dist")
        self.assertEqual(wheel.name, f"archive_tg-{VERSION}-py3-none-any.whl")
        W.check_wrapper(wheel, self.repo)
        info = f"archive_tg-{VERSION}.dist-info"
        with zipfile.ZipFile(wheel) as z:
            self.assertEqual(
                sorted(z.namelist()), [f"{info}/{n}" for n in ("METADATA", "RECORD", "WHEEL", "licenses/LICENSE")]
            )
            meta = z.read(f"{info}/METADATA").decode()
            self.assertIn("Name: archive-tg\n", meta)
            requires = [line for line in meta.splitlines() if line.startswith("Requires-Dist: ")]
            self.assertEqual(requires, [f"Requires-Dist: telegram-archive=={VERSION}"])
            self.assertIn("Root-Is-Purelib: true\nTag: py3-none-any\n", z.read(f"{info}/WHEEL").decode())

    def test_check_refuses_a_wrapper_with_files_or_another_dependency(self):
        for label, name, change in (
            ("module", "telegram_archive/__init__.py", None),
            ("command", f"archive_tg-{VERSION}.dist-info/entry_points.txt", None),
            ("loose dependency", None, lambda content: content.replace(b"telegram-archive==", b"telegram-archive>=")),
        ):
            with self.subTest(label=label):
                version, info, files = W.wrapper_entries(self.repo)
                if change:
                    files = [(n, change(content), mode) for n, content, mode in files]
                else:
                    files.append((name, b"", False))
                # RECORD is right, so only the contents rule can refuse it.
                wheel = W._write(self.tmp / label / f"archive_tg-{version}-py3-none-any.whl", info, files)
                with self.assertRaisesRegex(W.PackagingError, "must hold only its metadata"):
                    W.check_wrapper(wheel, self.repo)

    def test_contents(self):
        wheel = self.build()
        with zipfile.ZipFile(wheel) as z:
            names = z.namelist()
            info = f"telegram_archive-{VERSION}.dist-info"
            self.assertEqual(names[-1], f"{info}/RECORD")
            self.assertIn("telegram_archive/web/templates/index.html", names)
            self.assertIn("telegram_archive/web/static/i18n/en.json", names)
            self.assertNotIn("telegram_archive/web/static/.hidden", names)
            self.assertIn(f"{info}/licenses/LICENSE", names)
            self.assertEqual(z.read("telegram_archive/_version.py").decode(), f'__version__ = "{VERSION}"\n')
            # The reference viewer module never ships; the shim's retired stub does.
            self.assertIn(b"retired", z.read("telegram_archive/web/main.py"))
            meta = z.read(f"{info}/METADATA").decode()
            self.assertIn(f"Version: {VERSION}\n", meta)
            self.assertIn("Requires-Python: >=3.10\n", meta)
            self.assertIn("License-Expression: GPL-3.0-or-later\n", meta)
            self.assertNotIn("Requires-Dist", meta)
            self.assertIn("Name: telegram-archive\n", meta)
            self.assertEqual(
                z.read(f"{info}/entry_points.txt").decode().splitlines(),
                [
                    "[console_scripts]",
                    "archive-tg = telegram_archive._binary:main",
                    "telegram-archive = telegram_archive._binary:main",
                ],
            )
            self.assertNotIn("Python :: 3.14", meta)
            self.assertIn("Root-Is-Purelib: false", z.read(f"{info}/WHEEL").decode())
            mode = z.getinfo("telegram_archive/_bin/telegram-archive").external_attr >> 16
            self.assertEqual(mode & 0o777, 0o755)

    def _rewrite(self, wheel, change):
        out = wheel.with_name("tampered") / wheel.name
        out.parent.mkdir()
        with zipfile.ZipFile(wheel) as src, zipfile.ZipFile(out, "w") as dst:
            for item in src.infolist():
                data = change(item.filename, src.read(item.filename))
                if data is not None:
                    dst.writestr(item, data)
        return out

    def test_check_fails_on_tampering(self):
        # Positive controls: each change must turn the check red.
        wheel = self.build()
        changes = {
            "hash": lambda n, d: d + b"#" if n.endswith("__init__.py") else d,
            "extra file": None,
            "missing index": lambda n, d: None if n.endswith("templates/index.html") else d,
            "version file": lambda n, d: b'__version__ = "9.14.2"\n' if n.endswith("_version.py") else d,
        }
        for label, change in changes.items():
            with self.subTest(label=label):
                if change is None:
                    tampered = wheel.with_name("extra") / wheel.name
                    tampered.parent.mkdir()
                    shutil.copy(wheel, tampered)
                    with zipfile.ZipFile(tampered, "a") as z:
                        z.writestr("telegram_archive/scheduler.py", "")
                else:
                    tampered = self._rewrite(wheel, change)
                with self.assertRaises(W.PackagingError):
                    W.check(tampered, self.repo, unchecked=True)
                shutil.rmtree(tampered.parent)

    def test_check_refuses_another_version(self):
        wheel = self.build()
        with self.assertRaisesRegex(W.PackagingError, "differs from pyproject"):
            W.check(wheel, fake_repo(self.tmp / "other", "10.0.1"), unchecked=True)

    def test_all_targets_flag(self):
        wheels = [str(self.build(target)) for target in W.TARGETS]
        wrapper = str(W.build_wrapper(self.repo, self.tmp / "dist"))
        options = ["--repo-root", str(self.repo), "--unchecked-binary"]
        self.assertEqual(W.main(["check", wheels[0], *options]), 0)
        self.assertEqual(W.main(["check", wheels[0], wheels[0], *options]), 1)
        self.assertEqual(W.main(["check", *wheels, wrapper, *options, "--all-targets"]), 0)
        self.assertEqual(W.main(["check", *wheels, *options, "--all-targets"]), 1)
        self.assertEqual(W.main(["check", *wheels[1:], wrapper, *options, "--all-targets"]), 1)


@unittest.skipUnless(os.name == "posix" and host_target(), "the synthetic program is a POSIX shell script")
class Installed(Fixture):
    """Install the wheel offline into a fresh venv and use it like a pip user."""

    def setUp(self):
        super().setUp()
        self.wheel = self.build()
        self.python, self.cli = W.install(self.wheel, self.tmp / "venv")
        self.work = self.tmp / "work"
        self.work.mkdir()

    def test_smoke_passes_and_fails_on_a_wrong_version(self):
        W.smoke(self.wheel, self.repo)
        with self.assertRaisesRegex(W.PackagingError, "expected 'Archive-TG 10.0.1'"):
            W.smoke(self.wheel, fake_repo(self.tmp / "newer", "10.0.1"))

    def test_installing_the_wrapper_gives_both_working_commands(self):
        W.build_wrapper(self.repo, self.wheel.parent)
        venv = self.tmp / "wrapper"
        subprocess.run([sys.executable, "-m", "venv", str(venv)], check=True)
        python, cli = W.venv_paths(venv)
        pip = [str(python), "-m", "pip", "--disable-pip-version-check"]
        subprocess.run(
            [*pip, "install", "-q", "--no-index", "--find-links", str(self.wheel.parent), "archive-tg"], check=True
        )
        subprocess.run([*pip, "check"], check=True, stdout=subprocess.DEVNULL)
        for command in (cli, W.venv_paths(venv, "telegram-archive")[1]):
            self.assertEqual(W._run([command, "--version"], self.work, W.clean_env()), f"Archive-TG {VERSION}\n")

    def run_backup(self, body, **env):
        log = self.tmp / "backup.log"
        script = "import asyncio, telegram_archive as ta\n" + textwrap.dedent(body)
        result = subprocess.run(
            [str(self.python), "-I", "-c", script],
            cwd=self.work,
            env=W.clean_env(TA_SYNTH_LOG=str(log), **env),
            capture_output=True,
            text=True,
            timeout=60,
        )
        return result, (log.read_text().splitlines() if log.exists() else None)

    def test_run_backup_runs_the_program_once(self):
        result, log = self.run_backup(
            "asyncio.run(ta.run_backup({'SYNTH_MARK': 'from-mapping'}, env_file='custom.env'))"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log[:3], ["--env-file", "custom.env", "backup"])
        self.assertEqual(log[3], "web=")  # Do not override a path from --env-file.
        self.assertEqual(log[4], "mark=from-mapping")

    def test_run_backup_failure_raises(self):
        result, _ = self.run_backup(
            """
            try:
                asyncio.run(ta.run_backup())
            except RuntimeError as e:
                assert "status 3" in str(e), e
            else:
                raise SystemExit("no error")
            """,
            TA_SYNTH_EXIT="3",
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_run_backup_refuses_a_client_or_config_object(self):
        result, log = self.run_backup(
            """
            for call in (lambda: ta.run_backup(None, object()), lambda: ta.run_backup(account_id=1),
                         lambda: ta.run_backup(object())):
                try:
                    asyncio.run(call())
                except TypeError as e:
                    assert ta.UPGRADE_URL in str(e), e
                else:
                    raise SystemExit("accepted")
            """
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsNone(log)

    def test_explicit_viewer_web_dir_wins(self):
        result, log = self.run_backup("asyncio.run(ta.run_backup())", VIEWER_WEB_DIR="/srv/custom-web")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log[1], "web=/srv/custom-web")

    def test_console_script_passes_arguments_and_exit_code(self):
        log = self.tmp / "cli.log"
        env = W.clean_env(TA_SYNTH_LOG=str(log), TA_SYNTH_EXIT="5")
        result = subprocess.run([str(self.cli), "export", "--chat", "a b"], cwd=self.work, env=env)
        self.assertEqual(result.returncode, 5)
        self.assertEqual(log.read_text().splitlines()[:3], ["export", "--chat", "a b"])


class CleanEnv(unittest.TestCase):
    def test_settings_that_can_point_the_smoke_at_real_data_are_removed(self):
        redirects = {
            "DATABASE_DIR": "/real/archive",
            "DATABASE_URL_FILE": "/real/database-url",
            "DATABASE_URL": "sqlite:////real/archive.db",
            "DATABASE_PATH": "/real/archive.db",
            "DB_PATH": "/real/archive.db",
            "SQLITE_PATH": "/real/archive.db",
            "POSTGRES_HOST": "db.invalid",
            "ALEMBIC_CONFIG": "/real/alembic.ini",
            "BACKUP_PATH": "/real/backups",
            "MEDIA_PATH": "/real/media",
            "SESSION_DIR": "/real/sessions",
            "THUMBNAIL_CACHE_DIR": "/real/thumbnails",
            "HEARTBEAT_FILE": "/real/heartbeat",
            "CHAT_IDS_FILE": "/real/chat-ids",
            "VIEWER_PASSWORD_FILE": "/real/password",
            "TELEGRAM_API_HASH_FILE": "/real/api-hash",
            "SSL_CERT_FILE": "/real/ca.pem",
        }
        with mock.patch.dict(os.environ, {**redirects, "KEEP_THIS_SETTING": "kept"}):
            env = W.clean_env(BACKUP_PATH="/smoke/backups")
        self.assertEqual(sorted(set(redirects) & set(env)), ["BACKUP_PATH"])
        self.assertEqual(env["BACKUP_PATH"], "/smoke/backups")
        self.assertEqual(env["KEEP_THIS_SETTING"], "kept")
        self.assertIn("PATH", env)


# The program ignores SIGTERM, so only escalation, the process group or the job
# object can stop it once its launcher has gone.
PROGRAM = """\
import pathlib, signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
pathlib.Path(sys.argv[1]).write_text("up")
time.sleep(120)
"""
# Ctrl+Break takes this program a second to shut down, as a real one may need.
SLOW_STOP = """\
import pathlib, signal, sys, time
def stop(*_):
    time.sleep(1)
    pathlib.Path(sys.argv[1] + ".clean").write_text("stopped")
    raise SystemExit(7)
signal.signal(signal.SIGBREAK, stop)
pathlib.Path(sys.argv[1]).write_text("up")
while True:
    time.sleep(0.1)
"""
# Starts another program, as MEDIA_OPEN_CMD does, and waits.
OPENER = """\
import subprocess, sys, time
subprocess.Popen([sys.executable, *sys.argv[1:]])
time.sleep(120)
"""
LAUNCHER = "import subprocess, sys\nsubprocess.Popen([sys.executable, *sys.argv[1:]]).wait()\n"


class JobDouble:
    """Stands in for the Windows job object on every OS; any use after close fails."""

    def __init__(self, pid):
        self.pid, self.closes = pid, 0

    def _check_open(self):
        if self.closes:
            raise W.PackagingError("the job object is already closed")

    def members(self):
        self._check_open()
        return []

    def terminate(self):
        self._check_open()

    def close(self):
        self._check_open()
        self.closes += 1


class ProcessCleanup(unittest.TestCase):
    """A launcher that starts the real program, like the Windows console script."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        (self.tmp / "program.py").write_text(PROGRAM)
        (self.tmp / "launcher.py").write_text(LAUNCHER)
        self.ready = self.tmp / "ready"

    def wait_until_ready(self, process):
        for _ in range(600):
            if self.ready.exists() or process.poll() is not None:
                break
            time.sleep(0.05)
        self.assertTrue(self.ready.exists(), "the program never started")

    def test_stop_reaches_a_program_that_ignores_sigterm_and_outlives_its_launcher(self):
        args = [sys.executable, str(self.tmp / "launcher.py"), str(self.tmp / "program.py"), str(self.ready)]
        tree = W.ProcessTree(args)
        self.addCleanup(tree.close)
        try:
            self.wait_until_ready(tree.process)
            self.assertGreaterEqual(len(tree.survivors()), 2)
            self.assertTrue(any("program.py" in line for line in W.running_from(self.tmp)))
        finally:
            tree.stop()
        self.assertEqual(tree.survivors(), [])
        W.assert_none_running(self.tmp)

    def test_the_job_stays_open_for_every_check_and_closes_once(self):
        jobs = []

        def attach(pid):
            jobs.append(JobDouble(pid))
            return jobs[-1]

        tree = W.ProcessTree([sys.executable, "-c", "pass"], job=attach)
        tree.stop(grace=0)
        self.assertEqual(tree.survivors(), [])
        tree.close()
        tree.close()
        self.assertEqual(jobs[0].closes, 1)
        with self.assertRaisesRegex(W.PackagingError, "already closed"):
            tree.survivors()

    def test_leftover_check_fails_on_a_program_outside_any_tree(self):
        # Positive control: an escaped program must fail the check.
        escaped = subprocess.Popen([sys.executable, str(self.tmp / "program.py"), str(self.ready)])
        try:
            self.wait_until_ready(escaped)
            with self.assertRaisesRegex(W.PackagingError, "still running"):
                W.assert_none_running(self.tmp, grace=0)
        finally:
            escaped.kill()
            escaped.wait()


class Kernel32:
    """The job calls of kernel32 on every system. ``fail`` names the call that is refused."""

    def __init__(self, fail=None):
        self.calls, self.flags = [], None
        answers = {
            "CreateJobObjectW": lambda *args: 41,
            "SetInformationJobObject": self._limits,
            "OpenProcess": lambda *args: 42,
            "AssignProcessToJobObject": lambda *args: 1,
            "CloseHandle": lambda *args: 1,
        }
        for name, answer in answers.items():
            setattr(self, name, self._call(name, (lambda *args: 0) if name == fail else answer))

    def _call(self, name, answer):
        def call(*args):
            self.calls.append((name, *args))
            return answer(*args)

        return call

    def _limits(self, job, kind, info, size):
        # LimitFlags follows two 64-bit times in JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
        self.flags = ctypes.cast(info, ctypes.POINTER(ctypes.c_uint32))[4]
        return 1

    def named(self, name):
        return [args for call, *args in self.calls if call == name]


class LauncherProcessCleanup(unittest.TestCase):
    """The program must not outlive the Python launcher that started it."""

    def windows(self, kernel32):
        """Take the Windows path of the launcher, with Python as the program."""
        self.enterContext(mock.patch.object(B.os, "name", "nt"))
        self.enterContext(mock.patch.object(B, "binary_path", lambda: sys.executable))
        self.enterContext(mock.patch.object(ctypes, "WinDLL", kernel32, create=True))
        # Only Windows has SIGBREAK; SIGTERM exists everywhere.
        number = getattr(signal, "SIGBREAK", signal.SIGTERM)
        self.enterContext(mock.patch.object(signal, "SIGBREAK", number, create=True))
        self.addCleanup(signal.signal, number, signal.getsignal(number))

    def test_the_program_joins_a_job_that_ends_with_the_launcher(self):
        kernel32 = Kernel32()
        self.windows(lambda *args, **kwargs: kernel32)
        self.assertEqual(B.main(["-c", "raise SystemExit(7)"]), 7)
        # KILL_ON_JOB_CLOSE, and SILENT_BREAKAWAY_OK for what the program starts.
        self.assertEqual(kernel32.flags, 0x3000)
        self.assertEqual(kernel32.named("AssignProcessToJobObject"), [[41, 42]])
        # The job stays open until the program has ended.
        self.assertEqual(kernel32.calls[-1], ("CloseHandle", 41))
        self.assertEqual(kernel32.named("CloseHandle"), [[42], [41]])

    def test_run_backup_joins_the_same_job(self):
        kernel32 = Kernel32()
        program = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, program, True)
        # Python runs a script named "backup" from the current folder.
        (program / "backup").write_text("raise SystemExit(7)\n")
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(program)
        # A checkout cannot import the package: only the wheel holds its _version.py.
        retired = mock.Mock(UPGRADE_URL="https://example.org")
        modules = {"telegram_archive": mock.Mock(), "telegram_archive._retired": retired}
        self.enterContext(mock.patch.dict(sys.modules, modules))
        self.windows(lambda *args, **kwargs: kernel32)
        with self.assertRaisesRegex(RuntimeError, "status 7"):
            asyncio.run(B.run_backup())
        self.assertEqual(kernel32.named("AssignProcessToJobObject"), [[41, 42]])
        self.assertEqual(kernel32.calls[-1], ("CloseHandle", 41))

    def test_the_program_runs_when_no_job_can_be_made(self):
        def missing(*args, **kwargs):
            raise OSError("no kernel32")

        self.windows(missing)
        self.assertEqual(B.main(["-c", "raise SystemExit(7)"]), 7)
        for call in ("CreateJobObjectW", "SetInformationJobObject", "OpenProcess", "AssignProcessToJobObject"):
            with self.subTest(refused=call):
                kernel32 = Kernel32(fail=call)
                with mock.patch.object(ctypes, "WinDLL", lambda *args, _k=kernel32, **kwargs: _k):
                    self.assertEqual(B.main(["-c", "raise SystemExit(7)"]), 7)
                opened = {"CreateJobObjectW": 0, "SetInformationJobObject": 1, "OpenProcess": 1}.get(call, 2)
                self.assertEqual(len(kernel32.named("CloseHandle")), opened)

    def test_ctrl_c_waits_for_the_exit_code_of_the_program(self):
        kernel32 = Kernel32()
        self.windows(lambda *args, **kwargs: kernel32)
        wait, pressed = subprocess.Popen.wait, []

        def interrupted(process, timeout=None):
            if not pressed:
                pressed.append(True)
                raise KeyboardInterrupt
            return wait(process, timeout)

        with mock.patch.object(subprocess.Popen, "wait", interrupted):
            self.assertEqual(B.main(["-c", "raise SystemExit(7)"]), 7)
        self.assertEqual(kernel32.calls[-1], ("CloseHandle", 41))

    def test_ctrl_break_does_not_end_the_launcher(self):
        self.windows(lambda *args, **kwargs: Kernel32())
        wait, pressed = subprocess.Popen.wait, []

        def interrupted(process, timeout=None):
            handler = signal.getsignal(signal.SIGBREAK)
            self.assertTrue(callable(handler), "Ctrl+Break still ends the launcher")
            pressed.append(handler(signal.SIGBREAK, None))
            return wait(process, timeout)

        with mock.patch.object(subprocess.Popen, "wait", interrupted):
            self.assertEqual(B.main(["-c", "raise SystemExit(7)"]), 7)
        self.assertTrue(pressed)

    def test_the_exit_code_of_a_program_ended_by_ctrl_break_fits_a_c_long(self):
        self.windows(lambda *args, **kwargs: Kernel32())
        wait = subprocess.Popen.wait
        ended = lambda process, timeout=None: wait(process, timeout) or 0xC000013A  # noqa: E731
        with mock.patch.object(subprocess.Popen, "wait", ended):
            self.assertEqual(B.main(["-c", "pass"]), 0xC000013A - 2**32)

    def launch(self, program, *more, **options):
        """Run ``program`` through the real launcher until it, or what it starts, is up."""
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp, True)
        (tmp / "program.py").write_text(program)
        (tmp / "opened.py").write_text(PROGRAM)
        ready = tmp / "ready"
        run = (
            "import sys\n"
            "sys.path.insert(0, sys.argv[1])\n"
            "from telegram_archive import _binary\n"
            "_binary.binary_path = lambda: sys.executable\n"
            "raise SystemExit(_binary.main(sys.argv[2:]))\n"
        )
        # The package of a checkout has no _version.py, which only the wheel holds.
        package = tmp / "shim" / "telegram_archive"
        shutil.copytree(SHIM / "telegram_archive", package)
        (package / "_version.py").write_text('__version__ = "10.0.0"\n')
        args = [str(package.parent), str(tmp / "program.py"), *(str(tmp / name) for name in more), str(ready)]
        launcher = subprocess.Popen([sys.executable, "-c", run, *args], **options)
        self.addCleanup(launcher.wait)
        self.addCleanup(launcher.kill)
        for _ in range(600):
            if ready.exists() or launcher.poll() is not None:
                break
            time.sleep(0.05)
        self.assertTrue(ready.exists(), "the program never started")
        return launcher, tmp

    @unittest.skipUnless(os.name == "nt", "Windows does not end a child with its parent")
    def test_a_force_stop_of_the_launcher_ends_the_program(self):
        launcher, tmp = self.launch(PROGRAM)
        launcher.kill()  # TerminateProcess, as Stop-Process -Force does
        launcher.wait()
        W.assert_none_running(tmp)

    @unittest.skipUnless(os.name == "nt", "only Windows has job objects")
    def test_what_the_program_started_outlives_a_force_stop(self):
        launcher, tmp = self.launch(OPENER, "opened.py")
        launcher.kill()
        launcher.wait()
        for _ in range(100):
            left = W.running_from(tmp)
            if not any("program.py" in line for line in left):
                break
            time.sleep(0.1)
        for line in left:
            subprocess.run(["taskkill", "/F", "/PID", line.split()[0]], capture_output=True)
        self.assertTrue(left, "the opened program was ended with the launcher")
        self.assertFalse([line for line in left if "program.py" in line])

    @unittest.skipUnless(os.name == "nt", "only Windows has Ctrl+Break")
    def test_ctrl_break_lets_the_program_shut_down(self):
        launcher, tmp = self.launch(SLOW_STOP, creationflags=0x200)  # CREATE_NEW_PROCESS_GROUP
        launcher.send_signal(signal.CTRL_BREAK_EVENT)
        self.assertEqual(launcher.wait(30), 7)
        self.assertTrue((tmp / "ready.clean").exists(), "the program was ended before it shut down")


if __name__ == "__main__":
    unittest.main()
