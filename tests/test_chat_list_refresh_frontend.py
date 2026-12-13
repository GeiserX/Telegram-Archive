"""The chat list's archived count and its next-page loader, executed.

The real setup-scope functions are lifted out of the template and run under
node with a stubbed fetch and IntersectionObserver, so these pin behaviour:
the Archived Chats row follows the archive during a session, and a search of
only spaces (which shows the normal list) still loads the next page.
"""

import json
import re

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node
from test_frontend_bootstrap import _setup_slice

PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const computed = getter => ({ get value() { return getter(); } });
const nextTick = fn => Promise.resolve().then(fn);
const WATCHERS = [];
const watch = (source, callback) => { WATCHERS.push({ source, callback }); };
const console = { error: () => {}, log: () => {}, warn: () => {} };
const showToast = () => {};
const isAuthenticated = ref(true);
const chats = ref([]);
const chatsError = ref('');
const chatTotal = ref(0);
const chatOffset = ref(0);
const hasMoreChats = ref(false);
const loadingChats = ref(false);
const loadingMoreChats = ref(false);
const navStack = ref([{ type: 'chatList', filter: 'all' }]);
const currentNav = computed(() => navStack.value[navStack.value.length - 1]);
const searchQuery = ref('');
const searchActive = computed(() => searchQuery.value.trim().length > 0);
const archivedCount = ref(0);
let archivedCountSeq = 0;
const infiniteScrollSentinel = ref({ id: 'first sentinel' });
let infiniteScrollObserver = null;
const OBSERVERS = [];
class IntersectionObserver {
    constructor(callback) { this.callback = callback; this.targets = new Set(); OBSERVERS.push(this); }
    observe(element) { this.targets.add(element); }
    unobserve(element) { this.targets.delete(element); }
    disconnect() { this.targets.clear(); }
}
// Vue swaps the template ref when the sentinel's v-if rebuilds it.
const setSentinel = element => {
    const previous = infiniteScrollSentinel.value;
    infiniteScrollSentinel.value = element;
    for (const { source, callback } of WATCHERS) {
        if (source === infiniteScrollSentinel) callback(element, previous);
    }
};
// Test-controlled server. The count answers later than the list, as it may;
// a test can set the next answer's delay, or null for an answer that never comes.
let MAIN = [];
let ARCHIVED = [];
let FOLDER = [];
let MORE = false;
let COUNT_DELAY = 5;
let LIST_DELAY = 0;
const requests = [];
const later = (ms, value) => ms === null ? new Promise(() => {}) : new Promise(resolve => setTimeout(() => resolve(value), ms));
const fetch = async url => {
    requests.push(url);
    if (url === '/api/archived/count') {
        const count = ARCHIVED.length;
        return later(COUNT_DELAY, { ok: true, status: 200, json: async () => ({ count }) });
    }
    const rows = (url.includes('folder_id=') ? FOLDER : url.includes('archived=true') ? ARCHIVED : MAIN).slice();
    // A fresh array per answer: loadChats keeps the first page and pushes later ones into it.
    return later(LIST_DELAY, { ok: true, status: 200, json: async () => ({ chats: rows, total: rows.length, has_more: MORE }) });
};
const settle = () => new Promise(resolve => setTimeout(resolve, 20));
const countRequests = () => requests.filter(url => url === '/api/archived/count').length;
const pageRequests = offset => requests.filter(url => url.startsWith('/api/chats?') && url.includes(`offset=${offset}&`)).length;
const fail = error => { process.stderr.write(`${error.stack}\\n`); process.exitCode = 1; };
"""


def _infinite_scroll_block(html: str) -> str:
    # setupInfiniteScroll and whatever follows it up to the navigation helpers.
    start = html.index("const setupInfiniteScroll = () =>")
    return html[start : html.index("// v6.2.0: Navigation functions", start)]


def _script(body: str, *, infinite_scroll: bool = False) -> str:
    html = INDEX_HTML.read_text(encoding="utf-8")
    lifted = [
        _extract_const_arrow_function(html, "loadArchivedCount", asynchronous=True),
        _extract_const_arrow_function(html, "loadChats", asynchronous=True),
        _extract_const_arrow_function(html, "loadMoreChats", asynchronous=False),
        _extract_const_arrow_function(html, "folderTab", asynchronous=False),
        # A computed, not an arrow function; the ';' stops the next line parsing as a call.
        _setup_slice(html, "const showArchivedEntry = computed(") + ";",
    ]
    if infinite_scroll:
        lifted.append(_infinite_scroll_block(html) + ";")
    return "\n".join([PRELUDE, *lifted, f"(async () => {{\n{body}\n}})().catch(fail);"])


def test_an_all_chats_reload_refreshes_the_archived_count_both_ways() -> None:
    _run_node(
        _script(
            """
    MAIN = [{ ref: 'Test Chat 1' }]; ARCHIVED = [];
    await loadChats(); await settle();
    assert.equal(archivedCount.value, 0);
    assert.equal(showArchivedEntry.value, false);

    // The last main chat gets archived: the next All Chats reload shows the
    // row beside the empty list, not "No chats yet".
    MAIN = []; ARCHIVED = [{ ref: 'Test Chat 1' }];
    await loadChats(); await settle();
    assert.equal(archivedCount.value, 1, 'count must go up from 0 with the list');
    assert.equal(showArchivedEntry.value, true);

    // Everything is unarchived: the row must go, not lead to an empty list.
    MAIN = [{ ref: 'Test Chat 1' }]; ARCHIVED = [];
    await loadChats(); await settle();
    assert.equal(archivedCount.value, 0, 'count must go back down to 0');
    assert.equal(showArchivedEntry.value, false);
