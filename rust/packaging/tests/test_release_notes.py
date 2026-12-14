# SPDX-License-Identifier: GPL-3.0-or-later
import importlib.util
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("release_notes", HERE / "release_notes.py")
release_notes = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release_notes)


class ReleaseNotes(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "docs/operations").mkdir(parents=True)
        (self.root / "pyproject.toml").write_text('[project]\nversion = "10.0.0"\n')
        self.guide = self.root / "docs/operations/upgrading.md"
        self.guide.write_text("## Upgrading to 10.0\n")
        self.entry = (
            "## [10.0.0]\n\n[Upgrade to 10.0](https://github.com/GeiserX/Telegram-Archive/"
            "blob/v10.0.0/docs/operations/upgrading.md#upgrading-to-100)\n\n### Changed\n\nNew feature.\n"
        )
        self.log = self.root / "docs/CHANGELOG.md"
        self.log.write_text("## [Unreleased]\n\nFuture work.\n" + self.entry + "## [9.14.2]\n\nOld release.\n")

    def test_only_one_release_and_correct_link(self):
        for tag in ("v10.0.0", "v10.0.0-rc.1"):
            self.assertEqual(
                release_notes.notes(tag, self.root), self.entry.split("\n\n", 1)[1].replace("v10.0.0", tag)
            )

    def test_refuse_mismatches(self):
        for tag in ("10.0.0", "v10.0.1", "v10.0.0-rc.0", "v10.0.0-rc"):
            with self.assertRaises(ValueError):
                release_notes.notes(tag, self.root)
        for entry in ("", self.entry * 2, self.entry.replace("[Upgrade", "Preface\n[Upgrade")):
            self.log.write_text(entry)
            with self.assertRaises(ValueError):
                release_notes.notes("v10.0.0", self.root)
        self.log.write_text(self.entry)
        self.guide.write_text("## Upgrading to 9.0\n")
        with self.assertRaises(ValueError):
            release_notes.notes("v10.0.0", self.root)
