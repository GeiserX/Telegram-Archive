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
    assert codes == {"ar", "es", "zh-hans", "zh-hant"}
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
        # Every shipped dictionary is complete: English filling a gap at
        # runtime is a safety net, not a way to ship a partial language.
        missing = sorted(set(en) - set(data))
        assert not missing, f"{code}: missing keys {missing[:5]}"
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
for (const type of ['group', 'supergroup', 'channel']) {
  assert.equal(getChatName({ type, title: 'Search' }), 'Search', type);
}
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
const available = new Set(['en', 'ar', 'es', 'zh-hans', 'zh-hant']);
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
assert.equal(resolveLocaleCode('ar-SA', available), 'ar');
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
const folder = { title: 'Search', emoticon: '', chat_count: 2 };
const person = { type: 'private', first_name: 'Search' };
const group = { type: 'group', title: 'Search' };
const template = '<div><h3>{{ getChatName(person) }}</h3><h3>{{ getChatName(group) }}</h3><span>'
    + FOLDER_LABEL + '</span></div>';
const root = mount(template, () => ({ getChatName, folder, person, group, t }));
const texts = walk(root).filter((n) => typeof n.text === 'string' && n.text.trim()).map((n) => n.text.trim());
console.log(JSON.stringify(texts.slice(0, 3)));
"""
    )
    # The folder tab's own label markup, as shipped (emoticon span + title).
    start = html.index('<span v-if="folder.emoticon"')
    folder_label = html[start : html.index("{{ folder.title }}", start) + len("{{ folder.title }}")]
    script = script.replace("FOLDER_LABEL", json.dumps(folder_label))
    out = json.loads(_run_node_output(script))
    assert out == ["Search", "Search", "Search"], "a private chat, a group and a folder keep their archived name"


def _locale_race_script(html: str, body: str) -> str:
    return (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const currentLocale = ref('en');
let i18nData = {};
let uiLocaleRequest = 0;
const uiLanguagesData = [{ code: 'en' }, { code: 'es' }, { code: 'zh-hans' }];
const I18N_RTL = new Set();
const bcp47For = code => code || 'en';
const document = { documentElement: { lang: 'en', dir: 'ltr' } };
const console = { warn() {} };
const pending = {};
const fetch = (url) => new Promise((resolve) => { pending[url.split('/').pop()] = resolve; });
const answer = (file, ok, data) => pending[file]({ ok, status: ok ? 200 : 404, json: async () => data });
const tick = () => new Promise((resolve) => setTimeout(resolve, 0));
"""
        + _extract_const_arrow_function(html, "applyUiLocale", asynchronous=True)
        + "\n(async () => {\n"
        + body
        + "\n})().catch((error) => { process.stderr.write(String(error.stack) + '\\n'); process.exit(1); });\n"
    )


def test_a_late_dictionary_never_overrides_a_newer_choice() -> None:
    """A slow fetch (ok or failed) that ends after a newer pick changes nothing."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _locale_race_script(
            html,
            """
// Spanish is slow; English is picked meanwhile.
const slowSpanish = applyUiLocale('es');
await applyUiLocale('en');
answer('es.json', true, { Search: 'Buscar' });
await slowSpanish;
assert.equal(currentLocale.value, 'en', 'English stays');
assert.deepEqual(i18nData, {});
assert.equal(document.documentElement.lang, 'en');

// Spanish will fail; Simplified Chinese is picked meanwhile and loads first.
const failingSpanish = applyUiLocale('es');
const chinese = applyUiLocale('zh-hans');
answer('zh-hans.json', true, { Search: '搜索' });
await chinese;
answer('es.json', false, null);
await failingSpanish;
assert.equal(currentLocale.value, 'zh-hans', 'a late failure does not fall back to English');
assert.deepEqual(i18nData, { Search: '搜索' });
assert.equal(document.documentElement.lang, 'zh-hans');

