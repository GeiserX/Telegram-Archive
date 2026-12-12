# SPDX-License-Identifier: GPL-3.0-or-later
"""Choose floating Docker tags after a versioned image passes its checks."""

import os
import re
import subprocess

NUMBER = r"(0|[1-9][0-9]*)"
STABLE = re.compile(rf"refs/tags/v{NUMBER}\.{NUMBER}\.{NUMBER}")


def aliases(event: str, ref: str) -> list[str]:
    match = STABLE.fullmatch(ref)
    if event != "push" or not match:
        return []
    version = tuple(map(int, match.groups()))
    # Query after the multi-platform build, since a newer release may have
    # appeared while the runners were busy. Ignore RC and peeled tag refs.
    refs = subprocess.check_output(["git", "ls-remote", "--refs", "--tags", "origin"], text=True)
    releases = set()
    for line in refs.splitlines():
        tag = STABLE.fullmatch(line.partition("\t")[2])
        if tag:
            releases.add(tuple(map(int, tag.groups())))
    if version not in releases:
        raise SystemExit("The release tag is missing from origin. No floating tag was changed.")
    major, minor, _ = version
    names = ["latest", str(major), f"{major}.{minor}"]
    return [
        name
        for depth, name in enumerate(names)
        if version == max(other for other in releases if other[:depth] == version[:depth])
    ]


if __name__ == "__main__":
    for alias in aliases(os.environ["GITHUB_EVENT_NAME"], os.environ["GITHUB_REF"]):
        print(alias)
