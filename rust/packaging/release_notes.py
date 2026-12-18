# SPDX-License-Identifier: GPL-3.0-or-later
"""Extract exactly one release entry and check its opening upgrade link."""

import re
import sys
import tomllib
from pathlib import Path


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
        guide = "docs/operations/upgrading.md"
        target = f"https://github.com/GeiserX/Archive-TG/blob/v{version}/{guide}#upgrading-to-100"
        relative = "[Upgrade to 10.0](operations/upgrading.md#upgrading-to-100)"
        if body.startswith(relative):
            body = f"[Upgrade to 10.0]({target})" + body.removeprefix(relative)
        if not body.startswith(f"[Upgrade to 10.0]({target})") or "## Upgrading to 10.0\n" not in (
            root / guide
        ).read_text(encoding="utf-8"):
            raise ValueError("the first line must link to the v10 upgrade section")
        body = body.replace(target, target.replace(f"/v{version}/", f"/{tag}/"), 1)
    if not body:
        raise ValueError("release notes cannot be empty")
    return body + "\n"


if __name__ == "__main__":
    Path(sys.argv[2]).write_text(notes(sys.argv[1], Path(__file__).resolve().parents[2]), encoding="utf-8")
