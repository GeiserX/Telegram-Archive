"""Import path + plugin wiring for the Rust-viewer HTTP spike.

Run from the project root::

    PYTHONPATH=$PWD/tests_rust:$PWD TA_RUST_HTTP=1 \\
        ./tmp/ta-venv/bin/python -m pytest -p rust_shim \\
        tests/test_changes_chat_filter.py -q

The upstream ``tests/`` modules import their helpers as top-level modules
(``from test_changes_chat_filter import ...``), so ``tests/`` has to be on
``sys.path``.  The project root goes first so ``telegram_archive`` resolves to
this checkout.
"""

import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TESTS_DIR = ROOT / "tests"
PLUGIN_DIR = ROOT / "tests_rust"

for entry in (str(TESTS_DIR), str(PLUGIN_DIR), str(ROOT)):
    if entry in sys.path:
        sys.path.remove(entry)

# Order matters: project root first, then the plugin dir, then the tests dir.
sys.path.insert(0, str(TESTS_DIR))
sys.path.insert(0, str(PLUGIN_DIR))
sys.path.insert(0, str(ROOT))

if os.environ.get("TA_RUST_HTTP") == "1":  # noqa: SIM102 - import for side effect
    import rust_shim  # noqa: E402,F401  (patches httpx.ASGITransport at import)