// A late success after a newer dictionary loaded.
const lateSpanish = applyUiLocale('es');
const chineseAgain = applyUiLocale('zh-hans');
answer('zh-hans.json', true, { Search: '搜索' });
await chineseAgain;
answer('es.json', true, { Search: 'Buscar' });
await lateSpanish;
await tick();
assert.equal(currentLocale.value, 'zh-hans');
assert.deepEqual(i18nData, { Search: '搜索' });
""",
        )
    )


def test_calendar_week_starts_where_the_language_starts_it() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const currentLocale = ref('en');
const bcp47For = code => code || 'en';
"""
        + _extract_const_arrow_function(html, "buildFlatpickrLocale", asynchronous=False)
        + """
assert.equal(buildFlatpickrLocale().firstDayOfWeek, 0, 'English starts on Sunday, as before');
currentLocale.value = 'es';
assert.equal(buildFlatpickrLocale().firstDayOfWeek, 1, 'Spanish starts on Monday');
assert.equal(buildFlatpickrLocale().weekdays.longhand[1], 'lunes');
"""
    )


def test_an_open_calendar_follows_a_language_change() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index("watch(currentLocale, () => {")
    watcher = html[start : html.index("\n                })", start) + len("\n                })")]
    _run_node(
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const currentLocale = ref('en');
let callback = null;
const watch = (source, fn) => { assert.equal(source, currentLocale); callback = fn; };
let flatpickrInstance = null;
const buildFlatpickrLocale = () => ({ code: currentLocale.value });
"""
        + watcher
        + """
callback();
const calls = [];
flatpickrInstance = { set: (key, value) => calls.push([key, value]) };
currentLocale.value = 'es';
callback();
assert.deepEqual(calls, [['locale', { code: 'es' }]]);
"""
    )


def test_plural_counts_are_grouped() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    prelude = r"""
const ref = value => ({ value });
const currentLocale = ref('en');
const bcp47For = code => code;
const t = (key, params) => key.replace(/\{(\w+)\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match);
"""
    out = _run_setup_helpers(
        html,
        ("const formatCount = (n) =>", "const plural = (count, one, many) =>"),
        "[plural(12345, '{count} message', '{count} messages'), plural(1, '{count} message', '{count} messages'),"
        " plural('1', '{count} chat', '{count} chats')]",
        prelude=prelude,
    )
    assert out == ["12,345 messages", "1 message", "1 chat"]


def test_a_malformed_dictionary_value_falls_back_to_english() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const currentLocale = ref('es');
const i18nData = { 'No results': 42, '{count} results': ['x'], 'Search': null };
"""
        + _extract_const_arrow_function(html, "t", asynchronous=False)
        + """
assert.equal(t('No results'), 'No results');
assert.equal(t('{count} results', { count: 3 }), '3 results');
assert.equal(t('Search'), 'Search');
assert.equal(t('constructor'), 'constructor', 'an inherited property is not an entry');
"""
    )


def test_transcription_nudge_is_one_sentence_in_every_language() -> None:
    from test_linked_message_frontend import _VUE_RUNTIME
    from test_sidebar_status_frontend import _run_node_output

    html = INDEX_HTML.read_text(encoding="utf-8")
    key = "Voice messages can be transcribed automatically. Point {setting} at an {link} server."
    for code in ("en", "ar", "es", "zh-hans", "zh-hant"):
        data = json.loads((I18N_ROOT / f"{code}.json").read_text(encoding="utf-8"))
        assert "Voice messages can be transcribed automatically. Point" not in data, code
        assert "{setting}" in data[key] and "{link}" in data[key], code
    nudge = html[html.index('<div v-if="transcriptNudgeVisible"') :]
    nudge = nudge[: nudge.index('<button type="button" @click="dismissTranscriptNudge"')]
    span = nudge[nudge.index('<span class="min-w-0 flex-1">') : nudge.rindex("</span>") + len("</span>")]
    assert "v-html" not in span
    es = json.loads(ES.read_text(encoding="utf-8"))
    script = (
        _VUE_RUNTIME
        + "const ES = "
        + json.dumps(es, ensure_ascii=False)
        + ";\nconst t = (key) => typeof ES[key] === 'string' ? ES[key] : key;\n"
        + _extract_const_arrow_function(html, "splitPlaceholders", asynchronous=False)
        + "\nconst root = mount("
        + json.dumps(span)
        + """, () => ({ t, splitPlaceholders }));
const nodes = walk(root);
const text = nodes.filter((n) => n.tag !== '#comment' && n.text).map((n) => n.text).join('');
const tags = nodes.filter((n) => n.tag === 'code' || n.tag === 'a').map((n) => n.tag);
console.log(JSON.stringify({ text: text.replace(/\\s+/g, ' ').trim(), tags }));
"""
    )
    out = json.loads(_run_node_output(script))
    assert out["text"] == (
        "Los mensajes de voz se pueden transcribir automáticamente. "
        "Configura TRANSCRIPTION_URL con la dirección de un servidor akou."
    )
    assert out["tags"] == ["code", "a"]


def test_interface_strings_go_through_the_dictionary() -> None:
    """Menu labels, toasts, aria labels and helper text left as bare English."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    for label in (
        "Copy text",
        "Copy message link",
        "Download media",
        "Go to replied message",
        "Open forwarded from",
        "Open edit history",
        "Sender info",
        "Message info",
    ):
        assert f"label: '{label}'" not in html, label
        assert f"label: t('{label}')" in html, label
    for done in ("Message copied", "Username copied", "Telegram ID copied", "Path copied", "Token copied"):
        assert f", '{done}')" not in html, done
        assert f", t('{done}'))" in html, done
    for bare in (
        "'Opening the file' :",
        "'Could not open the file' :",
        "|| 'Could not ask for a transcript'",
        "exportPlayers ? 'Videos",
        "|| 'You' }}",
        "}} at {{",
        "? 'Hide transcript' : 'Show transcript'",
        "? 'Search results' :",
        "? 'Archived Chats' : 'Back'",
        "</span> · matched in its transcript",
    ):
        assert bare not in html, bare
    assert html.count("t('Hide transcript') : t('Show transcript')") == 6


# Words the app template may show as they are: names that stay the same in
# every language, symbols and units. Archived text (messages, names, titles)
# never appears as a literal in the template, so it is not listed.
UNTRANSLATED_TEMPLATE_TEXT = {
    "Sergio Fernández",
    "TRANSCRIPTION_URL",
    "akou",
    "MB",
    # Brand names and the hub address on the Tools & discounts page.
    "pCloud",
    "Hostinger VPS",
    "Railway",
    "Unraid",
    "CashPilot",
    "geiserx.github.io/referrals",
    "GitHub Sponsors",
    "Buy Me a Coffee",
}
UNTRANSLATED_TEMPLATE_LITERALS = {"PostgreSQL", "SQLite", "99+"}


def _app_template() -> tuple[str, int]:
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index('<div id="app"')
    end = html.index("<script", start)
    region = re.sub(r"<!--.*?-->", lambda m: "\n" * m.group(0).count("\n"), html[start:end], flags=re.S)
    return region, html[:start].count("\n")


def _without_expressions(region: str) -> str:
    """The template with every {{ }} blanked, so a > inside one is no tag."""
    return re.sub(r"\{\{.*?\}\}", lambda m: " " + "\n" * m.group(0).count("\n"), region, flags=re.S)


def _blank_translated_calls(code: str) -> str:
    """Blank every t( ... ) call, nested parentheses and all: its literals are keys."""
    out = []
    index = 0
    for match in re.finditer(r"\bt\(", code):
        if match.start() < index:
            continue
        out.append(code[index : match.start()])
        depth = 0
        quote = ""
        at = match.end() - 1
        while at < len(code):
            char = code[at]
            if quote:
                if char == "\\":
                    at += 1
                elif char == quote:
                    quote = ""
            elif char in "'`":
                quote = char
            elif char == "(":
                depth += 1
            elif char == ")":
                depth -= 1
                if depth == 0:
                    break
            at += 1
        out.append("t()")
        index = at + 1
    out.append(code[index:])
    return "".join(out)


def _strip_translated(code: str) -> str:
    """Drop the literals t(), tr() and plural() already translate."""
    code = re.sub(r"\b(?:t|tr)\(\s*'(?:[^'\\]|\\.)*'", "t(", code)
    code = re.sub(r"\bplural\(([^,]+),\s*'(?:[^'\\]|\\.)*',\s*'(?:[^'\\]|\\.)*'", "plural(", code)
    code = _blank_translated_calls(code)
    # A literal compared with === or !== is a value, never shown.
    code = re.sub(r"(?:===|!==)\s*'[^']*'", "=== x", code)
    code = re.sub(r"'[^']*'\s*(?:===|!==)", "x ===", code)
    # snapshotNote(msg, 'poll'): an argument naming a kind of state.
    code = re.sub(r"\b(snapshotNote|snapshotTitle)\(msg, '[a-z]+'\)", r"\1(msg)", code)
    return code


def test_template_text_goes_through_t() -> None:
    """Every word the app template shows between tags, and every plain
    aria-label, title, placeholder or alt, goes through t(). A word typed
    straight into the markup stays English in every language."""
    region, offset = _app_template()
    found = []
    for match in re.finditer(r">([^<>]+)<", _without_expressions(region)):
        text = re.sub(r"\{\{.*?\}\}", " ", match.group(1), flags=re.S)
        text = re.sub(r"&\w+;", " ", text)
        words = " ".join(text.split())
        if re.search(r"[A-Za-z]{2,}", words) and words not in UNTRANSLATED_TEMPLATE_TEXT:
            found.append((offset + region[: match.start()].count("\n") + 1, words))
    for match in re.finditer(
        r'\s(aria-label|aria-description|title|placeholder|alt)="([^"]*[A-Za-z]{2,}[^"]*)"', region
    ):
        found.append((offset + region[: match.start()].count("\n") + 1, f"{match.group(1)}={match.group(2)}"))
    assert not found, f"untranslated template text: {found[:10]}"


def test_template_expressions_translate_their_words() -> None:
    """A string literal inside {{ }} or a bound label (:aria-label, :title,
    :placeholder, :alt, :aria-description) is shown to the reader, so it must
    sit inside t() or plural()."""
    region, offset = _app_template()
    literal = re.compile(r"'((?:[^'\\]|\\.)*)'|`([^`]*)`")
    found = []
    spans = [m for m in re.finditer(r"\{\{(.*?)\}\}", region, re.S)]
    spans += [m for m in re.finditer(r'\s:(?:aria-label|aria-description|title|placeholder|alt)="([^"]*)"', region)]
    for match in spans:
        code = _strip_translated(match.group(1))
        values = []
        for lit in literal.finditer(code):
            values.append(re.sub(r"\$\{.*?\}", "", lit.group(1) or lit.group(2) or ""))
            # A `...${ }` template hides literals of its own inside the ${ }.
            for inner in re.findall(r"\$\{(.*?)\}", lit.group(2) or ""):
                values += [a or b for a, b in re.findall(r"'((?:[^'\\]|\\.)*)'|\"((?:[^\"\\]|\\.)*)\"", inner)]
        for value in values:
            if re.search(r"[A-Za-z]{2,}", value) and value not in UNTRANSLATED_TEMPLATE_LITERALS:
                found.append((offset + region[: match.start()].count("\n") + 1, value))
    assert not found, f"untranslated template literals: {found[:10]}"


def test_admin_lines_translate_every_word() -> None:
    """The viewer and share-token summaries in Admin settings build their
    words in code: each piece goes through t() or plural()."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    prelude = """
const marked = (key, params) => '«' + String(key).replace(/\\{(\\w+)\\}/g, (m, n) => params && params[n] != null ? String(params[n]) : m) + '»'
const t = marked
const plural = (count, one, many) => t(Number(count) === 1 ? one : many, { count: String(count) })
const formatCount = (n) => String(n)
const formatAgo = () => 'AGO'
const formatShortDate = () => 'DATE'
const grantAccountLabels = () => 'ACCOUNTS'
const moment = { utc: (value) => ({ isBefore: () => value === 'past' }) }
"""
    out = _run_setup_helpers(
        html,
        (
            "const viewerLine = (viewer) =>",
            "const tokenExpired = (token) =>",
            "const tokenState = (token) =>",
            "const tokenLine = (token) =>",
        ),
        "[viewerLine({ allowed_chat_refs: ['a', 'b'], no_download: true, is_active: false }),"
        " viewerLine({ allowed_chat_refs: [], is_active: true }), viewerLine({ is_active: true }),"
        " tokenLine({ allowed_chat_refs: ['a'], use_count: 3, last_used_at: 'x', expires_at: 'past', no_download: true }),"
        " tokenLine({ allowed_chat_refs: [], use_count: 0 }),"
        " tokenState({ is_revoked: true }), tokenState({ expires_at: 'past' })]",
        prelude,
    )
    assert out == [
        "«2 chats» · «downloads off» · «inactive»",
        "«no chats»",
        "«every chat»",
        "«1 chat» · «used 3 times» · «last used AGO» · «expired DATE» · «downloads off»",
        "«0 chats» · «not used yet»",
        "«Revoked»",
        "«Expired»",
    ]


def _audit_row_title(html: str) -> str:
    """The Activity row's title span, as shipped: from its opening tag to its matching close."""
    start = html.index('<span class="block truncate text-[15px] leading-5 text-tg-ink">{{ auditWords(log.action) }}')
    return _element_at(html, start, "span")


def test_activity_rows_name_the_viewer_or_token_they_changed() -> None:
    """#972: "viewer_updated:viewer1" read "Viewer changed" with no name."""
    from test_linked_message_frontend import _VUE_RUNTIME
    from test_sidebar_status_frontend import _run_node_output

    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index("const AUDIT_WORDS = {")
    helpers = html[start : html.index("const auditFamily = (action) =>", start)]
    script = (
        _VUE_RUNTIME
        + """
const t = (key) => key === 'Viewer changed' ? 'Visor cambiado' : key === 'Share token changed' ? 'Token cambiado' : key;
const adminTokens = { value: [{ id: 123456789, label: 'Test link' }] };
"""
        + helpers
        + """
const texts = (log) => {
    const root = mount(TEMPLATE, () => ({ log, t, auditWords, ...(typeof auditSubject === 'function' ? { auditSubject } : {}) }));
    return walk(root).filter((n) => typeof n.text === 'string' && n.text.trim()).map((n) => n.text).join('').trim();
};
console.log(JSON.stringify([
    texts({ action: 'viewer_updated:viewer1', username: 'admin', role: 'master' }),
    texts({ action: 'token_updated:123456789', username: 'admin', role: 'master' }),
    texts({ action: 'token_deleted:987654321', username: 'admin', role: 'master' }),
    texts({ action: 'sessions_ended_all:kept_current', username: 'admin', role: 'master' }),
    texts({ action: 'login_success', username: 'admin', role: 'master' }),
]));
"""
    ).replace("TEMPLATE", json.dumps(_audit_row_title(html)))
    out = json.loads(_run_node_output(script))
    assert "viewer1" in out[0], "the Activity row does not name the viewer it changed"
    assert out == [
        "Visor cambiado: viewer1",
        "Token cambiado: Test link",
        "Share token deleted: 987654321",
        "Every session ended",
        "Signed in",
    ]
    # The subject is an archived name: never translated, isolated for right-to-left.
    assert "<bdi>{{ auditSubject(log.action) }}</bdi>" in _audit_row_title(html)


def test_viewer_form_says_save_signs_the_viewer_out() -> None:
    """#972: Save on an edited viewer ends its sessions; the form says so."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    form = html[html.index('<form v-else class="admin-form" @submit.prevent="saveViewer">') :]
    form = form[: form.index("</form>")]
    assert "t('Save signs this viewer out on every device.')" in form, "the viewer form does not say Save ends sessions"
    assert ":aria-describedby=\"adminEditingId ? 'admin-viewer-save-note' : null\"" in form


def _element_at(html: str, start: int, tag: str) -> str:
    """The element that opens at ``start``, up to its matching close tag."""
    depth, index = 0, start
    while True:
        opening = html.find("<" + tag, index)
        closing = html.find("</" + tag + ">", index)
        if opening != -1 and opening < closing:
            depth, index = depth + 1, opening + len(tag) + 1
            continue
        depth, index = depth - 1, closing + len(tag) + 3
        if depth == 0:
            return html[start:index]


FIRST_BACKUP_HINT = "Sign in to Telegram on the backup service to start the first backup."
FIRST_BACKUP_URL = "https://geiserx.github.io/Archive-TG/getting-started/first-backup/"


def test_an_empty_install_says_how_to_start_the_first_backup() -> None:
    """#1009: "No chats yet" on an archive with no backup told the user nothing."""
    from test_linked_message_frontend import _VUE_RUNTIME
    from test_sidebar_status_frontend import _run_node_output

    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index('<div v-else-if="filteredChats.length === 0 && !chatsError')
    block = _element_at(html, start, "div").replace("<div v-else-if=", "<div v-if=", 1)
    script = (
        _VUE_RUNTIME
        + """
const t = (key) => key;
const texts = (kind, filter) => {
    const root = mount(TEMPLATE, () => ({
        t, filteredChats: [], chatsError: '', searchActive: false, showArchivedEntry: false,
        currentNav: { filter }, sidebarStatus: { kind }, FIRST_BACKUP_DOCS_URL: URL,
    }));
    const nodes = walk(root);
    return {
        text: nodes.filter((n) => typeof n.text === 'string' && n.text.trim()).map((n) => n.text.trim()),
        links: nodes.filter((n) => n.tag === 'a').map((n) => n.props.href),
    };
};
console.log(JSON.stringify([texts('never', 'all'), texts('idle', 'all'), texts('never', 'archived')]));
"""
    ).replace("TEMPLATE", json.dumps(block))
    script = script.replace("FIRST_BACKUP_DOCS_URL: URL", f"FIRST_BACKUP_DOCS_URL: {json.dumps(FIRST_BACKUP_URL)}")
    empty, backed_up, archived = json.loads(_run_node_output(script))
    assert FIRST_BACKUP_HINT in empty["text"], "an empty install does not say how to start the first backup"
    assert empty["links"] == [FIRST_BACKUP_URL]
    assert backed_up == {"text": ["No chats yet"], "links": []}
    assert archived == {"text": ["No archived chats"], "links": []}
    assert f"const FIRST_BACKUP_DOCS_URL = '{FIRST_BACKUP_URL}'" in html
    for path in sorted(I18N_ROOT.glob("*.json")):
        if path.stem != "languages":
            data = json.loads(path.read_text(encoding="utf-8"))
            assert FIRST_BACKUP_HINT in data and "First backup guide" in data, path.name


def test_label_tables_have_dictionary_entries() -> None:
    """The tables code passes through t(key) at run time have an English entry
    for every label, so a language with the key can translate it."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    en = json.loads(EN.read_text(encoding="utf-8"))
    tables = (
        "CHANGE_PILL_WORDS",
        "CHANGE_KIND_WORDS",
        "MEDIA_TYPE_WORDS",
        "CHAT_PREVIEW_WORDS",
        "DELETED_KIND",
        "STICKER_REASONS",
        "VERSION_MEDIA_WORDS",
        "EXTENDED_MEDIA_CHIP_META",
        "AUDIT_WORDS",
        "ADMIN_TABS",
        "AUDIT_FILTERS",
        "TRANSCRIPT_REASONS",
        "ROLE_WORDS",
        "MAIN_MENU_LABELS",
    )
    missing = []
    for name in tables:
        start = html.index(f"const {name} = ")
        body = html[start : html.index("\n                const ", start + 1)]
        for key, value in re.findall(r"(?:^|[{,\s])(\w+|'\w+'):\s*'([^']+)'", body):
            if key in ("id", "value", "key") or value.startswith("\\u"):
                continue
            if value not in en:
                missing.append((name, value))
    assert not missing, missing


def test_tools_page_text_is_translated_and_links_stay_exact() -> None:
    """Every word on the Tools & discounts page goes through t(); only brand names
    stay as written. The Hostinger code is a parameter, so no dictionary can
    change it, and the affiliate links keep their referral codes."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    page = html[html.index("<template v-else-if=\"mainMenuPage === 'tools'\">") :]
    page = page[: page.index("</template>")]
    visible = re.sub(r"<!--.*?-->", " ", page, flags=re.S)
    visible = re.sub(r"\{\{.*?\}\}", " ", visible, flags=re.S)
    visible = re.sub(r"<[^>]+>", " ", visible)
    words = set(visible.split())
    assert words <= {
        "pCloud",
        "Hostinger",
        "VPS",
        "Railway",
        "Unraid",
        "CashPilot",
        "GitHub",
        "Sponsors",
        "Buy",
        "Me",
        "a",
        "Coffee",
        "geiserx.github.io/referrals",
    }, sorted(words)
    assert not re.search(r'\saria-label="[^"]', page)

    keys = re.findall(r"\bt\('([^']+)'", page)
    assert len(keys) >= 12
    hostinger = next(key for key in keys if key.startswith("A Linux server"))
    assert "{code}" in hostinger and "ZETQINFOOMAB" not in hostinger
    assert "{ code: 'ZETQINFOOMAB' }" in page
    assert "REFERRALCODE=ZETQINFOOMAB" in page
    assert "railway.com?referralCode=QfZlHJ" in page
    assert "partner.pcloud.com/r/159820" in page
    assert "unraid.net/pricing?via=b4de8c" in page

    en = json.loads(EN.read_text(encoding="utf-8"))
    for code in ("ar", "es", "zh-hans", "zh-hant"):
        data = json.loads((I18N_ROOT / f"{code}.json").read_text(encoding="utf-8"))
        for key in keys:
            assert key in en, key
            assert data.get(key) and data[key] != key, f"{code}: {key!r} is not translated"
        assert "{code}" in data[hostinger]
    es = json.loads(ES.read_text(encoding="utf-8"))
    assert es["Tools & discounts"] == "Herramientas y descuentos"
    assert es["Useful tools"] == "Herramientas útiles"