"""
        )
    )


def test_the_archived_view_keeps_its_header_count_true() -> None:
    _run_node(
        _script(
            """
    // The page loaded with two archived chats; both get unarchived, then the
    // viewer opens Archived Chats: the header must not say "2 chats" above
    // "No archived chats".
    archivedCount.value = 2; ARCHIVED = [];
    navStack.value.push({ type: 'chatList', filter: 'archived' });
    const before = countRequests();
    await loadChats();
    assert.equal(archivedCount.value, 0, 'the archived list total is the count');
    assert.equal(countRequests(), before, 'the archived list already carries the count');
"""
        )
    )


def test_a_late_count_answer_cannot_overwrite_a_newer_one() -> None:
    _run_node(
        _script(
            """
    ARCHIVED = [{ ref: 'Test Chat 1' }];
    await loadChats(); await settle();
    assert.equal(archivedCount.value, 1);

    // Two All Chats reloads overlap and everything is unarchived between
    // them; the older count answer arrives last.
    COUNT_DELAY = 30; loadChats();
    ARCHIVED = []; COUNT_DELAY = 5; loadChats();
    await settle(); await settle();
    assert.equal(archivedCount.value, 0, 'the older count answer must not win');

    // The same with the archived list's total: Archived Chats opens (slow),
    // the viewer goes back, a chat is archived meanwhile, and the stale total lands last.
    LIST_DELAY = 30; navStack.value.push({ type: 'chatList', filter: 'archived' }); loadChats();
    navStack.value.pop(); LIST_DELAY = 0;
    ARCHIVED = [{ ref: 'Test Chat 1' }]; loadChats();
    await settle(); await settle();
    assert.equal(archivedCount.value, 1, 'the stale archived total must not win');
"""
        )
    )


def test_a_hanging_count_does_not_hold_the_chat_list() -> None:
    _run_node(
        _script(
            """
    // fetch has no timeout: a count that never answers must not keep the
    // list on its spinner.
    MAIN = [{ ref: 'Test Chat 1' }]; COUNT_DELAY = null;
    const painted = await Promise.race([loadChats().then(() => true), later(100, false)]);
    assert.ok(painted, 'loadChats must not wait for the count');
    assert.equal(loadingChats.value, false);
    assert.deepEqual(chats.value, [{ ref: 'Test Chat 1' }]);
"""
        )
    )


def test_pages_and_folders_do_not_refetch_the_count() -> None:
    _run_node(
        _script(
            """
    MAIN = Array.from({ length: 50 }, (_, i) => ({ ref: `Test Chat ${i}` })); MORE = true;
    await loadChats(); await settle();
    assert.equal(countRequests(), 1);

    await loadChats(true); await settle();
    assert.equal(countRequests(), 1, 'a next page is not a reload');

    navStack.value.push({ type: 'chatList', filter: { folderId: 7 } });
    await loadChats(); await settle();
    assert.equal(countRequests(), 1, 'a folder view has no Archived Chats row');
