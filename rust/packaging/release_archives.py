#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Turn the checked wheels into the downloads on the GitHub Release page.

  release_archives.py build vX.Y.Z --out DIR WHEEL...
  release_archives.py smoke ARCHIVE

``build`` writes one archive for each platform and ``checksums.txt``. The programs
are the ones in the wheels, byte for byte; nothing is compiled again. ``smoke``
unpacks an archive and uses it the way a person would.

The program finds the viewer page only from a folder named ``_bin`` beside ``web``,
so the archives keep those two folders.
"""

import argparse
import gzip
import hashlib
import io
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path

import release_notes
import wheel

PLATFORMS = {
    "x86_64-unknown-linux-musl": "linux-amd64.tar.gz",
    "aarch64-unknown-linux-musl": "linux-arm64.tar.gz",
    "x86_64-apple-darwin": "macos-amd64.tar.gz",
    "aarch64-apple-darwin": "macos-arm64.tar.gz",
    "x86_64-pc-windows-msvc": "windows-amd64.zip",
}
README = """\
Archive-TG {version}

Run the program from a terminal:

    {program} --version
    {program} --help

Keep the _bin and web folders together. The viewer page is in web, and the
program looks for it beside _bin. You can start it from any folder.

The backup and the viewer use ffmpeg and ffprobe if they are on your PATH.
{note}
Documentation: https://geiserx.github.io/Archive-TG/
"""
MACOS_NOTE = """
The program is not notarized by Apple. If macOS blocks a copy that you
downloaded with a browser, check it against checksums.txt, then run this in
the unpacked folder:

    xattr -dr com.apple.quarantine .
"""


def contents(path, target, version):
    """Every (path in the archive, bytes, executable) from a wheel that passed ``wheel.check``."""
    exe = wheel.COMMAND + (".exe" if target.endswith("windows-msvc") else "")
    program = f"_bin\\{exe}" if exe.endswith(".exe") else f"./_bin/{exe}"
    note = MACOS_NOTE if target.endswith("apple-darwin") else ""
    files = [("README.txt", README.format(version=version, program=program, note=note).encode(), False)]
    with zipfile.ZipFile(path) as z:
        for name in z.namelist():
            package, _, rest = name.partition("/")
            if rest.startswith("licenses/"):
                files.append((rest.removeprefix("licenses/"), z.read(name), False))
            elif package == wheel.PACKAGE and rest.startswith("_bin/"):
                files.append((f"_bin/{exe}", z.read(name), True))
            elif package == wheel.PACKAGE and rest.startswith(tuple(f"web/{sub}/" for sub in wheel.WEB_SUBDIRS)):
                files.append((rest, z.read(name), False))
    return sorted(files)


def write(path, root, files):
    """Write the archive under one top folder. The same inputs give the same bytes."""
    if path.suffix == ".zip":
        with zipfile.ZipFile(path, "w") as z:
            for name, data, executable in files:
                entry = zipfile.ZipInfo(f"{root}/{name}", wheel.ZIP_DATE)
                entry.create_system = 3
                entry.external_attr = (0o100755 if executable else 0o100644) << 16
                entry.compress_type = zipfile.ZIP_DEFLATED
                z.writestr(entry, data, compresslevel=9)
        return
    with (
        path.open("wb") as raw,
        gzip.GzipFile("", "wb", 9, raw, 0) as packed,
        tarfile.open(fileobj=packed, mode="w", format=tarfile.USTAR_FORMAT) as tar,
    ):
        for name, data, executable in files:
            entry = tarfile.TarInfo(f"{root}/{name}")
            entry.size, entry.mode = len(data), 0o755 if executable else 0o644
            tar.addfile(entry, io.BytesIO(data))


def build(tag, wheels, repo, out, unchecked=False):
    release_notes.check_tag(tag, repo)
    wheel.check_set(wheels, repo, unchecked, all_targets=True)
    version = tag.removeprefix("v")
    out.mkdir(parents=True, exist_ok=True)
    sums = []
    for path in map(Path, wheels):
        match = wheel.WHEEL_FILE.fullmatch(path.name)
        if not match:  # The archive-tg wheel holds no program.
            continue
        target = next(t for t, spec in wheel.TARGETS.items() if spec[0] == match["platform"])
        root = f"{wheel.COMMAND}-{version}-{PLATFORMS[target].partition('.')[0]}"
        archive = out / f"{wheel.COMMAND}-{version}-{PLATFORMS[target]}"
        write(archive, root, contents(path, target, version))
        sums.append(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
    # The format of `sha256sum -c` and `shasum -a 256 -c`.
    (out / "checksums.txt").write_text("".join(sorted(sums, key=lambda line: line[66:])), newline="\n")


def smoke(archive, repo):
    """Unpack the archive, then migrate an archive and open the viewer from another folder."""
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp).resolve()
        if archive.suffix == ".zip":
            with zipfile.ZipFile(archive) as z:
                z.extractall(tmp / "app")
        else:
            with tarfile.open(archive) as tar:
                tar.extractall(tmp / "app", filter="data")
        (program,) = (tmp / "app").glob(f"*/_bin/{wheel.COMMAND}*")
        data = tmp / "work" / "backups"
        data.mkdir(parents=True)
        env = wheel.clean_env()
        expected = f"Archive-TG {wheel.project(repo)['version']}"
        if (got := wheel._run([program, "--version"], data.parent, env).strip()) != expected:
            raise wheel.PackagingError(f"--version printed {got!r}, expected {expected!r}")
        env.update(DB_TYPE="sqlite", BACKUP_PATH=str(data))
        wheel._run([program, "migrate"], data.parent, env)
        wheel._probe_viewer(program, data.parent, env)
    print(f"{archive.name}: ok")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("build")
    p.add_argument("tag")
    p.add_argument("wheels", nargs="+", type=Path)
    p.add_argument("--out", type=Path, required=True)
    p = sub.add_parser("smoke")
    p.add_argument("archive", type=Path)
    args = parser.parse_args(argv)
    try:
        if args.command == "build":
            build(args.tag, args.wheels, wheel.DEFAULT_REPO, args.out)
        else:
            smoke(args.archive, wheel.DEFAULT_REPO)
    except (wheel.PackagingError, ValueError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
