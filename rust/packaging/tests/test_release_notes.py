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
        shutil.copyfile(ROOT / "zensical.toml", self.root / "zensical.toml")
        self.entry = (
            "## [10.0.0]\n\n[Upgrade to 10.0](operations/upgrading.md#upgrading-to-100)\n\n"
            "### Changed\n\nNew feature.\n"
        )
        self.log = self.root / "docs/CHANGELOG.md"
        self.log.write_text("## [Unreleased]\n\nFuture work.\n" + self.entry + "## [9.14.2]\n\nOld release.\n")

    def test_only_one_release_and_correct_link(self):
        for tag in ("v10.0.0", "v10.0.0-rc.1"):
            self.assertEqual(
                release_notes.notes(tag, self.root),
                "[Upgrade to 10.0](https://geiserx.github.io/Archive-TG/operations/upgrading/#upgrading-to-100)\n\n"
                "### Changed\n\nNew feature.\n",
            )

    def test_every_link_is_absolute(self):
        for link, url in {
            # Site pages, because "#unraid-100" is an anchor only there.
            "operations/upgrading.md#unraid-100": "https://geiserx.github.io/Archive-TG/operations/upgrading/#unraid-100",
            "viewer/themes.md": "https://geiserx.github.io/Archive-TG/viewer/themes/",
            "roadmap/index.md": "https://geiserx.github.io/Archive-TG/roadmap/",
            "index.md": "https://geiserx.github.io/Archive-TG/",
            # Files that the site does not publish.
            "VIEWER-THEMES.md": "https://github.com/GeiserX/Archive-TG/blob/v10.0.1/docs/VIEWER-THEMES.md",
            "../docker-compose.yml": "https://github.com/GeiserX/Archive-TG/blob/v10.0.1/docker-compose.yml",
            "<operations/upgrading.md#x>": "https://geiserx.github.io/Archive-TG/operations/upgrading/#x",
            "operations/upgrading.md?x=1#y": "https://geiserx.github.io/Archive-TG/operations/upgrading/?x=1#y",
            "<https://example.org>": "<https://example.org>",
            "#9162": "https://github.com/GeiserX/Archive-TG/blob/v10.0.1/docs/CHANGELOG.md#9162",
            "https://example.org/a.md": "https://example.org/a.md",
            "mailto:a@example.org": "mailto:a@example.org",
            "HTTPS://example.org": "HTTPS://example.org",
        }.items():
            with self.subTest(link=link):
                self.assertEqual(
                    release_notes.absolute_links(f"One [a]({link}), two [b]({link}).", "v10.0.1", ROOT),
                    f"One [a]({url}), two [b]({url}).",
                )

    def test_a_reference_link_is_absolute(self):
        self.assertEqual(
            release_notes.absolute_links("See [it][up].\n\n[up]: operations/upgrading.md#x\n", "v10.0.1", ROOT),
            "See [it][up].\n\n[up]: https://geiserx.github.io/Archive-TG/operations/upgrading/#x\n",
        )

    def test_code_stays_as_it_is(self):
        for code in (
            "`handlers[0](event)`",
            "``a ` [b](c.md)``",
            "```sh\n[a](b.md)\n```",
            "~~~\n[a]: b.md\n~~~",
            "```a```",
        ):
            with self.subTest(code=code):
                url = "https://geiserx.github.io/Archive-TG/viewer/themes/"
                self.assertEqual(
                    release_notes.absolute_links(f"{code}\n[a](viewer/themes.md)", "v10.0.1", ROOT),
                    f"{code}\n[a]({url})",
                )
        # A lone backtick does not hide the links of the next paragraph or list item.
        for gap in ("\n\n", "\n- "):
            with self.subTest(gap=gap), self.assertRaises(ValueError):
                release_notes.absolute_links(f"- A ` here.{gap}[a](no.md) and ` there.", "v10.0.1", ROOT)
        # Triple backticks inside a line do not open a block.
        with self.assertRaises(ValueError):
            release_notes.absolute_links("```a```\n[a](no.md)\n```sh\nb\n```", "v10.0.1", ROOT)

    def test_a_space_before_the_address_does_not_hide_a_link(self):
        for text in ("[a]( no.md)", "[a](\nno.md)", "[a]:\n  no.md"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                release_notes.absolute_links(text, "v10.0.1", ROOT)

    def test_only_a_page_named_index_loses_its_name(self):
        (self.root / "zensical.toml").write_text('[project]\nnav = [{ A = ["search-index.md"] }]\n')
        (self.root / "docs/search-index.md").write_text("x")
        self.assertEqual(
            release_notes.absolute_links("[a](search-index.md)", "v10.0.0", self.root),
            "[a](https://geiserx.github.io/Archive-TG/search-index/)",
        )

    def test_refuse_a_link_to_a_missing_file(self):
        for link in ("operations/no-such-page.md", "../../outside.md", "/etc/hosts", "a>b>c"):
            with self.subTest(link=link), self.assertRaises(ValueError):
                release_notes.absolute_links(f"[a]({link})", "v10.0.1", ROOT)

    def test_the_committed_changelog_has_only_links_that_resolve(self):
        log = (ROOT / "docs/CHANGELOG.md").read_text(encoding="utf-8")
        self.assertRegex(log, r"\]\(operations/upgrading\.md")
        self.assertNotRegex(release_notes.absolute_links(log, "v10.0.1", ROOT), r"\]\((?!https?://)")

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
