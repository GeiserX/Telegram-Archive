"""The "Match system" theme row has a readable accessible name (#993).

A screen reader read the row as "Match system NowTelegram Day": the label and
the hint had no separator, and Vue's compiler dropped the space after "Now".
The row's own ``aria-label`` expression is lifted out of the template and
evaluated under node, so this asserts the name a screen reader gets.
"""

import json
import re
import shutil
import subprocess

import pytest
from test_frontend_audit_fixes import INDEX_HTML

HTML = INDEX_HTML.read_text(encoding="utf-8")


def _theme_row_button() -> str:
    start = HTML.index('<template v-for="row in themePickerRows"')
    button = HTML.index('<button v-else type="button" @click="setTheme(row.theme.id)"', start)
    return HTML[button : HTML.index(">", HTML.index('class="sheet-row menu-row', button))]


def _name(theme_id: str, label: str, dark: bool) -> object:
    """Evaluate the row button's ``:aria-label``; None when the row has none."""
    match = re.search(r'\s:aria-label="([^"]*)"', _theme_row_button())
    if match is None:
        return None
    expression = match.group(1).replace("&quot;", '"')
    script = (
        "const t = (key, params = {}) => key.replace(/\\{(\\w+)\\}/g, (_, name) => String(params[name]));\n"
        f"const row = {{ theme: {{ id: {json.dumps(theme_id)}, label: {json.dumps(label)} }} }};\n"
        f"const systemIsDark = {json.dumps(dark)};\n"
        f"process.stdout.write(JSON.stringify(({expression}) ?? null));\n"
    )
    node = shutil.which("node")
    if node is None:
        pytest.skip("node executable is not installed")
    result = subprocess.run([node, "-e", script], capture_output=True, text=True, timeout=30, check=False)
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)


def test_match_system_row_names_label_and_current_theme() -> None:
    assert _name("system", "Match system", False) == "Match system, now Telegram Day", (
        "the Match system row has no accessible name that separates the label from the hint"
    )
    assert _name("system", "Match system", True) == "Match system, now Telegram Night"


def test_other_theme_rows_keep_their_visible_label_as_name() -> None:
    # null drops the attribute, so the row's own text names it.
    assert _name("night", "Telegram Night", True) is None


def test_name_strings_exist_in_every_dictionary() -> None:
    root = INDEX_HTML.parent.parent / "static" / "i18n"
    for path in sorted(root.glob("*.json")):
        if path.stem == "languages":
            continue
        data = json.loads(path.read_text(encoding="utf-8"))
        assert "Match system, now {theme}" in data, path.name
