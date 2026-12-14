#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build, check, smoke-test and release-gate the tg-archive wheels and the telegram-archive bridge.

Standard library only. No network. Run it from anywhere; paths are arguments.

  wheel.py build --binary PATH --target TRIPLE [--repo-root DIR] [--out DIR]
  wheel.py check WHEEL... [--repo-root DIR] [--all-targets]
  wheel.py smoke WHEEL [--repo-root DIR] [--real]
  wheel.py bridge [--repo-root DIR] [--out DIR]
  wheel.py check-bridge WHEEL [--repo-root DIR]
  wheel.py legacy [--out DIR]
  wheel.py disjoint WHEEL...
  wheel.py upgrade WHEEL BRIDGE [--legacy WHEEL] [--repo-root DIR]
  wheel.py gate --tag vX.Y.Z [--bridge] [--repo-root DIR]

TG Archive ships as two distributions that share no installed file:

* ``tg-archive``: the native program, the ``tg_archive`` package and the
  ``tg-archive`` command. One wheel for each platform, built from
  ``[project].version`` in the root ``pyproject.toml``.
* ``telegram-archive`` 10.0.0: the final release of the old name. A pure
  Python wheel that requires ``tg-archive>=10.0.0,<11``. It keeps
  ``import telegram_archive`` and the ``telegram-archive`` command for 10.x.

The ``telegram-archive`` command cannot live in ``tg-archive``: every 9.x
wheel installs the same ``bin/telegram-archive`` file, and pip deletes the
files listed in a package's RECORD when it removes that package, without
checking who wrote them last. ``disjoint`` checks this rule from the wheel
files. ``upgrade`` checks it with a real installer.
"""

import argparse
import base64
import configparser
import contextlib
import csv
import hashlib
import io
import json
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import urllib.request
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
SHIM = HERE / "python" / "tg_archive"
BRIDGE_SHIM = HERE / "python" / "telegram_archive"
DEFAULT_REPO = HERE.parent.parent

NAME = "tg-archive"
DIST = "tg_archive"
# The native program keeps its name; "--version" prints "telegram-archive X.Y.Z".
PROGRAM = "telegram-archive"
ENTRY_POINTS = b"[console_scripts]\ntg-archive = tg_archive._binary:main\n"

BRIDGE_NAME = "telegram-archive"
BRIDGE_DIST = "telegram_archive"
BRIDGE_VERSION = "10.0.0"
# The bridge keeps the old names for 10.x only; tg-archive 11 and later cannot satisfy it.
BRIDGE_MAJOR = 10
BRIDGE_REQUIREMENT = f"tg-archive>={BRIDGE_MAJOR}.0.0,<{BRIDGE_MAJOR + 1}"
BRIDGE_ENTRY_POINTS = b"[console_scripts]\ntelegram-archive = tg_archive._binary:main\n"
BRIDGE_SUMMARY = "Renamed to tg-archive. This final release installs tg-archive and keeps the old names for 10.x."
BRIDGE_CLASSIFIERS = ["Development Status :: 7 - Inactive"]
BRIDGE_FILES = ["__init__.py", "__main__.py", "config.py", "telegram_backup.py", "web/main.py"]
BRIDGE_README = """\
# telegram-archive is now tg-archive

