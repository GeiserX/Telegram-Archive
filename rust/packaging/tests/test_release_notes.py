# SPDX-License-Identifier: GPL-3.0-or-later
import importlib.util
import shutil
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
spec = importlib.util.spec_from_file_location("release_notes", HERE / "release_notes.py")
release_notes = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release_notes)


class ReleaseWorkflow(unittest.TestCase):
    def test_both_pypi_uploads_can_resume_and_the_real_package_goes_first(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        steps = workflow.split("\n      - ")
        uploads = [step for step in steps if "uses: pypa/gh-action-pypi-publish@" in step]
        self.assertEqual(len(uploads), 2)
        for step, project in zip(uploads, ("telegram-archive", "archive-tg"), strict=True):
            with self.subTest(project=project):
                self.assertIn(f"          packages-dir: dist/{project}", step.splitlines())
                self.assertIn("          skip-existing: true", step.splitlines())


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
            "## [10.0.0]\n\n[Upgrade to 10.0](https://github.com/GeiserX/Archive-TG/"
            "blob/v10.0.0/docs/operations/upgrading.md#upgrading-to-100)\n\n### Changed\n\nNew feature.\n"
        )
        self.log = self.root / "docs/CHANGELOG.md"
        self.log.write_text("## [Unreleased]\n\nFuture work.\n" + self.entry + "## [9.14.2]\n\nOld release.\n")

    def test_only_one_release_and_correct_link(self):
        for tag in ("v10.0.0", "v10.0.0-rc.1"):
            self.assertEqual(
                release_notes.notes(tag, self.root), self.entry.split("\n\n", 1)[1].replace("v10.0.0", tag)
            )

    def test_committed_upgrade_link_is_pinned_to_the_release_tag(self):
        docs = ROOT / "docs"
        shutil.copyfile(docs / "CHANGELOG.md", self.log)
        shutil.copyfile(docs / "operations/upgrading.md", self.guide)
        for tag in ("v10.0.0", "v10.0.0-rc.1"):
            self.assertEqual(
                release_notes.notes(tag, self.root).splitlines()[0],
                f"[Upgrade to 10.0](https://github.com/GeiserX/Archive-TG/blob/{tag}/"
                "docs/operations/upgrading.md#upgrading-to-100)",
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
