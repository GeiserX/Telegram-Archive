# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline tests for rust/packaging/wheel.py, the tg_archive shim and the telegram-archive bridge.

A shell script stands in for the native program, so no Rust build, network or
Telegram account is needed. Run: python -m unittest discover -s rust/packaging/tests -v
"""

import csv
import importlib.util
import io
import os
import platform
import shutil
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

VERSION = "10.0.0"


def host_target():
    machine = platform.machine().lower()
    arch = {"amd64": "x86_64", "x86_64": "x86_64", "arm64": "aarch64", "aarch64": "aarch64"}.get(machine)
    if sys.platform == "darwin":
        return f"{arch}-apple-darwin"
    if sys.platform.startswith("linux"):
        return f"{arch}-unknown-linux-musl"
    return None


def fake_repo(root, version=VERSION, name="tg-archive"):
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
            name = "{name}"
            version = "{version}"
            description = "Synthetic description."
            readme = "README.md"
            requires-python = ">=3.14"
            license = "GPL-3.0-or-later"
            license-files = ["LICENSE"]
            authors = [{{name = "Example Author", email = "author@example.org"}}]
            classifiers = [
                "Development Status :: 5 - Production/Stable",
                "Programming Language :: Python :: 3.14",
                "Topic :: System :: Archiving :: Backup",
            ]
            dependencies = ["telethon>=1.44.0"]

            [project.urls]
            Homepage = "https://example.org/tg-archive"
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
              --version) echo "telegram-archive {version}"; exit 0 ;;
              --help) echo "Usage: telegram-archive [COMMAND]"; exit 0 ;;
              viewer) echo "Usage: telegram-archive viewer [config <check|show|migrate|docs>]"; exit 0 ;;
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


def rewrite(wheel, out_dir, change=lambda name, data: data, add=()):
    """Copy a wheel with entries changed, dropped (None) or added, and a RECORD that matches.

    The RECORD is rewritten so a check fails on the rule under test, not on the hash.
    """
    out = Path(out_dir) / Path(wheel).name
    out.parent.mkdir(parents=True)
    with zipfile.ZipFile(wheel) as src:
        record = next(n for n in src.namelist() if n.endswith(".dist-info/RECORD"))
        files = [(n, change(n, src.read(n))) for n in src.namelist() if n != record]
    files = [(n, d) for n, d in files if d is not None] + list(add)
    rows = io.StringIO()
    writer = csv.writer(rows, lineterminator="\n")
    for name, data in files:
        writer.writerow([name, W._hash(data), len(data)])
    writer.writerow([record, "", ""])
    with zipfile.ZipFile(out, "w") as dst:
        for name, data in [*files, (record, rows.getvalue().encode())]:
            entry = zipfile.ZipInfo(name, W.ZIP_DATE)
            entry.create_system = 3
            entry.external_attr = (0o100755 if "/_bin/" in name else 0o100644) << 16
            dst.writestr(entry, data)
    return out


# What the installed-files audit reports when one package broke another.
BROKEN = "is missing|was overwritten"
COLLIDING_SCRIPT = W.ENTRY_POINTS + b"telegram-archive = tg_archive._binary:main\n"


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

    def bridge(self, out="bridge"):
        return W.build_bridge(self.repo, self.tmp / out)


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

    def test_bridge_gate_only_on_10_0_0(self):
        self.assertEqual(W.gate("v10.0.0", self.repo, bridge=True), "10.0.0")
        for version in ("10.0.1", "10.1.0", "11.0.0"):
            repo = fake_repo(self.tmp / version, version)
            with self.subTest(version=version):
                self.assertEqual(W.gate(f"v{version}", repo), version)
                with self.assertRaisesRegex(W.PackagingError, "published once"):
                    W.gate(f"v{version}", repo, bridge=True)
        # The bridge gate keeps every tg-archive rule too.
        with self.assertRaises(W.PackagingError):
            W.gate("v10.0.1", self.repo, bridge=True)

    def test_project_must_be_tg_archive(self):
        repo = fake_repo(self.tmp / "old", name="telegram-archive")
        with self.assertRaisesRegex(W.PackagingError, "expected 'tg-archive'"):
            W.project(repo)

    def test_9x_root_project_keeps_its_old_name_until_the_switch(self):
        repo = fake_repo(self.tmp / "9x", "9.14.2", name="telegram-archive")
        self.assertEqual(W.project(repo)["name"], "telegram-archive")
        with self.assertRaisesRegex(W.PackagingError, "9.x stays the pure Python package"):
            W.gate("v9.14.2", repo)
        for name in ("telegram_archive", "tg-archive-viewer"):
            other = fake_repo(self.tmp / name, "9.14.2", name=name)
            with self.subTest(name=name), self.assertRaisesRegex(W.PackagingError, "expected 'tg-archive'"):
                W.project(other)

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
                self.assertEqual(wheel.name, f"tg_archive-{VERSION}-py3-none-{tag}.whl")
                self.assertEqual(W.check(wheel, self.repo, unchecked=True), target)
                exe = "telegram-archive.exe" if kind == "pe" else "telegram-archive"
                with zipfile.ZipFile(wheel) as z:
                    self.assertIn(f"tg_archive/_bin/{exe}", z.namelist())

    def test_assets_must_match_release_source(self):
        wheel = self.build()
        (self.repo / "telegram_archive/web/static/app.js").write_text("different")
        with self.assertRaisesRegex(W.PackagingError, "differs from the release source"):
            W.check(wheel, self.repo, unchecked=True)

    def test_contents(self):
        wheel = self.build()
        with zipfile.ZipFile(wheel) as z:
            names = z.namelist()
            info = f"tg_archive-{VERSION}.dist-info"
            self.assertEqual(names[-1], f"{info}/RECORD")
            self.assertIn("tg_archive/web/templates/index.html", names)
            self.assertIn("tg_archive/web/static/i18n/en.json", names)
            self.assertNotIn("tg_archive/web/static/.hidden", names)
            self.assertNotIn("tg_archive/web/main.py", names)
            self.assertEqual([n for n in names if not n.startswith(("tg_archive/", f"{info}/"))], [])
            self.assertIn(f"{info}/licenses/LICENSE", names)
            self.assertEqual(z.read("tg_archive/_version.py").decode(), f'__version__ = "{VERSION}"\n')
            self.assertEqual(
                z.read(f"{info}/entry_points.txt"), b"[console_scripts]\ntg-archive = tg_archive._binary:main\n"
            )
            meta = z.read(f"{info}/METADATA").decode()
            self.assertIn("Name: tg-archive\n", meta)
            self.assertIn(f"Version: {VERSION}\n", meta)
            self.assertIn("Requires-Python: >=3.10\n", meta)
            self.assertIn("License-Expression: GPL-3.0-or-later\n", meta)
            self.assertNotIn("Requires-Dist", meta)
            self.assertNotIn("Python :: 3.14", meta)
            self.assertIn("Root-Is-Purelib: false", z.read(f"{info}/WHEEL").decode())
            mode = z.getinfo("tg_archive/_bin/telegram-archive").external_attr >> 16
            self.assertEqual(mode & 0o777, 0o755)

    def test_check_fails_on_tampering(self):
        # Positive controls: each change must turn the check red.
        wheel = self.build()
        info = f"tg_archive-{VERSION}.dist-info"
        cases = {
            "hash": (None, None, "RECORD hash"),
            "extra file": (lambda n, d: d, [("tg_archive/scheduler.py", b"")], "unexpected file"),
            "old package": (lambda n, d: d, [("telegram_archive/__init__.py", b"")], "unexpected file"),
            "missing index": (lambda n, d: None if n.endswith("templates/index.html") else d, (), "missing"),
            "version file": (
                lambda n, d: b'__version__ = "9.14.2"\n' if n.endswith("_version.py") else d,
                (),
                "_version.py",
            ),
            "old command": (
                lambda n, d: COLLIDING_SCRIPT if n == f"{info}/entry_points.txt" else d,
                (),
                "entry points",
            ),
            "dependency": (
                lambda n, d: (
                    d.replace(b"Requires-Python", b"Requires-Dist: telethon\nRequires-Python")
                    if n == f"{info}/METADATA"
                    else d
                ),
                (),
                "must not depend",
            ),
        }
        for label, (change, add, message) in cases.items():
            with self.subTest(label=label):
                out = self.tmp / "tampered" / label.replace(" ", "-")
                if change is None:
                    out.mkdir(parents=True)
                    tampered = out / wheel.name
                    with zipfile.ZipFile(wheel) as src, zipfile.ZipFile(tampered, "w") as dst:
                        for item in src.infolist():
                            data = src.read(item.filename)
                            dst.writestr(item, data + b"#" if item.filename.endswith("__init__.py") else data)
                else:
                    tampered = rewrite(wheel, out, change, add)
                with self.assertRaisesRegex(W.PackagingError, message):
                    W.check(tampered, self.repo, unchecked=True)

    def test_check_refuses_another_version(self):
        wheel = self.build()
        with self.assertRaisesRegex(W.PackagingError, "differs from pyproject"):
            W.check(wheel, fake_repo(self.tmp / "other", "10.0.1"), unchecked=True)

    def test_all_targets_flag(self):
        wheel = self.build("x86_64-unknown-linux-musl")
        self.assertEqual(W.main(["check", str(wheel), "--repo-root", str(self.repo), "--unchecked-binary"]), 0)
        self.assertEqual(
            W.main(["check", str(wheel), "--repo-root", str(self.repo), "--unchecked-binary", "--all-targets"]), 1
        )


class Bridge(Fixture):
    INFO = "telegram_archive-10.0.0.dist-info"

    def test_contents_and_metadata(self):
        wheel = self.bridge()
        self.assertEqual(wheel.name, "telegram_archive-10.0.0-py3-none-any.whl")
        W.check_bridge(wheel, self.repo)
        with zipfile.ZipFile(wheel) as z:
            names = z.namelist()
            self.assertEqual(
                sorted(n for n in names if not n.startswith(self.INFO)),
                sorted(f"telegram_archive/{rel}" for rel in W.BRIDGE_FILES),
            )
            meta = z.read(f"{self.INFO}/METADATA").decode()
            head = meta.split("\n\n", 1)[0].splitlines()
            self.assertIn("Name: telegram-archive", head)
            self.assertIn("Version: 10.0.0", head)
            self.assertEqual(
                [h for h in head if h.startswith("Requires-Dist")], ["Requires-Dist: tg-archive>=10.0.0,<11"]
            )
            self.assertIn("Classifier: Development Status :: 7 - Inactive", head)
            self.assertNotIn("Classifier: Development Status :: 5 - Production/Stable", head)
            self.assertIn("pip install tg-archive", meta)
            self.assertIn("pip uninstall telegram-archive", meta)
            self.assertIn("Root-Is-Purelib: true", z.read(f"{self.INFO}/WHEEL").decode())
            self.assertEqual(
                z.read(f"{self.INFO}/entry_points.txt"),
                b"[console_scripts]\ntelegram-archive = tg_archive._binary:main\n",
            )

    def test_bridge_does_not_depend_on_the_project_version(self):
        repo = fake_repo(self.tmp / "later", "10.3.0")
        self.assertEqual(W.build_bridge(repo, self.tmp / "a").read_bytes(), self.bridge("b").read_bytes())

    def test_check_bridge_fails_on_tampering(self):
        wheel = self.bridge()
        meta = f"{self.INFO}/METADATA"
        cases = {
            "extra module": (lambda n, d: d, [("tg_archive/__init__.py", b"")], "unexpected files"),
            "program": (lambda n, d: d, [("telegram_archive/_bin/telegram-archive", b"x")], "unexpected files"),
            "missing module": (lambda n, d: None if n.endswith("config.py") else d, (), "missing files"),
            "changed module": (lambda n, d: d + b"\n" if n.endswith("__main__.py") else d, (), "release source"),
            "no requirement": (
                lambda n, d: d.replace(b"Requires-Dist: tg-archive>=10.0.0,<11\n", b"") if n == meta else d,
                (),
                "require exactly",
            ),
            "open requirement": (
                lambda n, d: d.replace(b">=10.0.0,<11", b"") if n == meta else d,
                (),
                "require exactly",
            ),
            "second requirement": (
                lambda n, d: (
                    d.replace(b"Requires-Python", b"Requires-Dist: telethon\nRequires-Python") if n == meta else d
                ),
                (),
                "require exactly",
            ),
            "version": (
                lambda n, d: d.replace(b"Version: 10.0.0", b"Version: 10.0.1") if n == meta else d,
                (),
                "METADATA",
            ),
            "command": (
                lambda n, d: W.ENTRY_POINTS if n.endswith("entry_points.txt") else d,
                (),
                "entry points",
            ),
            "platform": (
                lambda n, d: (
                    d.replace(b"Root-Is-Purelib: true", b"Root-Is-Purelib: false") if n.endswith("WHEEL") else d
                ),
                (),
                "pure",
            ),
        }
        for label, (change, add, message) in cases.items():
            with self.subTest(label=label):
                tampered = rewrite(wheel, self.tmp / "tampered" / label.replace(" ", "-"), change, add)
                with self.assertRaisesRegex(W.PackagingError, message):
                    W.check_bridge(tampered, self.repo)

    def test_check_bridge_refuses_another_name(self):
        wheel = self.bridge()
        renamed = wheel.with_name("telegram_archive-10.0.1-py3-none-any.whl")
        shutil.copy(wheel, renamed)
        with self.assertRaisesRegex(W.PackagingError, "must be named"):
            W.check_bridge(renamed, self.repo)


class Disjoint(Fixture):
    def test_tg_archive_bridge_and_9x_share_nothing(self):
        wheel, bridge, legacy = self.build(), self.bridge(), W.build_legacy(self.tmp / "legacy")
        claims = W.disjoint([wheel, bridge, legacy])
        self.assertIn("command tg-archive", claims)
        self.assertIn("command telegram-archive", claims)
        self.assertIn("import tg_archive", claims)
        self.assertIn("import telegram_archive", claims)
        self.assertEqual(W.main(["disjoint", str(wheel), str(bridge), str(legacy)]), 0)

    def test_every_target_is_disjoint_from_9x(self):
        legacy = W.build_legacy(self.tmp / "legacy")
        for target in W.TARGETS:
            with self.subTest(target=target):
                W.disjoint([self.build(target, out=target), self.bridge(f"bridge-{target}"), legacy])

    def test_refuses_shared_command_package_or_data(self):
        # Positive controls: each overlap with 9.x must turn the check red.
        wheel, legacy = self.build(), W.build_legacy(self.tmp / "legacy")
        info = f"tg_archive-{VERSION}.dist-info"
        cases = {
            "command": (lambda n, d: COLLIDING_SCRIPT if n == f"{info}/entry_points.txt" else d, (), "command"),
            "command, other case": (
                lambda n, d: (
                    W.ENTRY_POINTS + b"Telegram-Archive = tg_archive._binary:main\n"
                    if n == f"{info}/entry_points.txt"
                    else d
                ),
                (),
                "command telegram-archive",
            ),
            "package": (lambda n, d: d, [("telegram_archive/extra.py", b"")], "import telegram_archive"),
            "script file": (
                lambda n, d: d,
                [(f"tg_archive-{VERSION}.data/scripts/telegram-archive", b"#!/bin/sh\n")],
                "command telegram-archive",
            ),
        }
        for label, (change, add, message) in cases.items():
            with self.subTest(label=label):
                bad = rewrite(wheel, self.tmp / "bad" / label.replace(" ", "-").replace(",", ""), change, add)
                with self.assertRaisesRegex(W.PackagingError, message):
                    W.disjoint([bad, legacy])
                self.assertEqual(W.main(["disjoint", str(bad), str(legacy)]), 1)

    def test_same_distribution_may_replace_itself(self):
        # The bridge replaces 9.x files of its own distribution on upgrade; that is not a collision.
        W.disjoint([self.bridge(), W.build_legacy(self.tmp / "legacy")])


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
        with self.assertRaisesRegex(W.PackagingError, "expected 'telegram-archive 10.0.1'"):
            W.smoke(self.wheel, fake_repo(self.tmp / "newer", "10.0.1"))

    def test_only_the_new_names_are_installed(self):
        self.assertEqual(self.cli.name, "tg-archive")
        self.assertTrue(self.cli.exists())
        self.assertFalse((self.cli.parent / "telegram-archive").exists())
        result = subprocess.run(
            [str(self.python), "-I", "-c", "import telegram_archive"], cwd=self.work, capture_output=True, text=True
        )
        self.assertIn("ModuleNotFoundError", result.stderr)

    def run_backup(self, body, **env):
        log = self.tmp / "backup.log"
        script = "import asyncio, tg_archive as ta\n" + textwrap.dedent(body)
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
                    assert "geiserx.github.io/TG-Archive/" in str(e), e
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


class BridgeRange(unittest.TestCase):
    """The upgrade check runs only for versions the bridge's requirement accepts."""

    def test_the_requirement_and_the_range_agree(self):
        self.assertEqual(W.BRIDGE_REQUIREMENT, "tg-archive>=10.0.0,<11")
        for version in ("10.0.0", "10.0.0rc1", "10.1.0.dev1", "10.12.3"):
            self.assertTrue(W.bridge_covers(version), version)
        for version in ("9.14.2", "11.0.0", "11.0.0rc1", "100.0.0"):
            self.assertFalse(W.bridge_covers(version), version)

    def test_upgrade_outside_10x_is_skipped_and_says_so(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = fake_repo(Path(tmp) / "eleven", "11.0.0")
            out = io.StringIO()
            with mock.patch("sys.stdout", out), mock.patch.object(W, "build_legacy") as legacy:
                # The wheel paths do not exist: a check that went on would fail on them.
                W.upgrade(Path(tmp) / "missing.whl", Path(tmp) / "missing-bridge.whl", repo)
            legacy.assert_not_called()
            self.assertIn("skipped: the telegram-archive bridge requires tg-archive>=10.0.0,<11", out.getvalue())


@unittest.skipUnless(os.name == "posix" and host_target(), "the synthetic program is a POSIX shell script")
class Upgrade(Fixture):
    """Real pip, offline: upgrade from 9.x, side by side with 9.x, bridge removal, fresh install."""

    def test_upgrade_paths_pass(self):
        W.upgrade(self.build(), self.bridge(), self.repo)

    def test_upgrade_paths_pass_for_a_development_version(self):
        repo = fake_repo(self.tmp / "dev", "10.1.0.dev1")
        fake_program(self.program, "10.1.0.dev1")
        wheel = W.build(repo, self.program, host_target(), self.tmp / "dev-dist", unchecked=True)
        W.upgrade(wheel, W.build_bridge(repo, self.tmp / "dev-bridge"), repo)

    def test_a_colliding_wheel_is_caught_by_the_installer_check(self):
        # Positive controls: the same overlaps the static check refuses must
        # break a real install, and the audit must say so.
        wheel = self.build()
        info = f"tg_archive-{VERSION}.dist-info"
        cases = {
            # pip deletes tg-archive's telegram-archive command when it removes the bridge.
            "command": (lambda n, d: COLLIDING_SCRIPT if n == f"{info}/entry_points.txt" else d, (), BROKEN),
            # The bridge overwrites tg-archive's copy of telegram_archive/__init__.py on upgrade.
            "package": (lambda n, d: d, [("telegram_archive/__init__.py", b"# tg-archive's copy\n")], BROKEN),
        }
        for label, (change, add, message) in cases.items():
            with self.subTest(label=label):
                bad = rewrite(wheel, self.tmp / "bad" / label, change, add)
                with self.assertRaisesRegex(W.PackagingError, message):
                    W.upgrade(bad, self.bridge(f"bridge-{label}"), self.repo)

    def test_the_command_line_reports_failure(self):
        bad = rewrite(
            self.build(),
            self.tmp / "bad",
            lambda n, d: COLLIDING_SCRIPT if n.endswith("entry_points.txt") else d,
        )
        argv = ["upgrade", str(bad), str(self.bridge()), "--repo-root", str(self.repo)]
        self.assertEqual(W.main(argv), 1)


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


if __name__ == "__main__":
    unittest.main()
