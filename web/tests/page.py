"""Where the viewer page lives, and the node that runs its functions.

Every test here reads the shipped page from these constants. Node is required:
without it these tests would check nothing, so a missing node stops the run.
"""

import re
import shutil
from pathlib import Path

WEB = Path(__file__).resolve().parents[1]
INDEX_HTML = WEB / "templates" / "index.html"
STATIC = WEB / "static"
CRATES = WEB.parent / "rust" / "crates"

NODE = shutil.which("node")
if NODE is None:
    raise RuntimeError("the page tests need node on PATH")


def rust_strings(source: str, name: str) -> list[str]:
    """The strings of one ``pub const`` list under rust/crates.

    A test that copies such a list compares its copy with this, so a change on
    the Rust side turns the test red instead of leaving the page behind.
    """
    text = (CRATES / source).read_text(encoding="utf-8")
    (body,) = re.findall(rf"pub const {name}: [^=]+= &?\[([^\]]*)\];", text)
    return re.findall(r'"(\w+)"', body)
