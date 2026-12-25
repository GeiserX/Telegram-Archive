"""Compare the Rust search builder with the released Python one.

TA_PYTHON_REFERENCE names a checkout of Python 9.14.2. Only its search module
is loaded, so no packages are needed. Use Python 3.14, as 9.14.2 did: the
Unicode tables differ between Python versions.
"""

import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(Path(os.environ["TA_PYTHON_REFERENCE"]).resolve() / "telegram_archive/db"))

from fts import PG_TSQUERY_FROM_SEARCH, fts_match_query, search_has_words  # noqa: E402


def cases():
    yield from ("", "___", "foo_bar", "A\x00B", "line\nbreak", 'a "b" OR (c)', "café Ⅳ ²", "covid-19", "東 京")
    # Exercise the word gate on isolated scalars as well as boundaries in blocks.
    for start in range(0, sys.maxunicode + 1, 256):
        if 0xD800 <= start <= 0xDFFF:
            continue
        block = "".join(map(chr, range(start, start + 256)))
        yield block
        yield from block


def main():
    # Keep memory bounded when comparing more than a million inputs.
    with (
        tempfile.TemporaryFile("w+", encoding="ascii") as inputs,
        tempfile.TemporaryFile("w+", encoding="utf-8") as outputs,
    ):
        for value in cases():
            inputs.write(" ".join(format(ord(char), "x") for char in value) + "\n")
        inputs.seek(0)
        subprocess.run(
            ["cargo", "run", "--locked", "--quiet", "-p", "ta-search", "--example", "compare"],
            cwd=ROOT / "rust",
            stdin=inputs,
            stdout=outputs,
            check=True,
        )
        outputs.seek(0)
        sql = outputs.readline().removesuffix("\n")
        if sql != PG_TSQUERY_FROM_SEARCH.replace(":fts_search", "$1"):
            raise SystemExit(f"PostgreSQL search expression differs from the reference: {sql!r}")
        count = 0
        for count, (sample, line) in enumerate(zip(cases(), outputs, strict=True), 1):
            query = fts_match_query(sample)
            result = "none" if query is None else f"some\t{query}"
            expected = f"{str(search_has_words(sample)).lower()}\t{result}\n"
            if line != expected:
                raise SystemExit(f"Search input {count} differs. Python {expected!r}, Rust {line!r}")
    print(f"Matched the PostgreSQL expression and {count} search inputs across all Unicode scalar values.")


if __name__ == "__main__":
    main()
