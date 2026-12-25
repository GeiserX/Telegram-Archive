# SPDX-License-Identifier: GPL-3.0-or-later
"""Extract exactly one release entry, check its opening upgrade link and make every link absolute."""

import posixpath
import re
import sys
import tomllib
from pathlib import Path

SITE = "https://geiserx.github.io/Archive-TG/"
REPOSITORY = "https://github.com/GeiserX/Archive-TG"
# Code comes first, so that a link inside it stays as it is.
LINK = re.compile(
    r"""
    ^[ ]{0,3}(?P<fence>`{3,}|~{3,})[^`\n]*\n.*?^[ ]{0,3}(?P=fence)[ \t]*$
    | (?<!`)(?P<ticks>`+)(?!`)(?:(?!\n\s*(?:\n|[-*][ ])).)+?(?<!`)(?P=ticks)(?!`)
    | (?P<start>\]\(\s*|^[ ]{0,3}\[[^\]\n]+\]:\s*)(?!<?[a-zA-Z][a-zA-Z0-9+.-]*:)(?P<link>[^)\s]+)
    """,
    re.DOTALL | re.MULTILINE | re.VERBOSE,
)


def site_pages(nav) -> set[str]:
    """Every page in the site's navigation, which nests lists and tables."""
    if isinstance(nav, str):
        return {nav}
    return set().union(*map(site_pages, nav.values() if isinstance(nav, dict) else nav))


def absolute_links(text: str, tag: str, root: Path) -> str:
    """The changelog links are relative to docs/, and a release page resolves none of them.

    A page of the documentation site links there, because many of its anchors exist only
    there. Any other file links to its copy at the release tag.
    """
    pages = site_pages(tomllib.loads((root / "zensical.toml").read_text(encoding="utf-8"))["project"]["nav"])

    def absolute(match: re.Match) -> str:
        if not match["link"]:
            return match[0]
        link = match["link"].removeprefix("<").removesuffix(">")
        path, rest = re.fullmatch(r"([^?#]*)(.*)", link).groups()
        path = posixpath.normpath(posixpath.join("docs", path or "CHANGELOG.md"))
        if path.startswith(("../", "/")) or not (root / path).is_file():
            raise ValueError(f"the release notes link to {match['link']}, which is not in the repository")
        page = path.removeprefix("docs/")
        if path.startswith("docs/") and page in pages:
            url = SITE + re.sub(r"(^|/)index/$", r"\1", f"{page[:-3]}/")
        else:
            url = f"{REPOSITORY}/blob/{tag}/{path}"
        return f"{match['start']}{url}{rest}"

    return LINK.sub(absolute, text)


def check_tag(tag: str, root: Path) -> str:
    """The package version, if the tag names it or one of its release candidates."""
    version = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    if not re.fullmatch(rf"v{re.escape(version)}(?:-rc\.[1-9][0-9]*)?", tag):
        raise ValueError("release tag must match the package version or its numbered release candidate")
    return version


def notes(tag: str, root: Path) -> str:
    version = check_tag(tag, root)
    log = (root / "docs/CHANGELOG.md").read_text(encoding="utf-8")
    sections = re.split(r"^## ", log, flags=re.MULTILINE)
    entries = [s for s in sections[1:] if s.partition("\n")[0].partition(" ")[0] == f"[{version}]"]
    if len(entries) != 1:
        raise ValueError(f"expected one changelog entry for {version}")
    body = entries[0].partition("\n")[2].strip()
    if version == "10.0.0":
        if not body.startswith("[Upgrade to 10.0](operations/upgrading.md#upgrading-to-100)") or (
            "## Upgrading to 10.0\n" not in (root / "docs/operations/upgrading.md").read_text(encoding="utf-8")
        ):
            raise ValueError("the first line must link to the v10 upgrade section")
    if not body:
        raise ValueError("release notes cannot be empty")
    return absolute_links(body, tag, root) + "\n"


if __name__ == "__main__":
    Path(sys.argv[2]).write_text(notes(sys.argv[1], Path(__file__).resolve().parents[2]), encoding="utf-8")