"""
        )
    )


def test_a_folder_tab_names_its_account() -> None:
    # Folder ids are per account: two accounts can both have folder 2, and
    # each tab must ask for its own. A server without account_id (9.x) still
    # gets the bare folder_id.
    _run_node(
        _script(
            """
    navStack.value.push({ type: 'chatList', filter: { folderId: 2, folderAccountId: 1 } });
    await loadChats(); await settle();
    navStack.value.push({ type: 'chatList', filter: { folderId: 2, folderAccountId: null } });
    await loadChats(); await settle();
    const lists = requests.filter(url => url.startsWith('/api/chats?'));
    assert.ok(lists[0].includes('&folder_id=2&folder_account_id=1'), lists[0]);
    assert.ok(lists[1].includes('&folder_id=2') && !lists[1].includes('folder_account_id'), lists[1]);
    assert.notEqual(folderTab(2, 1), folderTab(2, 2), 'the two tabs need distinct keys');
    assert.equal(folderTab(2, null), folderTab(2, undefined));
"""
        )
    )


def test_a_search_of_only_spaces_still_loads_the_next_page() -> None:
    _run_node(
        _script(
            """
    MAIN = Array.from({ length: 50 }, (_, i) => ({ ref: `Test Chat ${i}` })); MORE = true;
    await loadChats();
    setupInfiniteScroll(); await settle();
    const observer = OBSERVERS[OBSERVERS.length - 1];

    // A real query hides the main list: no next page from either entry.
    searchQuery.value = 'x';
    loadMoreChats(); observer.callback([{ isIntersecting: true }]); await settle();
    assert.equal(pageRequests(50), 0, 'a real search must not page the main list');

    // Spaces only is not a search: the main list shows, so it must page.
    searchQuery.value = '   ';
    observer.callback([{ isIntersecting: true }]); await settle();
    assert.equal(pageRequests(50), 1, 'the observer must load the next page');
    loadMoreChats(); await settle();
    assert.equal(pageRequests(100), 1, 'loadMoreChats must load the next page');
""",
            infinite_scroll=True,
        )
    )


def test_the_observer_follows_a_rebuilt_sentinel() -> None:
    _run_node(
        _script(
            """
    // A sentinel swap before the observer exists must not throw.
    setSentinel({ id: 'early sentinel' });
    MAIN = Array.from({ length: 50 }, (_, i) => ({ ref: `Test Chat ${i}` })); MORE = true;
    await loadChats();
    setupInfiniteScroll(); await settle();
    const observer = OBSERVERS[OBSERVERS.length - 1];
    assert.ok(observer.targets.has(infiniteScrollSentinel.value));

    // A reload or a search removes the sentinel and builds a new element.
    const old = infiniteScrollSentinel.value;
    setSentinel(null);
    const rebuilt = { id: 'rebuilt sentinel' };
    setSentinel(rebuilt);
    assert.ok(observer.targets.has(rebuilt), 'the observer must watch the rebuilt sentinel');
    assert.ok(!observer.targets.has(old), 'the removed sentinel is no longer watched');
""",
            infinite_scroll=True,
        )
    )


def _template_condition(html: str, pattern: str) -> str:
    match = re.search(pattern, html)
    assert match is not None, pattern
    return match.group(1)


def test_the_sentinel_and_the_notification_prompt_follow_the_trimmed_search() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    sentinel = _template_condition(html, r'<div v-if="([^"]*)"\s+ref="infiniteScrollSentinel"')
    prompt = _template_condition(html, r'<div v-if="([^"]*)"\s+class="chat-row notify-prompt')
    # Template scope: refs arrive unwrapped, so the conditions see plain values.
    cases = ["", "   ", "x"]
    script = (
        "const out = [];\n"
        f"for (const q of {json.dumps(cases)}) {{\n"
        "  const searchQuery = q; const searchActive = q.trim().length > 0;\n"
        "  const hasMoreChats = true; const notificationPromptVisible = true; const currentNav = { filter: 'all' };\n"
        f"  out.push([Boolean({sentinel}), Boolean({prompt})]);\n"
        "}\n"
        "require('node:assert/strict').deepEqual(out, [[true, true], [true, true], [false, false]]);\n"
    )
    _run_node(script)
