"""Viewer i18n: language picker, dictionaries and date/number helpers."""

import json
import re

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node
from test_frontend_bootstrap import _run_setup_helpers

I18N_ROOT = INDEX_HTML.parent.parent / "static" / "i18n"
EN = I18N_ROOT / "en.json"
LANGUAGES = I18N_ROOT / "languages.json"
PLACEHOLDER = re.compile(r"\{[^{}]+\}")


def test_language_picker_lives_in_the_main_menu() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    for marker in (
        "openMainMenuPage('language')",
        "mainMenuPage === 'language'",
        "setUiLanguage('system')",
        "setUiLanguage(lang.code)",
        "languageNativeName(lang.code)",
        "currentLanguageName",
        "/static/i18n/",
        "navigator.languages",
        "viewerLocale",
        "document.documentElement.dir",
        "lang.name !== languageNativeName(lang.code)",
        "accountRoleLine",
    ):
        assert marker in html, marker


def test_time_and_number_strings_have_translatable_fallbacks() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    for marker in (
        "moment-2.29.4-locales.min.js",
        "momentLocaleFor(",
        "const formatCount = (n) =>",
        "const formatResultNumber = (value) =>",
        "t('{date} at {time}'",
        "t('{current} of {total}'",
        "tr('{minutes} minutes ago'",
        "buildFlatpickrLocale",
    ):
        assert marker in html, marker


def test_all_language_dictionaries_have_the_english_key_set() -> None:
    en = json.loads(EN.read_text(encoding="utf-8"))
    languages = json.loads(LANGUAGES.read_text(encoding="utf-8"))
    codes = {row["code"] for row in languages}
    assert "en" not in codes
    files = {path.stem for path in I18N_ROOT.glob("*.json")} - {"en", "languages"}
    assert codes == files, f"missing={sorted(codes - files)} extra={sorted(files - codes)}"
    for code in sorted(codes):
        data = json.loads((I18N_ROOT / f"{code}.json").read_text(encoding="utf-8"))
        assert set(data) == set(en), f"{code}: key set differs (missing={len(set(en) - set(data))})"
        for key, value in data.items():
            assert isinstance(value, str) and value.strip(), f"{code}: empty {key!r}"
            assert sorted(PLACEHOLDER.findall(value)) == sorted(PLACEHOLDER.findall(key)), (
                f"{code}: placeholders in {key!r}"
            )


def test_translation_helper_interpolates_and_falls_back() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const currentLocale = ref('zh-hans');
const i18nData = {
  'No results': '没有结果',
  '{current} of {total}': '第 {current} / {total} 条',
};
"""
        + _extract_const_arrow_function(html, "t", asynchronous=False)
        + """
assert.equal(t('No results'), '没有结果');
assert.equal(t('{current} of {total}', { current: 3, total: 12 }), '第 3 / 12 条');
assert.equal(t('Missing key'), 'Missing key', 'English source is the fallback');
currentLocale.value = 'en';
assert.equal(t('No results'), 'No results', 'English never uses the dictionary');
"""
    )
    _run_node(script)


def test_count_formats_with_the_current_locale() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    prelude = "const ref = value => ({ value }); const currentLocale = ref('de'); const bcp47For = code => code;"
    out = _run_setup_helpers(
        html,
        ("const formatCount = (n) =>",),
        "formatCount(1234567)",
        prelude=prelude,
    )
    assert out == "1.234.567"
