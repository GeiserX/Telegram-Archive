"""Compare the actual release wheels after wheel.py has verified their RECORDs."""

import hashlib
import sys
import zipfile
from pathlib import Path


def contents(path):
    """Only the distribution name, metadata paths and RECORD may differ."""
    dist = path.name.split("-", 1)[0]
    with zipfile.ZipFile(path) as wheel:
        files = {}
        for entry in wheel.infolist():
            name = entry.filename
            if name.endswith(".dist-info/RECORD"):
                continue
            data = wheel.read(entry)
            if name.endswith(".dist-info/METADATA"):
                data = data.replace(f"Name: {dist.replace('_', '-')}\n".encode(), b"Name: project\n", 1)
            if name.startswith(dist + "-"):
                name = name[len(dist) :]
            files[name] = (entry.external_attr, hashlib.sha256(data).digest())
        return files


if __name__ == "__main__":
    for path in map(Path, sys.argv[1:]):
        if path.name.startswith("archive_tg-10."):
            other = path.with_name(path.name.replace("archive_tg-", "telegram_archive-", 1))
            if contents(path) != contents(other):
                sys.exit(f"{path.name} and {other.name} have different contents")
            print(f"{path.name} and {other.name} match")
