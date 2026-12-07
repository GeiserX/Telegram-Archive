"""Viewer i18n: language picker, dictionaries, date/number helpers and archive text."""

import json
import re

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node
from test_frontend_bootstrap import _run_setup_helpers

I18N_ROOT = INDEX_HTML.parent.parent / "static" / "i18n"
EN = I18N_ROOT / "en.json"
ES = I18N_ROOT / "es.json"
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
        "const formatCount = (n) =>",
        "const formatResultNumber = (value) =>",
        "t('{date} at {time}'",
        "t('{current} of {total}'",
        "tr('{minutes} minutes ago'",
        "buildFlatpickrLocale",
        "Intl.DateTimeFormat",
    ):
        assert marker in html, marker
    assert "momentLocaleFor(" not in html
    assert "moment-2.29.4-locales.min.js" not in html


def test_only_reviewed_dictionaries_ship() -> None:
    languages = json.loads(LANGUAGES.read_text(encoding="utf-8"))
    codes = {row["code"] for row in languages}
    assert codes == {"es", "zh-hans", "zh-hant"}
    files = {path.stem for path in I18N_ROOT.glob("*.json")} - {"en", "languages"}
    assert files == codes, f"extra={sorted(files - codes)} missing={sorted(codes - files)}"


def test_template_translation_keys_are_known() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    en = json.loads(EN.read_text(encoding="utf-8"))
    used = set()
    for match in re.finditer(r"\b(?:t|tr)\('([^']+)'(?=[),])", html):
        used.add(match.group(1))
    for match in re.finditer(r'\b(?:t|tr)\("([^"]+)"(?=[),])', html):
        used.add(match.group(1))
    unknown = sorted(key for key in used if key not in en)
    assert not unknown, f"unknown translation keys: {unknown[:10]}"


def test_dictionaries_use_known_keys_and_matching_placeholders() -> None:
    en = json.loads(EN.read_text(encoding="utf-8"))
    languages = json.loads(LANGUAGES.read_text(encoding="utf-8"))
    for row in languages:
        code = row["code"]
        data = json.loads((I18N_ROOT / f"{code}.json").read_text(encoding="utf-8"))
        unknown = sorted(set(data) - set(en))
        assert not unknown, f"{code}: unknown keys {unknown[:5]}"
        for key, value in data.items():
            assert isinstance(value, str) and value.strip(), f"{code}: empty {key!r}"
            assert sorted(PLACEHOLDER.findall(value)) == sorted(PLACEHOLDER.findall(key)), (
                f"{code}: placeholders in {key!r}"
            )


def test_spanish_corrections() -> None:
    es = json.loads(ES.read_text(encoding="utf-8"))
    assert es["Backed up {time}"] == "Última copia: {time}"
    assert es["From"] == "De"
    assert es["From date"] == "Desde"
    assert es["To date"] == "Hasta"
    assert es["Viewer"] == "Lector"
    assert es["All time"] == "Todo el historial"
    assert es["Seek within audio"] == "Avanzar o retroceder en el audio"
    assert es["Gave up after retries"] == "Falló tras varios reintentos"
    assert "En directo" not in es.values()


def test_archived_chat_and_folder_names_are_never_translated() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    assert "translateDom" not in html
    assert "scheduleTranslate" not in html
    assert "I18N_SKIP_SELECTOR" not in html
    assert ">{{ folder.title }}" in html
    assert "t(folder.title)" not in html
    assert ">{{ getChatName(chat) }}" in html
    assert "t(getChatName(chat))" not in html
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const t = key => key === 'Search' ? 'Buscar' : key;
"""
        + _extract_const_arrow_function(html, "getChatName", asynchronous=False)
        + """
