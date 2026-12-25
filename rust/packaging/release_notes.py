# SPDX-License-Identifier: GPL-3.0-or-later
"""Extract exactly one release entry, check its opening upgrade link and make every link absolute."""

import posixpath
import re
import sys
import tomllib
from pathlib import Path

SITE = "https://geiserx.github.io/Archive-TG/"
REPOSITORY = "https://github.com/GeiserX/Archive-TG"


def absolute_links(text: str, tag: str, root: Path) -> str:
    """The changelog links are relative to docs/, and a release page resolves none of them.

    A page of the documentation site links there, because many of its anchors exist only
    there. Any other file links to its copy at the release tag.
    """
    nav = (root / "zensical.toml").read_text(encoding="utf-8").partition("\nnav = [")[2].partition("\n]")[0]
    pages = set(re.findall(r'"([^"]+\.md)"', nav))

    def absolute(match: re.Match) -> str:
        path, hash_, anchor = match[1].partition("#")
        path = posixpath.normpath(posixpath.join("docs", path or "CHANGELOG.md"))
        if path.startswith("../") or not (root / path).is_file():
            raise ValueError(f"the release notes link to {match[1]}, which is not in the repository")
        page = path.removeprefix("docs/")
        if page in pages:
            url = SITE + (page.removesuffix("index.md") if page.endswith("index.md") else f"{page[:-3]}/")
        else:
            url = f"{REPOSITORY}/blob/{tag}/{path}"
        return f"]({url}{hash_}{anchor}"

    return re.sub(r"\]\((?![a-z][a-z0-9+.-]*:)([^)\s]+)", absolute, text)


def notes(tag: str, root: Path) -> str:
    version = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    if not re.fullmatch(rf"v{re.escape(version)}(?:-rc\.[1-9][0-9]*)?", tag):
        raise ValueError("release tag must match the package version or its numbered release candidate")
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
