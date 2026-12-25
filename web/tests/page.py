"""Where the viewer page lives, and the node that runs its functions.

Every test here reads the shipped page from these constants. Node is required:
without it these tests would check nothing, so a missing node stops the run.
"""

import shutil
from pathlib import Path

WEB = Path(__file__).resolve().parents[1]
INDEX_HTML = WEB / "templates" / "index.html"
STATIC = WEB / "static"
CRATES = WEB.parent / "rust" / "crates"

NODE = shutil.which("node")
if NODE is None:
    raise RuntimeError("the page tests need node on PATH")