assert.equal(getChatName({ type: 'private', first_name: 'Search' }), 'Search');
assert.equal(getChatName({ type: 'private', title: 'Search' }), 'Search');
"""
    )
    _run_node(script)


def test_iso_dates_stay_ascii_and_calendar_uses_intl() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    assert "moment.locale(" not in html
    for marker in (
        "moment.utc(initialDate).tz(viewerTimezone.value).locale('en').format('YYYY-MM-DD')",
        "moment.tz(viewerTimezone.value).locale('en').format('YYYY-MM-DD')",
        "moment.utc(first).tz(viewerTimezone.value).locale('en').format('YYYY-MM-DD')",
        "moment.utc(message.date).tz(viewerTimezone.value).locale('en').format('YYYY-MM-DD')",
        "monthName(index, 'long')",
        "calendar: 'gregory'",
    ):
        assert marker in html, marker


def test_first_paint_waits_for_the_dictionary_and_storage_is_optional() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    assert "initUiLocale().finally(() => {\n            app.mount('#app')" in html
    assert "v-cloak" in html
    assert "const writeStoredLocale = (code) => { try { localStorage.setItem" in html
    assert "const clearStoredLocale = () => { try { localStorage.removeItem" in html
    set_block = html[
        html.index("const setUiLanguage = async (code) =>") : html.index(
            "                const chats = ref([])", html.index("const setUiLanguage = async (code) =>")
        )
    ]
    assert "await applyUiLocale" in set_block
    assert "location.reload()" not in set_block
    pane = html[html.index("const readStoredPaneWidth = (pane) =>") :]
    pane = pane[: pane.index("\n                const chatListWidth")]
    assert "catch (e)" in pane


def test_translation_helper_interpolates_and_falls_back() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const currentLocale = ref('es');
const i18nData = {
  'No results': 'Sin resultados',
  '{current} of {total}': '{current} de {total}',
};
"""
        + _extract_const_arrow_function(html, "t", asynchronous=False)
        + """
assert.equal(t('No results'), 'Sin resultados');
assert.equal(t('{current} of {total}', { current: 3, total: 12 }), '3 de 12');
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


def test_locale_aliases_cover_chinese_regions() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const available = new Set(['en', 'es', 'zh-hans', 'zh-hant']);
"""
        + _extract_const_arrow_function(html, "resolveLocaleCode", asynchronous=False)
        + """
assert.equal(resolveLocaleCode('zh-CN', available), 'zh-hans');
assert.equal(resolveLocaleCode('zh-SG', available), 'zh-hans');
assert.equal(resolveLocaleCode('zh', available), 'zh-hans');
assert.equal(resolveLocaleCode('zh-TW', available), 'zh-hant');
assert.equal(resolveLocaleCode('zh-HK', available), 'zh-hant');
assert.equal(resolveLocaleCode('zh-Hant-TW', available), 'zh-hant');
assert.equal(resolveLocaleCode('zh-Hans-CN', available), 'zh-hans');
assert.equal(resolveLocaleCode('es-MX', available), 'es');
assert.equal(resolveLocaleCode('en-US', available), 'en');
assert.equal(resolveLocaleCode('fr-FR', available), null);
"""
    )
    _run_node(script)


def test_archived_names_stay_raw_in_a_rendered_template() -> None:
    from test_linked_message_frontend import _VUE_RUNTIME
    from test_sidebar_status_frontend import _run_node_output

    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        _VUE_RUNTIME
        + """
const t = key => key === 'Search' ? 'Buscar' : key;
"""
        + _extract_const_arrow_function(html, "getChatName", asynchronous=False)
        + """
const folder = { title: 'Search' };
const chat = { title: 'Search' };
const root = mount('<div><h3>{{ getChatName(chat) }}</h3><span>{{ folder.title }}</span></div>',
    () => ({ getChatName, folder, chat, t }));
const texts = walk(root).filter((n) => typeof n.text === 'string' && n.text.trim()).map((n) => n.text.trim());
console.log(JSON.stringify(texts));
"""
    )
    out = json.loads(_run_node_output(script))
    assert out == ["Search", "Search"]
