# SPDX-License-Identifier: GPL-3.0-or-later
"""Choose floating Docker tags after a versioned image passes its checks."""

import os
import re
import subprocess

# The major that owns `latest`. 10.0 is new, so `latest` stays on 9.x at first.
# main holds the same constant. Change this branch first when `latest` moves.
LATEST_MAJOR = 9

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
    # (how much of the version must match, alias)
    names = [(1, str(major)), (2, f"{major}.{minor}")]
    if major == LATEST_MAJOR:
        names.insert(0, (1, "latest"))
    return [
        name for depth, name in names if version == max(other for other in releases if other[:depth] == version[:depth])
    ]


if __name__ == "__main__":
    for alias in aliases(os.environ["GITHUB_EVENT_NAME"], os.environ["GITHUB_REF"]):
        print(alias)