def test_arabic_corrections() -> None:
    ar = json.loads((I18N_ROOT / "ar.json").read_text(encoding="utf-8"))
    # Revoking a token is not cancelling a dialog: the confirm must not read
    # like "Cancel {name}?".
    for key in ("Revoke", "Revoke share token", "Revoke {name}", "Revoked"):
        assert ar[key] != ar["Cancel"] and ar["Cancel"] not in ar[key], key
    assert ar["Revoke"] == "إبطال"
    assert ar["Revoke {name}? The link stops working; the token stays in the list."].startswith("إبطال {name}؟")
    assert ar["Revoked"] == "مُبطَل"
    # An adjective after a proper name takes the article.
    assert ar["Telegram Night"] == "تيليجرام الليلي"
    assert ar["Telegram Day"] == "تيليجرام النهاري"


def test_rtl_keeps_archived_facts_in_order_and_mirrors_direction() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    # Ids and usernames are left-to-right facts: in an RTL page an unisolated
    # "-1001900000001" shows its minus sign at the end and "@name" as "name@".
    assert '<bdi dir="ltr">{{ selectedChat.id }}</bdi>' in html
    assert '<bdi dir="ltr">@{{ selectedChat.username }}</bdi>' in html
    assert "<bdi dir=\"ltr\">{{ senderInfoMessage.sender_id ?? t('Unknown') }}</bdi>" in html
    assert re.search(r'<span dir="auto" class="tg-fact-value[^"]*"[^>]*>\{\{ selectedChat\.description \}\}', html)
    # Bubble tails follow the mirrored rows, so each tail stays on its sender's side.
    assert (
        'html[dir="rtl"] .message-bubble {\n            border-radius: var(--r-tr) var(--r-tl) var(--r-bl) var(--r-br);'
        in html
    )
    incoming = {"left: auto", "right: -8.5px", "transform: scaleX(-1)"}
    outgoing = {"right: auto", "left: -8.5px", "transform: scaleX(-1)"}
    for selector, declarations in (
        ('html[dir="rtl"] .message-row.run-end > .message-bubble.bubble-in::after', incoming),
        ('html[dir="rtl"] .change-row > .change-bubble::after', incoming),
        ('html[dir="rtl"] .message-row.run-end > .message-bubble.bubble-out::after', outgoing),
        ('html[dir="rtl"] .change-row {', {"padding-left: 0", "padding-right: 9px"}),
        # A picture at the top of a bubble takes the bubble's swapped corners.
        (
            'html[dir="rtl"] .message-bubble:not(.bubble-media-only) .media-block.is-edge:first-child {',
            {"border-radius: var(--r-tr) var(--r-tl) 0 0"},
        ),
        # Back arrows and the Archived Chats chevron point the other way.
        ('html[dir="rtl"] .rtl-flip {', {"transform: scaleX(-1)"}),
    ):
        start = html.index(selector)
        body = html[html.index("{", start) + 1 : html.index("}", start)]
        assert {line.strip() for line in body.split(";") if line.strip()} == declarations, selector
    assert 'class="tg-fact-value hit-40 text-start break-all' in html, "the username aligns to the start edge"
    for handler in (
        "closeChatFromHeader()",
        "closeChangesFeed()",
        "navigateBackToChats()",
        "navigateBack()",
        "closePinnedView",
        "showMediaGallery = false",
        "closeInfoPanel",
        "showAdminPanel = false",
    ):
        start = html.index(f'@click="{handler}"')
        svg = html[start : html.index("</svg>", start)]
        assert re.search(r'<svg class="[^"]*\brtl-flip\b', svg), handler
    archived = html.index("{{ t('Archived Chats') }}</h3>")
    assert "rtl-flip" in html[archived : html.index("</svg>", archived)]