Telegram Archive is now **TG Archive**. Its package on PyPI is now
[`tg-archive`](https://pypi.org/project/tg-archive/).

This is the last `telegram-archive` release. It contains no program. It
installs `tg-archive>=10.0.0,<11` and keeps two old names working through 10.x:

- the `telegram-archive` command, which runs the same program as `tg-archive`;
- `import telegram_archive`, which re-exports `run_backup()` from `tg_archive`.

## What to do

- **New installs:** `pip install tg-archive`. Use the `tg-archive` command and
  `import tg_archive`.
- **Updates:** `pip install --upgrade tg-archive`. Upgrading `telegram-archive`
  alone does not update `tg-archive`.
- **Drop the old names:** `pip uninstall telegram-archive`. This removes only
  the `telegram-archive` command and `import telegram_archive`. `tg-archive`
  stays installed and keeps working.
- **Stay on the Python program:** pin `telegram-archive<10`.

Version 11 removes the old names. Read the upgrade notes before moving from
9.x: https://geiserx.github.io/TG-Archive/operations/upgrading/
"""

LEGACY_VERSION = "9.99.0"
LEGACY_OUTPUT = f"telegram-archive {LEGACY_VERSION} (synthetic 9.x)"

REQUIRES_PYTHON = ">=3.10"
EXTRA_CLASSIFIERS = ["Environment :: Console", "Programming Language :: Rust"]
# A fixed timestamp keeps two builds of the same inputs byte-identical.
ZIP_DATE = (1980, 1, 1, 0, 0, 0)
STABLE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
# Canonical PEP 440 forms the builder accepts; only STABLE may be published.
VERSION = re.compile(r"^(0|[1-9]\d*)(\.(0|[1-9]\d*)){2}((a|b|rc)(0|[1-9]\d*))?(\.dev(0|[1-9]\d*))?$")
FIRST_BINARY_MAJOR = 10

# Rust target -> (wheel platform tag, binary format, machine, newest allowed macOS minimum).
# The musl builds are static, so one wheel serves glibc and musl systems alike.
TARGETS = {
    "x86_64-unknown-linux-musl": (
        "manylinux_2_17_x86_64.manylinux2014_x86_64.musllinux_1_2_x86_64",
        "elf",
        62,
        None,
    ),
    "aarch64-unknown-linux-musl": (
        "manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_2_aarch64",
        "elf",
        183,
        None,
    ),
    "x86_64-apple-darwin": ("macosx_10_12_x86_64", "macho", 0x01000007, (10, 12)),
    "aarch64-apple-darwin": ("macosx_11_0_arm64", "macho", 0x0100000C, (11, 0)),
    "x86_64-pc-windows-msvc": ("win_amd64", "pe", 0x8664, None),
}

SHIM_FILES = ["__init__.py", "__main__.py", "_binary.py", "_retired.py"]
WEB_SUBDIRS = ["templates", "static"]


class PackagingError(Exception):
    pass


# --- version -------------------------------------------------------------


def project(repo):
    path = Path(repo) / "pyproject.toml"
    try:
        with path.open("rb") as f:
            data = tomllib.load(f)["project"]
    except (OSError, KeyError, tomllib.TOMLDecodeError) as e:
        raise PackagingError(f"cannot read [project] from {path}: {e}") from None
    version = data.get("version", "")
    if not VERSION.fullmatch(version):
        raise PackagingError(f"{path}: project.version {version!r} is not a canonical X.Y.Z[aN|bN|rcN][.devN] version")
    # Until the 10.0 switch the root project is still the 9.x Python package
    # under its old name. Its wheels are test builds only: gate() refuses 9.x.
    names = {NAME, BRIDGE_NAME} if int(version.split(".")[0]) < FIRST_BINARY_MAJOR else {NAME}
    if data.get("name") not in names:
        raise PackagingError(f"{path}: project.name is {data.get('name')!r}, expected {NAME!r}")
    return data


def gate(tag, repo, bridge=False):
    """The only route to publishing: a vX.Y.Z tag equal to pyproject, stable, 10 or later.

    With ``bridge``, also require the one version the telegram-archive bridge is published for.
    """
    version = project(repo)["version"]
    if not tag.startswith("v") or tag[1:] != version:
        raise PackagingError(f"tag {tag!r} does not match pyproject.toml version {version!r}")
    match = STABLE.fullmatch(version)
    if not match:
        raise PackagingError(f"{version} is a pre-release or development version; only X.Y.Z is published")
    if int(match.group(1)) < FIRST_BINARY_MAJOR:
        raise PackagingError(f"{version} is below {FIRST_BINARY_MAJOR}.0.0; 9.x stays the pure Python package")
    if bridge and version != BRIDGE_VERSION:
        raise PackagingError(f"the {BRIDGE_NAME} bridge is published once, with {BRIDGE_VERSION}, not {version}")
    return version


# --- binary format -------------------------------------------------------


def _macos_minimum(data):
    """Minimum macOS version from LC_BUILD_VERSION or LC_VERSION_MIN_MACOSX."""
    ncmds, sizeofcmds = struct.unpack_from("<II", data, 16)
    offset, end = 32, 32 + sizeofcmds
    for _ in range(ncmds):
        if offset + 8 > min(end, len(data)):
            break
        cmd, size = struct.unpack_from("<II", data, offset)
        if size < 8:
            break
        if cmd == 0x32:  # LC_BUILD_VERSION: cmd, cmdsize, platform, minos
            encoded = struct.unpack_from("<I", data, offset + 12)[0]
            return encoded >> 16, (encoded >> 8) & 0xFF
        if cmd == 0x24:  # LC_VERSION_MIN_MACOSX: cmd, cmdsize, version
            encoded = struct.unpack_from("<I", data, offset + 8)[0]
            return encoded >> 16, (encoded >> 8) & 0xFF
        offset += size
    return None


def check_binary(data, target):
    """Refuse a program built for another platform, or a Linux one that is not static."""
    _, kind, machine, macos = TARGETS[target]
    try:
        if kind == "elf":
            if data[:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
                raise PackagingError("not a 64-bit little-endian ELF executable")
            if struct.unpack_from("<H", data, 18)[0] != machine:
                raise PackagingError(f"ELF machine is not {machine} for {target}")
            phoff = struct.unpack_from("<Q", data, 32)[0]
            phentsize, phnum = struct.unpack_from("<HH", data, 54)
            for i in range(phnum):
                if struct.unpack_from("<I", data, phoff + i * phentsize)[0] == 3:  # PT_INTERP
                    raise PackagingError(
                        "the Linux program is dynamically linked; build it static with the musl target"
                    )
        elif kind == "macho":
            if data[:4] != b"\xcf\xfa\xed\xfe":
                raise PackagingError("not a thin 64-bit Mach-O executable")
            if struct.unpack_from("<I", data, 4)[0] != machine:
                raise PackagingError(f"Mach-O CPU type is not {machine:#x} for {target}")
            minimum = _macos_minimum(data)
            if minimum is None or minimum > macos:
                raise PackagingError(
                    f"the program needs macOS {minimum}, newer than the wheel tag's {macos}; "
                    f"set MACOSX_DEPLOYMENT_TARGET={macos[0]}.{macos[1]}"
                )
        else:
            if data[:2] != b"MZ":
                raise PackagingError("not a Windows PE executable")
            pe = struct.unpack_from("<I", data, 0x3C)[0]
            if data[pe : pe + 4] != b"PE\0\0" or struct.unpack_from("<H", data, pe + 4)[0] != machine:
                raise PackagingError(f"PE machine is not {machine:#x} for {target}")
    except struct.error:
        raise PackagingError("the program is truncated") from None


# --- writing wheels ------------------------------------------------------


def _hash(data):
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
    return f"sha256={digest}"


def _files_under(root):
    out = []
    for path in sorted(Path(root).rglob("*")):
        rel = path.relative_to(root)
        if any(part.startswith(".") or part == "__pycache__" for part in rel.parts) or path.suffix == ".pyc":
            continue
        if path.is_symlink():
            raise PackagingError(f"{path} is a symbolic link; the wheel ships regular files only")
        if path.is_file():
            out.append((rel.as_posix(), path))
    return out


def metadata(data, *, name, version, summary, readme, requires=(), classifiers=()):
    """Core metadata 2.4 from the root pyproject's shared fields."""
    lines = ["Metadata-Version: 2.4", f"Name: {name}", f"Version: {version}", f"Summary: {summary}"]
    for author in data.get("authors", []):
        if "name" in author and "email" in author:
            lines.append(f"Author-email: {author['name']} <{author['email']}>")
    if data.get("keywords"):
        lines.append(f"Keywords: {','.join(data['keywords'])}")
    lines.append(f"License-Expression: {data['license']}")
    for license_file in data.get("license-files", []):
        lines.append(f"License-File: {license_file}")
    shared = [c for c in data.get("classifiers", []) if not c.startswith("Programming Language :: Python :: 3.")]
    if any(c.startswith("Development Status ::") for c in classifiers):
        shared = [c for c in shared if not c.startswith("Development Status ::")]
    lines += [f"Classifier: {c}" for c in sorted(set(shared + list(classifiers)))]
    lines.append(f"Requires-Python: {REQUIRES_PYTHON}")
    lines += [f"Requires-Dist: {requirement}" for requirement in requires]
    for label, url in data.get("urls", {}).items():
        lines.append(f"Project-URL: {label}, {url}")
    lines.append("Description-Content-Type: text/markdown")
    return ("\n".join(lines) + "\n\n" + readme).encode()


def _wheel_file(tags, purelib):
    lines = ["Wheel-Version: 1.0", "Generator: tg-archive rust/packaging/wheel.py"]
    lines.append(f"Root-Is-Purelib: {'true' if purelib else 'false'}")
    lines += [f"Tag: {tag}" for tag in tags]
    return ("\n".join(lines) + "\n").encode()


def _license_entries(repo, data, info):
    return [(f"{info}/licenses/{n}", (Path(repo) / n).read_bytes(), False) for n in data.get("license-files", [])]


def _write(path, info, files):
    """Write the wheel with RECORD last, deterministically, through a temporary file."""
    names = [name for name, _, _ in files]
    if len(names) != len(set(names)):
        raise PackagingError("duplicate paths in the wheel")
    record = io.StringIO()
    writer = csv.writer(record, lineterminator="\n")
    for name, data, _ in files:
        writer.writerow([name, _hash(data), len(data)])
    writer.writerow([f"{info}/RECORD", "", ""])
    files = [*files, (f"{info}/RECORD", record.getvalue().encode(), False)]
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    with zipfile.ZipFile(tmp, "w") as z:
        for name, data, executable in files:
            entry = zipfile.ZipInfo(name, ZIP_DATE)
            entry.create_system = 3
            entry.external_attr = ((0o100755 if executable else 0o100644) & 0xFFFF) << 16
            entry.compress_type = zipfile.ZIP_DEFLATED
            z.writestr(entry, data, compresslevel=9)
    tmp.replace(path)
    return path


# --- tg-archive wheel ----------------------------------------------------


def wheel_name(version, target):
    return f"{DIST}-{version}-py3-none-{TARGETS[target][0]}.whl"


def _exe(target):
    return f"{PROGRAM}.exe" if TARGETS[target][1] == "pe" else PROGRAM


def entries(repo, binary, target, unchecked=False):
    """Every (path in the wheel, bytes, executable) in wheel order, RECORD excluded."""
    if target not in TARGETS:
        raise PackagingError(f"unknown target {target!r}; known: {', '.join(TARGETS)}")
    data = project(repo)
    version = data["version"]
    program = Path(binary).read_bytes()
    if not unchecked:
        check_binary(program, target)
    # Reject stale binaries before running the installed version check.
    if version.encode() not in program:
        raise PackagingError(f"{binary} does not contain version {version}; rebuild it from this checkout")
    if (SHIM / "_version.py").exists():
        raise PackagingError(f"{SHIM / '_version.py'} must not exist; the build generates it")

    out = [(f"{DIST}/{rel}", (SHIM / rel).read_bytes(), False) for rel in SHIM_FILES]
    out.append((f"{DIST}/_version.py", f'__version__ = "{version}"\n'.encode(), False))
    out.append((f"{DIST}/_bin/{_exe(target)}", program, True))
    web = Path(repo) / "telegram_archive" / "web"
    if not (web / "templates" / "index.html").is_file():
        raise PackagingError(f"{web}/templates/index.html is missing; the viewer cannot start without it")
    for sub in WEB_SUBDIRS:
        for rel, path in _files_under(web / sub):
            out.append((f"{DIST}/web/{sub}/{rel}", path.read_bytes(), False))

    info = f"{DIST}-{version}.dist-info"
    readme = (Path(repo) / data.get("readme", "README.md")).read_text(encoding="utf-8")
    meta = metadata(
        data,
        name=NAME,
        version=version,
        summary=data["description"],
        readme=readme,
        classifiers=EXTRA_CLASSIFIERS,
    )
    tags = [f"py3-none-{tag}" for tag in TARGETS[target][0].split(".")]
    out.append((f"{info}/METADATA", meta, False))
    out.append((f"{info}/WHEEL", _wheel_file(tags, purelib=False), False))
    out.append((f"{info}/entry_points.txt", ENTRY_POINTS, False))
    out += _license_entries(repo, data, info)
    return version, info, out


def build(repo, binary, target, out_dir, unchecked=False):
    version, info, files = entries(repo, binary, target, unchecked)
    return _write(Path(out_dir) / wheel_name(version, target), info, files)


# --- telegram-archive bridge and the synthetic 9.x wheel -----------------


def bridge_name():
    return f"{BRIDGE_DIST}-{BRIDGE_VERSION}-py3-none-any.whl"


def bridge_entries(repo):
    data = project(repo)
    info = f"{BRIDGE_DIST}-{BRIDGE_VERSION}.dist-info"
    out = [(f"{BRIDGE_DIST}/{rel}", (BRIDGE_SHIM / rel).read_bytes(), False) for rel in BRIDGE_FILES]
    meta = metadata(
        data,
        name=BRIDGE_NAME,
        version=BRIDGE_VERSION,
        summary=BRIDGE_SUMMARY,
        readme=BRIDGE_README,
        requires=[BRIDGE_REQUIREMENT],
        classifiers=BRIDGE_CLASSIFIERS,
    )
    out.append((f"{info}/METADATA", meta, False))
    out.append((f"{info}/WHEEL", _wheel_file(["py3-none-any"], purelib=True), False))
    out.append((f"{info}/entry_points.txt", BRIDGE_ENTRY_POINTS, False))
    out += _license_entries(repo, data, info)
    return info, out


def build_bridge(repo, out_dir):
    info, files = bridge_entries(repo)
    return _write(Path(out_dir) / bridge_name(), info, files)


def build_legacy(out_dir):
    """A pure Python telegram-archive 9.x wheel with the 9.x layout: the package, data files and the command."""
    info = f"{BRIDGE_DIST}-{LEGACY_VERSION}.dist-info"
    main = f'def main():\n    print("{LEGACY_OUTPUT}")\n    return 0\n'.encode()
    files = [
        (f"{BRIDGE_DIST}/__init__.py", f'__version__ = "{LEGACY_VERSION}"\n'.encode(), False),
        (f"{BRIDGE_DIST}/__main__.py", main, False),
        (f"{BRIDGE_DIST}/config.py", b"class Config:\n    pass\n", False),
        (f"{BRIDGE_DIST}/telegram_backup.py", b"class TelegramBackup:\n    pass\n", False),
        (f"{BRIDGE_DIST}/alembic.ini", b"[alembic]\n", False),
        (f"{BRIDGE_DIST}/web/__init__.py", b"", False),
        (f"{BRIDGE_DIST}/web/main.py", b"app = None\n", False),
        (f"{BRIDGE_DIST}/web/templates/index.html", b"<html>9.x</html>\n", False),
        (f"{BRIDGE_DIST}/web/static/app.js", b"// 9.x\n", False),
        (
            f"{info}/METADATA",
            f"Metadata-Version: 2.1\nName: {BRIDGE_NAME}\nVersion: {LEGACY_VERSION}\n".encode(),
            False,
        ),
        (f"{info}/WHEEL", _wheel_file(["py3-none-any"], purelib=True), False),
        (
            f"{info}/entry_points.txt",
            b"[console_scripts]\ntelegram-archive = telegram_archive.__main__:main\n",
            False,
        ),
    ]
    return _write(Path(out_dir) / f"{BRIDGE_DIST}-{LEGACY_VERSION}-py3-none-any.whl", info, files)


# --- check ---------------------------------------------------------------

WHEEL_FILE = re.compile(r"^tg_archive-(?P<version>[^-]+)-py3-none-(?P<platform>[^-]+)\.whl$")


def _verify_record(z, label, info):
    """Every entry listed once in RECORD, RECORD last, every hash and size right. Returns the names."""
    names = [i.filename for i in z.infolist()]
    if len(names) != len(set(names)):
        raise PackagingError(f"{label}: duplicate entries")
    if not names or names[-1] != f"{info}/RECORD":
        raise PackagingError(f"{label}: RECORD must be the last entry")
    rows = list(csv.reader(io.StringIO(z.read(f"{info}/RECORD").decode())))
    recorded = {row[0]: row for row in rows}
    if set(recorded) != set(names) or len(rows) != len(names):
        raise PackagingError(f"{label}: RECORD does not list exactly the files in the wheel")
    for name in names:
        if name == f"{info}/RECORD":
            continue
        content = z.read(name)
        if recorded[name][1:] != [_hash(content), str(len(content))]:
            raise PackagingError(f"{label}: {name} does not match its RECORD hash or size")
    return names


def _headers(meta):
    return meta.split("\n\n", 1)[0].splitlines()


def check(path, repo, unchecked=False):
    """Inspect a built tg-archive wheel the way an installer would, plus our own rules. Returns its target."""
    path = Path(path)
    match = WHEEL_FILE.fullmatch(path.name)
    if not match:
        raise PackagingError(f"{path.name}: not a {DIST} py3-none-<platform> wheel name")
    data = project(repo)
    version = data["version"]
    if match["version"] != version:
        raise PackagingError(f"{path.name}: version {match['version']} differs from pyproject.toml {version}")
    target = next((t for t, spec in TARGETS.items() if spec[0] == match["platform"]), None)
    if target is None:
        raise PackagingError(f"{path.name}: platform {match['platform']} is not one we build")
    info = f"{DIST}-{version}.dist-info"
    exe = f"{DIST}/_bin/{_exe(target)}"

    with zipfile.ZipFile(path) as z:
        names = _verify_record(z, path.name, info)
        allowed = {f"{DIST}/{rel}" for rel in SHIM_FILES} | {f"{DIST}/_version.py", exe}
        allowed |= {f"{info}/{n}" for n in ("METADATA", "WHEEL", "entry_points.txt", "RECORD")}
        allowed |= {f"{info}/licenses/{n}" for n in data.get("license-files", [])}
        for sub in WEB_SUBDIRS:
            for rel, source in _files_under(Path(repo) / "telegram_archive" / "web" / sub):
                asset = f"{DIST}/web/{sub}/{rel}"
                allowed.add(asset)
                if asset in names and z.read(asset) != source.read_bytes():
                    raise PackagingError(f"{path.name}: {asset} differs from the release source")
        for name in names:
            if name not in allowed:
                raise PackagingError(f"{path.name}: unexpected file {name}")
        missing = (allowed | {f"{DIST}/web/templates/index.html"}) - set(names)
        if missing:
            raise PackagingError(f"{path.name}: missing {', '.join(sorted(missing))}")

        if z.read(f"{DIST}/_version.py").decode() != f'__version__ = "{version}"\n':
            raise PackagingError(f"{path.name}: _version.py does not say {version}")
        head = _headers(z.read(f"{info}/METADATA").decode())
        if f"Version: {version}" not in head or f"Name: {NAME}" not in head:
            raise PackagingError(f"{path.name}: METADATA name or version is wrong")
        if any(line.startswith("Requires-Dist:") for line in head):
            raise PackagingError(f"{path.name}: the binary wheel must not depend on other packages")
        # Any other command here would share a file with another distribution; see the module docstring.
        if z.read(f"{info}/entry_points.txt") != ENTRY_POINTS:
            raise PackagingError(f"{path.name}: entry points must be exactly the tg-archive command")
        tags = sorted(line for line in z.read(f"{info}/WHEEL").decode().splitlines() if line.startswith("Tag: "))
        if tags != sorted(f"Tag: py3-none-{t}" for t in match["platform"].split(".")):
            raise PackagingError(f"{path.name}: WHEEL tags do not match the file name")
        mode = z.getinfo(exe).external_attr >> 16
        if TARGETS[target][1] != "pe" and mode & 0o111 != 0o111:
            raise PackagingError(f"{path.name}: {exe} is not executable")
        program = z.read(exe)
        if not unchecked:
            check_binary(program, target)
        if version.encode() not in program:
            raise PackagingError(f"{path.name}: {exe} does not contain version {version}")
    return target


def check_bridge(path, repo):
    """The bridge holds only the old import name and command, and requires tg-archive 10.x."""
    path = Path(path)
    if path.name != bridge_name():
        raise PackagingError(f"{path.name}: the bridge wheel must be named {bridge_name()}")
    data = project(repo)
    info = f"{BRIDGE_DIST}-{BRIDGE_VERSION}.dist-info"
    with zipfile.ZipFile(path) as z:
        names = _verify_record(z, path.name, info)
        expected = {f"{BRIDGE_DIST}/{rel}" for rel in BRIDGE_FILES}
        expected |= {f"{info}/{n}" for n in ("METADATA", "WHEEL", "entry_points.txt", "RECORD")}
        expected |= {f"{info}/licenses/{n}" for n in data.get("license-files", [])}
        if set(names) != expected:
            extra, missing = sorted(set(names) - expected), sorted(expected - set(names))
            raise PackagingError(f"{path.name}: unexpected files {extra}, missing files {missing}")
        for rel in BRIDGE_FILES:
            if z.read(f"{BRIDGE_DIST}/{rel}") != (BRIDGE_SHIM / rel).read_bytes():
                raise PackagingError(f"{path.name}: {BRIDGE_DIST}/{rel} differs from the release source")
        head = _headers(z.read(f"{info}/METADATA").decode())
        if f"Name: {BRIDGE_NAME}" not in head or f"Version: {BRIDGE_VERSION}" not in head:
            raise PackagingError(f"{path.name}: METADATA name or version is wrong")
        requires = [line for line in head if line.startswith("Requires-Dist:")]
        if requires != [f"Requires-Dist: {BRIDGE_REQUIREMENT}"]:
            raise PackagingError(f"{path.name}: the bridge must require exactly {BRIDGE_REQUIREMENT}, got {requires}")
        if f"Requires-Python: {REQUIRES_PYTHON}" not in head:
            raise PackagingError(f"{path.name}: Requires-Python must be {REQUIRES_PYTHON}")
        if z.read(f"{info}/entry_points.txt") != BRIDGE_ENTRY_POINTS:
            raise PackagingError(f"{path.name}: entry points must be exactly the telegram-archive command")
        wheel = z.read(f"{info}/WHEEL").decode().splitlines()
        if "Root-Is-Purelib: true" not in wheel or [x for x in wheel if x.startswith("Tag: ")] != ["Tag: py3-none-any"]:
            raise PackagingError(f"{path.name}: the bridge must be a pure py3-none-any wheel")


# --- disjoint ------------------------------------------------------------


def _canonical(name):
    return re.sub(r"[-_.]+", "-", name).lower()


def install_claims(path):
    """(distribution, the names it owns once installed): top-level import names, data paths, commands.

    Names are compared without case, because Windows and default macOS file systems ignore it.
    """
    with zipfile.ZipFile(path) as z:
        names = z.namelist()
        infos = {n.split("/", 1)[0] for n in names if n.split("/", 1)[0].endswith(".dist-info")}
        if len(infos) != 1:
            raise PackagingError(f"{Path(path).name}: expected one .dist-info directory, found {sorted(infos)}")
        info = infos.pop()
        dist = _canonical(info[: -len(".dist-info")].rsplit("-", 1)[0])
        data_dir = info[: -len(".dist-info")] + ".data"
        claims = set()
        for name in names:
            top, _, rest = name.partition("/")
            if top == info or name.endswith("/"):
                continue
            if top == data_dir:
                scheme, _, sub = rest.partition("/")
                if scheme in ("purelib", "platlib"):
                    claims.add(f"import {sub.split('/', 1)[0].removesuffix('.py')}")
                elif scheme == "scripts":
                    claims.add(f"command {sub.removesuffix('.exe')}")
                else:
                    claims.add(f"{scheme} {sub}")
            else:
                claims.add(f"import {top.removesuffix('.py')}")
        if f"{info}/entry_points.txt" in names:
            parser = configparser.RawConfigParser(delimiters=("=",))
            parser.optionxform = str
            parser.read_string(z.read(f"{info}/entry_points.txt").decode())
            for section in ("console_scripts", "gui_scripts"):
                if parser.has_section(section):
                    claims |= {f"command {command}" for command in parser.options(section)}
    return dist, {claim.lower() for claim in claims}


def disjoint(wheels):
    """Refuse two different distributions that would install the same package, data path or command."""
    claimed = {}
    for wheel in wheels:
        dist, claims = install_claims(wheel)
        for claim in sorted(claims):
            owner = claimed.setdefault(claim, (dist, Path(wheel).name))
            if owner[0] != dist:
                raise PackagingError(
                    f"{Path(wheel).name} and {owner[1]} both install {claim}; "
                    f"removing one would delete the other's file"
                )
    return sorted(claimed)


# --- installing ----------------------------------------------------------

API_CHECK = r"""
import inspect, os, sys
import tg_archive as ta
from tg_archive import _binary
version = sys.argv[1]
assert ta.__version__ == version, (ta.__version__, version)
assert "site-packages" in ta.__file__, ta.__file__
assert inspect.iscoroutinefunction(ta.run_backup)
assert os.access(_binary.binary_path(), os.X_OK)
assert (_binary.web_dir() / "templates" / "index.html").is_file()
print("python api: ok")
"""

BRIDGE_CHECK = r"""
import sys
import tg_archive
import telegram_archive as ta
version = sys.argv[1]
assert ta.__version__ == version, (ta.__version__, version)
assert ta.run_backup is tg_archive.run_backup
assert ta.UPGRADE_URL == tg_archive.UPGRADE_URL
for statement in (
    "from telegram_archive import Config",
    "from telegram_archive import TelegramBackup",
    "import telegram_archive.config",
    "import telegram_archive.telegram_backup",
    "import telegram_archive.web.main",
):
    try:
        exec(statement)
    except ImportError as error:
        assert ta.UPGRADE_URL in str(error), (statement, error)
    else:
        sys.exit(f"{statement} must raise ImportError")
print("old import name: ok")
"""

# Runs inside a venv. Every file each listed distribution's RECORD names must
# exist with its recorded hash, so a file another package overwrote or deleted
# shows up. Every file under an owned package directory must be in its owner's
# RECORD, so leftovers of a removed package show up.
AUDIT = r"""
import base64, hashlib, json, sys, sysconfig
from importlib.metadata import PackageNotFoundError, distribution, version
from pathlib import Path
spec = json.loads(sys.argv[1])
problems = []
sites = {Path(sysconfig.get_path(k)).resolve() for k in ("purelib", "platlib")}
scripts = Path(sysconfig.get_path("scripts"))
for name, expected in spec.get("versions", {}).items():
    try:
        got = version(name)
    except PackageNotFoundError:
        got = None
    if got != expected:
        problems.append(f"{name} is {got}, expected {expected}")
for name in spec.get("intact", []):
    try:
        dist = distribution(name)
    except PackageNotFoundError:
        problems.append(f"{name} is not installed")
        continue
    for entry in dist.files or []:
        path = Path(entry.locate())
        if not path.exists():
            problems.append(f"{name}: {entry} is missing")
        elif entry.hash:
            data = hashlib.new(entry.hash.mode, path.read_bytes()).digest()
            if base64.urlsafe_b64encode(data).rstrip(b"=").decode() != entry.hash.value:
                problems.append(f"{name}: {entry} was overwritten")
for package, name in spec.get("owns", {}).items():
    owned = {Path(entry.locate()).resolve() for entry in distribution(name).files or []}
    for site in sites:
        for path in sorted((site / package).rglob("*")) if (site / package).exists() else []:
            if path.is_file() and "__pycache__" not in path.parts and path.resolve() not in owned:
                problems.append(f"{path} is not part of {name}")
for name in spec.get("absent_dists", []):
    try:
        distribution(name)
    except PackageNotFoundError:
        continue
    problems.append(f"{name} is still installed")
for package in spec.get("absent_packages", []):
    for site in sites:
        if (site / package).exists() or (site / f"{package}.py").exists():
            problems.append(f"{site / package} is still there")
for command in spec.get("absent_commands", []):
    for candidate in (scripts / command, scripts / f"{command}.exe"):
        if candidate.exists():
            problems.append(f"{candidate} is still there")
print("\n".join(problems))
sys.exit(1 if problems else 0)
"""

# Variables a developer or CI shell may carry that would change what is tested.
# Any *_FILE setting is read in place of its value, and any *_PATH or *_DIR can
# point the smoke at a real archive, session or media folder.
SCRUB = ("PYTHONPATH", "PYTHONHOME", "VIEWER_WEB_DIR", "BACKUP_PATH", "DATABASE_URL", "DATABASE_PATH")
SCRUB_PREFIXES = ("DB_", "TA_", "VIEWER_", "AUTH_", "API_", "SESSION", "TELEGRAM_", "TG_ACCOUNT_", "PIP_")
SCRUB_PREFIXES += ("DATABASE_", "SQLITE_", "POSTGRES_", "ALEMBIC_", "MEDIA_", "THUMBNAIL_", "HEARTBEAT")
SCRUB_SUFFIXES = ("_FILE", "_PATH", "_DIR")


def clean_env(**extra):
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in SCRUB and not k.upper().startswith(SCRUB_PREFIXES) and not k.upper().endswith(SCRUB_SUFFIXES)
    }
    # No pip.conf or index setting from the machine reaches the installs under test.
    env["PIP_CONFIG_FILE"] = os.devnull
    env.update(extra)
    return env


