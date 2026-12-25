# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline tests for rust/packaging/release_archives.py with synthetic wheels."""

import hashlib
import sys
import tarfile
import unittest
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import release_archives as A  # noqa: E402
import test_wheel  # noqa: E402

NAMES = ["linux-amd64.tar.gz", "linux-arm64.tar.gz", "macos-amd64.tar.gz", "macos-arm64.tar.gz", "windows-amd64.zip"]


class ReleaseArchives(test_wheel.Fixture):
    def setUp(self):
        super().setUp()
        self.wheels = [
            A.wheel.build(self.repo, self.program, target, self.tmp / "dist", unchecked=True)
            for target in A.wheel.TARGETS
        ]
        self.wheels.append(A.wheel.build_wrapper(self.repo, self.tmp / "dist"))

    def build(self, out="out", tag="v10.0.0", wheels=None):
        out = self.tmp / out
        A.build(tag, wheels or self.wheels, self.repo, out, unchecked=True)
        return out

    def test_one_archive_for_each_platform_and_matching_checksums(self):
        out = self.build()
        archives = [f"archive-tg-10.0.0-{name}" for name in NAMES]
        self.assertEqual(sorted(p.name for p in out.iterdir()), [*archives, "checksums.txt"])
        self.assertEqual(
            (out / "checksums.txt").read_bytes().decode(),
            "".join(f"{hashlib.sha256((out / n).read_bytes()).hexdigest()}  {n}\n" for n in archives),
        )

    def test_the_archives_hold_the_program_beside_its_web_files(self):
        out = self.build()
        for name in NAMES:
            with self.subTest(name=name):
                root = f"archive-tg-10.0.0-{name.partition('.')[0]}/"
                exe = f"{root}_bin/archive-tg" + (".exe" if name.endswith(".zip") else "")
                path = out / f"archive-tg-10.0.0-{name}"
                if name.endswith(".zip"):
                    with zipfile.ZipFile(path) as z:
                        files = {n: z.read(n) for n in z.namelist()}
                        modes = {i.filename: i.external_attr >> 16 for i in z.infolist()}
                    self.assertEqual({n: m for n, m in modes.items() if m != 0o100644}, {exe: 0o100755})
                else:
                    with tarfile.open(path) as tar:
                        files = {m.name: tar.extractfile(m).read() for m in tar}
                        self.assertEqual({m.name: m.mode for m in tar if m.mode != 0o644}, {exe: 0o755})
                self.assertEqual(
                    sorted(files),
                    sorted(
                        [exe]
                        + [root + n for n in ("LICENSE", "README.txt", "web/templates/index.html")]
                        + [root + n for n in ("web/static/app.js", "web/static/i18n/en.json")]
                    ),
                )
                self.assertEqual(files[exe], self.program.read_bytes())
                readme = files[root + "README.txt"].decode()
                self.assertEqual("xattr" in readme, name.startswith("macos"))
                self.assertIn("_bin\\archive-tg.exe" if name.endswith(".zip") else "./_bin/archive-tg", readme)

    def test_the_same_wheels_give_the_same_bytes(self):
        first, second = self.build("one"), self.build("two")
        for path in first.iterdir():
            self.assertEqual(path.read_bytes(), (second / path.name).read_bytes(), path.name)

    def test_a_release_candidate_has_its_own_names(self):
        self.assertTrue((self.build(tag="v10.0.0-rc.1") / "archive-tg-10.0.0-rc.1-linux-amd64.tar.gz").is_file())

    def test_refuse_a_tag_of_another_version(self):
        for tag in ("v9.9.9", "10.0.0", "v10.0.0/../../escaped", "v10.0.0-rc.1/x"):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                self.build(tag=tag)
        self.assertFalse((self.tmp / "out").exists())

    def test_refuse_an_incomplete_set(self):
        for missing in (0, -1):
            wheels = list(self.wheels)
            del wheels[missing]
            with self.subTest(missing=missing), self.assertRaises(A.wheel.PackagingError):
                self.build(f"out{missing}", wheels=wheels)
            self.assertFalse((self.tmp / f"out{missing}").exists())


if __name__ == "__main__":
    unittest.main()