def venv_paths(venv, command=NAME):
    bindir = Path(venv) / ("Scripts" if os.name == "nt" else "bin")
    suffix = ".exe" if os.name == "nt" else ""
    return bindir / f"python{suffix}", bindir / f"{command}{suffix}"


def make_venv(venv):
    _run([sys.executable, "-m", "venv", venv], Path(venv).parent, clean_env())
    return venv_paths(venv)[0]


def pip(python, command, *args, env=None):
    """Run pip offline: no index, no cache, no configuration file."""
    extra = ["--no-index", "--no-cache-dir"] if command in ("install", "download") else []
    if command == "uninstall":
        extra = ["--yes"]
    args = [python, "-m", "pip", command, "--disable-pip-version-check", "--quiet", *extra, *args]
    _run(args, Path(python).parent.parent, env or clean_env(), timeout=300)


def install(wheel, venv):
    python = make_venv(venv)
    pip(python, "install", "--no-deps", Path(wheel).resolve())
    return venv_paths(venv)


def _run(args, cwd, env, expect=0, timeout=120):
    result = subprocess.run([str(a) for a in args], cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    if result.returncode != expect:
        raise PackagingError(
            f"{' '.join(map(str, args))} exited {result.returncode}, expected {expect}\n"
            f"stdout: {result.stdout}\nstderr: {result.stderr}"
        )
    return result.stdout


def audit(python, work, env, label, **spec):
    result = subprocess.run(
        [str(python), "-I", "-c", AUDIT, json.dumps(spec)], cwd=work, env=env, capture_output=True, text=True
    )
    if result.returncode != 0:
        raise PackagingError(f"{label}:\n{result.stdout}{result.stderr}")


def _expect_version(args, work, env, expected):
    got = _run(args, work, env).strip()
    if got != expected:
        raise PackagingError(f"{' '.join(map(str, args))} printed {got!r}, expected {expected!r}")


def _ps():
    """Every process on this POSIX host as (pid, pgid, state, command) tuples."""
    command = ["ps", "-A", "-ww", "-o", "pid=", "-o", "pgid=", "-o", "stat=", "-o", "args="]
    listing = subprocess.run(command, capture_output=True, text=True, check=True).stdout
    rows = []
    for line in listing.splitlines():
        fields = line.split(None, 3)
        if len(fields) >= 3 and fields[0].isdigit() and fields[1].isdigit():
            rows.append((int(fields[0]), int(fields[1]), fields[2], fields[3] if len(fields) > 3 else ""))
    if not any(pid == os.getpid() for pid, *_ in rows):
        raise PackagingError("ps did not list this process, so it cannot prove which processes are left")
    return rows


class _WindowsJob:
    """A job object whose processes die when it is terminated or closed."""

    def __init__(self, pid):
        import ctypes
        from ctypes import wintypes

        class Basic(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_int64),
                ("PerJobUserTimeLimit", ctypes.c_int64),
                ("LimitFlags", wintypes.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD),
            ]

        class Extended(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", Basic),
                ("IoInfo", ctypes.c_uint64 * 6),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        class ProcessIds(ctypes.Structure):
            _fields_ = [
                ("NumberOfAssignedProcesses", wintypes.DWORD),
                ("NumberOfProcessIdsInList", wintypes.DWORD),
                ("ProcessIdList", ctypes.c_size_t * 1024),
            ]

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        ntdll = ctypes.WinDLL("ntdll")
        kernel32.CreateJobObjectW.restype = wintypes.HANDLE
        kernel32.CreateJobObjectW.argtypes = (ctypes.c_void_p, wintypes.LPCWSTR)
        kernel32.OpenProcess.restype = wintypes.HANDLE
        kernel32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        kernel32.SetInformationJobObject.argtypes = (wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD)
        kernel32.AssignProcessToJobObject.argtypes = (wintypes.HANDLE, wintypes.HANDLE)
        kernel32.TerminateJobObject.argtypes = (wintypes.HANDLE, wintypes.UINT)
        kernel32.QueryInformationJobObject.argtypes = (
            wintypes.HANDLE,
            ctypes.c_int,
            ctypes.c_void_p,
            wintypes.DWORD,
            ctypes.c_void_p,
        )
        kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
        for call in ("SetInformationJobObject", "AssignProcessToJobObject", "TerminateJobObject"):
            getattr(kernel32, call).restype = wintypes.BOOL
        kernel32.QueryInformationJobObject.restype = wintypes.BOOL
        kernel32.CloseHandle.restype = wintypes.BOOL
        ntdll.NtResumeProcess.argtypes = (wintypes.HANDLE,)
        ntdll.NtResumeProcess.restype = ctypes.c_long
        self._ctypes, self._kernel32, self._ids = ctypes, kernel32, ProcessIds
        self.handle = kernel32.CreateJobObjectW(None, None)
        self._check(self.handle, "CreateJobObject")
        limits = Extended()
        limits.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        ok = kernel32.SetInformationJobObject(self.handle, 9, ctypes.byref(limits), ctypes.sizeof(limits))
        self._check(ok, "SetInformationJobObject")
        # PROCESS_TERMINATE | PROCESS_SET_QUOTA | PROCESS_SUSPEND_RESUME
        process = kernel32.OpenProcess(0x0001 | 0x0100 | 0x0800, False, pid)
        self._check(process, "OpenProcess")
        try:
            self._check(kernel32.AssignProcessToJobObject(self.handle, process), "AssignProcessToJobObject")
            status = ntdll.NtResumeProcess(process)
            if status != 0:
                raise PackagingError(f"NtResumeProcess failed with NTSTATUS {status & 0xFFFFFFFF:#010x}")
        finally:
            kernel32.CloseHandle(process)

    def _check(self, ok, call):
        if not ok:
            raise PackagingError(f"{call} failed: {self._ctypes.WinError(self._ctypes.get_last_error())}")

    def _open_handle(self):
        if self.handle is None:
            raise PackagingError("the job object is already closed")
        return self.handle

    def members(self):
        handle = self._open_handle()
        ids = self._ids()
        ok = self._kernel32.QueryInformationJobObject(
            handle, 3, self._ctypes.byref(ids), self._ctypes.sizeof(ids), None
        )
        self._check(ok, "QueryInformationJobObject")
        return [f"pid {pid}" for pid in ids.ProcessIdList[: ids.NumberOfProcessIdsInList]]

    def terminate(self):
        self._check(self._kernel32.TerminateJobObject(self._open_handle(), 1), "TerminateJobObject")

    def close(self):
        """Close the job once; closing it again does nothing."""
        handle, self.handle = self.handle, None
        if handle is not None:
            self._check(self._kernel32.CloseHandle(handle), "CloseHandle")


def _wait_until_empty(survivors, seconds):
    """Poll ``survivors()`` until it is empty or ``seconds`` pass; return what is left."""
    deadline = time.monotonic() + seconds
    while (left := survivors()) and time.monotonic() < deadline:
        time.sleep(0.2)
    return left


class ProcessTree:
    """Run a program so that it and every process it starts can be stopped and proven gone.

    On Windows the tg-archive console script is a launcher that starts Python, which
    starts the program, so stopping the launcher alone leaves the program running with
    its executable locked. The launcher starts suspended and joins a job object before
    it runs, so no descendant can escape the job. On POSIX the program gets its own
    session, and its process group is the tree.
    """

    def __init__(self, args, job=None, **kwargs):
        """``job(pid)`` attaches a job to the started process. On Windows the default is a
        job object, joined while the launcher is still suspended."""
        self._job, self._closed = None, False
        if job is None and os.name == "nt":
            job = _WindowsJob
            kwargs["creationflags"] = kwargs.get("creationflags", 0) | 0x00000004  # CREATE_SUSPENDED
        elif os.name != "nt":
            kwargs["start_new_session"] = True
        self.process = subprocess.Popen(args, **kwargs)
        if job is not None:
            try:
                self._job = job(self.process.pid)
            except BaseException:
                self.process.kill()
                self.process.wait()
                raise

    def survivors(self):
        """Processes of this tree that are still running."""
        if self._job is not None:
            return self._job.members()
        group = self.process.pid
        return [f"{pid} {command}" for pid, pgid, state, command in _ps() if pgid == group and "Z" not in state]

    def stop(self, timeout=30, grace=5):
        """Stop every process of the tree and wait until none is left; raise if one survives.

        POSIX gets SIGTERM, then SIGKILL for whatever is still in the group after
        ``grace`` seconds, even when the launcher itself has already exited.
        """
        if self._job is not None:
            self._job.terminate()
        else:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(self.process.pid, signal.SIGTERM)
            with contextlib.suppress(subprocess.TimeoutExpired):
                self.process.wait(grace)
            if _wait_until_empty(self.survivors, grace):
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(self.process.pid, signal.SIGKILL)
        try:
            self.process.wait(timeout)
        except subprocess.TimeoutExpired as error:
            raise PackagingError(f"pid {self.process.pid} did not exit after it was stopped") from error
        if left := _wait_until_empty(self.survivors, timeout):
            raise PackagingError("processes of the stopped program are still running:\n" + "\n".join(left))

    def close(self):
        """Release the job object after every check that reads it; a second call does nothing."""
        if self._job is not None and not self._closed:
            self._closed = True
            self._job.close()


def running_from(root):
    """Running processes whose program or command line lies under ``root``, one line each."""
    roots = {os.path.normcase(str(Path(root))), os.path.normcase(str(Path(root).resolve()))}
    if os.name == "nt":
        script = (
            "$ErrorActionPreference = 'Stop'; Get-CimInstance Win32_Process | ForEach-Object "
            '{ "$($_.ProcessId) $($_.ExecutablePath) $($_.CommandLine)" }'
        )
        command = ["powershell", "-NoProfile", "-NonInteractive", "-Command", script]
        listing = subprocess.run(command, capture_output=True, text=True, check=True).stdout.splitlines()
        if not any(line.split(" ", 1)[0] == str(os.getpid()) for line in listing):
            raise PackagingError("Win32_Process did not list this process, so it cannot prove which are left")
    else:
        listing = [f"{pid} {command}" for pid, _, state, command in _ps() if "Z" not in state]
    return [line.strip() for line in listing if any(r in os.path.normcase(line) for r in roots)]


def assert_none_running(root, grace=10):
    """Fail if a process started from ``root`` outlived its test, after ``grace`` seconds to exit."""
    if left := _wait_until_empty(lambda: running_from(root), grace):
        raise PackagingError(f"processes from {root} are still running:\n" + "\n".join(left))


def _probe_viewer(cli, work, env):
    """Start the installed viewer on a free port and fetch the page and the health check."""
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    env = dict(env, ALLOW_ANONYMOUS_VIEWER="true", VIEWER_HOST="127.0.0.1", VIEWER_PORT=str(port))
    viewer = ProcessTree(
        [str(cli), "viewer"], cwd=work, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True
    )
    found, lines = threading.Event(), []

    def read():
        for line in viewer.process.stderr:
            lines.append(line)
            if f"Viewer listening on 127.0.0.1:{port}" in line:
                found.set()
        found.set()  # EOF can mean startup failed before binding.

    threading.Thread(target=read, daemon=True).start()
    try:
        if not found.wait(60) or not any(f"Viewer listening on 127.0.0.1:{port}" in line for line in lines):
            raise PackagingError("the viewer did not report its address:\n" + "".join(lines))
        base = f"http://127.0.0.1:{port}"
        with urllib.request.urlopen(f"{base}/api/health", timeout=10) as response:
            if response.status != 200 or json.load(response).get("status") != "ok":
                raise PackagingError("viewer /api/health is not ok")
        with urllib.request.urlopen(f"{base}/", timeout=10) as response:
            if response.status != 200 or "<html" not in response.read().decode("utf-8", "replace").lower():
                raise PackagingError("viewer / did not serve the packaged page")
    finally:
        # Runs when a probe fails too: a leftover viewer must fail the smoke, not the cleanup.
        try:
            viewer.stop()
        finally:
            try:
                assert_none_running(Path(cli).parent.parent)
            finally:
                viewer.close()
    print("viewer from packaged files: ok")


def smoke(wheel, repo, real=False):
    """Install the tg-archive wheel in a fresh venv, offline, and use it from an empty directory."""
    version = project(repo)["version"]
    with tempfile.TemporaryDirectory() as tmp:
        python, cli = install(wheel, Path(tmp) / "venv")
        work = Path(tmp) / "work"
        work.mkdir()
        env = clean_env()
        expected = f"{PROGRAM} {version}"
        for args in ([cli, "--version"], [python, "-I", "-m", DIST, "--version"]):
            _expect_version(args, work, env, expected)
        print(f"version {version}: ok")
        _run([cli, "--help"], work, env)
        if f"{PROGRAM} viewer" not in _run([cli, "viewer", "--help"], work, env):
            raise PackagingError(f"{NAME} viewer --help did not print the viewer usage")
        print("command line: ok")
        _run([python, "-I", "-c", API_CHECK, version], work, env)
        print("python api: ok")
        audit(python, work, env, "installed files", intact=[NAME], owns={DIST: NAME})
        if real:
            data = work / "data" / "backups"
            data.mkdir(parents=True)
            archive = dict(env, DB_TYPE="sqlite", BACKUP_PATH=str(data))
            _run([cli, "migrate"], work, archive)
            if not (data / "telegram_backup.db").is_file():
                raise PackagingError(f"{NAME} migrate did not create telegram_backup.db")
            print("migrate: ok")
            _probe_viewer(cli, work, archive)


def bridge_covers(version):
    """True when the bridge's requirement accepts this tg-archive version (any 10.x, pre-releases too)."""
    return int(version.split(".", 1)[0]) == BRIDGE_MAJOR


def upgrade(wheel, bridge, repo, legacy=None):
    """Install like a pip user would, offline, in four fresh venvs, and prove no package broke another.

    1. telegram-archive 9.x, then ``pip install --upgrade telegram-archive``.
    2. Then ``pip uninstall telegram-archive``: tg-archive keeps working.
    3. telegram-archive 9.x and tg-archive side by side, then 9.x removed.
    4. A fresh ``pip install telegram-archive``.

    ``legacy`` is a real 9.x wheel; without it a synthetic one with the 9.x layout is built.
    It is installed with ``--no-deps`` and only its files are checked, never its program.
    ``--pre`` lets a development version of tg-archive satisfy the bridge's requirement.
    Outside 10.x no tg-archive satisfies the bridge, so the check says it is skipped and stops.
    """
    version = project(repo)["version"]
    if not bridge_covers(version):
        print(f"skipped: the {BRIDGE_NAME} bridge requires {BRIDGE_REQUIREMENT}; this build is {NAME} {version}")
        return
    expected = f"{PROGRAM} {version}"
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        links = tmp / "links"
        links.mkdir()
        for path in (wheel, bridge):
            shutil.copy(path, links)
        synthetic = legacy is None
        legacy = build_legacy(tmp / "legacy") if synthetic else Path(legacy).resolve()
        work = tmp / "work"
        work.mkdir()
        env = clean_env()
        both = {NAME: version, BRIDGE_NAME: BRIDGE_VERSION}
        owners = {DIST: NAME, BRIDGE_DIST: BRIDGE_NAME}

        def commands_work(python, *commands):
            for command in commands:
                _expect_version([venv_paths(python.parent.parent, command)[1], "--version"], work, env, expected)
            _run([python, "-I", "-c", API_CHECK, version], work, env)

        # 1. Upgrade from 9.x by the old name.
        python = make_venv(tmp / "upgrade")
        pip(python, "install", "--no-deps", legacy)
        audit(python, work, env, "9.x before the upgrade", intact=[BRIDGE_NAME])
        pip(python, "install", "--pre", "--find-links", links, "--upgrade", BRIDGE_NAME)
        audit(python, work, env, "after the upgrade from 9.x", versions=both, intact=list(both), owns=owners)
        pip(python, "check")
        commands_work(python, NAME, BRIDGE_NAME)
        for package in (DIST, BRIDGE_DIST):
            _expect_version([python, "-I", "-m", package, "--version"], work, env, expected)
        _run([python, "-I", "-c", BRIDGE_CHECK, version], work, env)
        print("upgrade from 9.x: ok")

        # 2. Remove the bridge; tg-archive stays whole.
        pip(python, "uninstall", BRIDGE_NAME)
        audit(
            python,
            work,
            env,
            "after removing the bridge",
            versions={NAME: version},
            intact=[NAME],
            owns={DIST: NAME},
            absent_dists=[BRIDGE_NAME],
            absent_packages=[BRIDGE_DIST],
            absent_commands=[BRIDGE_NAME],
        )
        pip(python, "check")
        commands_work(python, NAME)
        print("uninstall the bridge: ok")

        # 3. 9.x and tg-archive side by side, then 9.x removed.
        python = make_venv(tmp / "side-by-side")
        pip(python, "install", "--no-deps", legacy)
        pip(python, "install", "--no-deps", links / Path(wheel).name)
        audit(python, work, env, "9.x beside tg-archive", intact=[BRIDGE_NAME, NAME], owns={DIST: NAME})
        commands_work(python, NAME)
        if synthetic:
            _expect_version([venv_paths(tmp / "side-by-side", BRIDGE_NAME)[1]], work, env, LEGACY_OUTPUT)
        pip(python, "uninstall", BRIDGE_NAME)
        audit(
            python,
            work,
            env,
            "after removing 9.x from beside tg-archive",
            intact=[NAME],
            owns={DIST: NAME},
            absent_dists=[BRIDGE_NAME],
            absent_packages=[BRIDGE_DIST],
            absent_commands=[BRIDGE_NAME],
        )
        commands_work(python, NAME)
        print("9.x beside tg-archive: ok")

        # 4. A fresh install by the old name brings both.
        python = make_venv(tmp / "fresh")
        pip(python, "install", "--pre", "--find-links", links, BRIDGE_NAME)
        audit(python, work, env, "fresh install by the old name", versions=both, intact=list(both), owns=owners)
        pip(python, "check")
        commands_work(python, NAME, BRIDGE_NAME)
        print("fresh install by the old name: ok")


# --- command line --------------------------------------------------------


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    commands = ("build", "check", "smoke", "bridge", "check-bridge", "legacy", "disjoint", "upgrade", "gate")
    for name in commands:
        p = sub.add_parser(name)
        if name not in ("legacy", "disjoint"):
            p.add_argument("--repo-root", type=Path, default=DEFAULT_REPO)
        if name == "build":
            p.add_argument("--binary", type=Path, required=True)
            p.add_argument("--target", required=True, choices=sorted(TARGETS))
        if name in ("build", "bridge", "legacy"):
            p.add_argument("--out", type=Path, default=Path("dist"))
        if name == "check":
            p.add_argument("wheels", nargs="+", type=Path)
            p.add_argument("--all-targets", action="store_true", help="require exactly one wheel per target")
        if name in ("smoke", "check-bridge"):
            p.add_argument("wheel", type=Path)
        if name == "smoke":
            p.add_argument("--real", action="store_true", help="also migrate a SQLite archive and start the viewer")
        if name == "disjoint":
            p.add_argument("wheels", nargs="+", type=Path)
        if name == "upgrade":
            p.add_argument("wheel", type=Path, help="the tg-archive wheel for this platform")
            p.add_argument("bridge", type=Path, help="the telegram-archive bridge wheel")
            p.add_argument("--legacy", type=Path, help="a real telegram-archive 9.x wheel (default: synthetic)")
        if name == "gate":
            p.add_argument("--tag", required=True)
            p.add_argument("--bridge", action="store_true", help=f"also require version {BRIDGE_VERSION}")
        if name in ("build", "check"):
            # Tests only: lets a synthetic shell-script program stand in for the real one.
            p.add_argument("--unchecked-binary", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    try:
        if args.command == "build":
            print(build(args.repo_root, args.binary, args.target, args.out, args.unchecked_binary))
        elif args.command == "check":
            targets = [check(w, args.repo_root, args.unchecked_binary) for w in args.wheels]
            if args.all_targets and sorted(targets) != sorted(TARGETS):
                raise PackagingError(f"expected one wheel for each of {sorted(TARGETS)}, got {sorted(targets)}")
            for wheel, target in zip(args.wheels, targets, strict=True):
                print(f"{wheel.name}: ok ({target})")
        elif args.command == "smoke":
            smoke(args.wheel, args.repo_root, args.real)
        elif args.command == "bridge":
            print(build_bridge(args.repo_root, args.out))
        elif args.command == "check-bridge":
            check_bridge(args.wheel, args.repo_root)
            print(f"{args.wheel.name}: ok")
        elif args.command == "legacy":
            print(build_legacy(args.out))
        elif args.command == "disjoint":
            disjoint(args.wheels)
            print(f"{len(args.wheels)} wheels: no shared package, data path or command")
        elif args.command == "upgrade":
            upgrade(args.wheel, args.bridge, args.repo_root, args.legacy)
        else:
            print(gate(args.tag, args.repo_root, args.bridge))
    except PackagingError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
