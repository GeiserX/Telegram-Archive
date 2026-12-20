"""Search result navigation, executed: totals, previous/next and page loading.

The official clients move the counter first and open the hit afterwards. A
click repeated while the next result page is still loading must therefore
advance again, not be swallowed by the page load. These tests run the shipped
navigation functions under node with stubbed pages and check both the counter
and the single scroll/open that belongs to the latest click.
"""

import re

import pytest
from test_frontend_audit_fixes import (
    INDEX_HTML,
    _const_line,
    _extract_const_arrow_function,
    _run_node,
    _search_predicates,
)

# The reader changes no view in these programs: every ticket stays current.
STILL_VIEW = """
const viewTicket = () => ({ current: () => true, pick: (open) => open() });
const startViewJump = () => viewTicket();
"""
_STILL_TICKET = "const viewTicket = () => ({ current: () => true, pick: (open) => open() });\n"

CHAT_PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const messageSearchQuery = ref('');
const messageSearchTotal = ref(500);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchTotalLoading = ref(false);
const messageSearchCountError = ref(false);
const messageSearchIndex = ref(0);
let messageSearchNavSeq = 0;
// The "Deleted only" list: the one mode where row N of the timeline is hit N.
const deletedOnly = ref(true);
const editedOnly = ref(false);
const messages = ref([]);
const hasMore = ref(true);
const loading = ref(false);
const messageHighlight = ref(null);
const scrolled = [];
const scrollToMessage = async (id) => { scrolled.push(id); };
let pageLoads = 0;
const loadMessages = async () => {
    if (loading.value || !hasMore.value) return;
    loading.value = true;
    await new Promise(resolve => setTimeout(resolve, 10));
    const start = messages.value.length;
    const rows = Array.from({ length: 50 }, (_, index) => ({ id: start + index + 1 }));
    messages.value = messages.value.concat(rows);
    pageLoads++;
    if (messages.value.length >= messageSearchTotal.value) hasMore.value = false;
    loading.value = false;
};
"""

GLOBAL_PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const MESSAGE_SEARCH_MAX_OFFSET = 5000;
const messageSearch = ref({
    results: [], loading: false, hasMore: true, total: 60, total_capped: false, index: 0,
});
const searchQuery = ref('lantern');
const filteredChats = ref([{ ref: 'c1' }]);
const searchActiveIndex = ref(-1);
let globalSearchNavSeq = 0;
let pageLoads = 0;
const opened = [];
const openMessageSearchResult = async (row) => { opened.push(row.id); };
const runMessageSearch = async (append = false) => {
    const state = messageSearch.value;
    if (append && (state.loading || !state.hasMore)) return;
    state.loading = true;
    await new Promise(resolve => setTimeout(resolve, 10));
    const start = state.results.length;
    const rows = Array.from({ length: 20 }, (_, index) => ({ id: start + index + 1 }));
    state.results = append ? state.results.concat(rows) : rows;
    state.hasMore = state.results.length < state.total;
    if (!append) state.index = 0;
    pageLoads++;
    state.loading = false;
};
// The reader changes no view here.
const startViewJump = () => ({ current: () => true, pick: (open) => open() });
"""


def _nav_functions(html: str) -> str:
    """``goToSearchResult`` with the bound it clamps to, when the template has one.

    A template without the bound fails on the behaviour, not on the slicing:
    a ``goToSearchResult`` that still calls it throws in node.
    """
    parts = [_STILL_TICKET]
    if "const messageSearchLastIndex = " in html:
        parts.append(_extract_const_arrow_function(html, "messageSearchLastIndex", asynchronous=False))
    parts.append(_extract_const_arrow_function(html, "goToSearchResult", asynchronous=True))
    return "\n".join(parts)


def _functions(html: str, names: tuple[tuple[str, bool], ...]) -> str:
    return "\n".join(
        _extract_const_arrow_function(html, name, asynchronous=asynchronous) for name, asynchronous in names
    )


def _view_epoch(html: str) -> str:
    """The template's view epoch: noteViewPick, viewTicket and startViewJump.

    The program declares ``ref``, ``jumpTarget``, ``stopHoldingJumpTarget``,
    ``heldLink`` and ``holdLink`` itself.
    """
    if "const viewTicket = () =>" not in html:
        # The template before the epoch: its own counters, so a test runs there
        # and fails on its assertion, not on a missing name.
        return (
            "\nlet viewPickSeq = 0;\nlet viewEpoch = 0;\nlet pendingLink = null;\nlet linkPicking = false;\n"
            + _functions(html, (("noteViewPick", False), ("asLinkPick", False)))
            + "\n"
        )
    return (
        "\nlet viewEpoch = 0;\nlet jumpPicking = false;\n"
        + _functions(html, (("noteViewPick", False), ("viewTicket", False), ("startViewJump", False)))
        + "\n"
    )


def test_chat_search_counter_advances_before_the_page_catches_up() -> None:
    """Fifty-five fast Next clicks end on hit 56, not on whatever page returns first."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        CHAT_PRELUDE
        + _search_predicates(html)
        + "\n"
        + _functions(html, (("loadMoreMessages", False), ("waitForMessagesIdle", True)))
        + "\n"
        + _nav_functions(html)
        + """
(async () => {
    messageSearchTotalLoading.value = true;
    await goToSearchResult(9);
    assert.equal(messageSearchIndex.value, 0);
    messageSearchTotalLoading.value = false;

    const clicks = [];
    for (let index = 0; index < 55; index++) {
        clicks.push(goToSearchResult(messageSearchIndex.value + 1));
    }
    await Promise.all(clicks);
    await new Promise(resolve => setTimeout(resolve, 30));

    assert.equal(messageSearchIndex.value, 55);
    assert.equal(pageLoads, 2);
    assert.deepEqual(scrolled, [56]);
})();
"""
    )
    _run_node(script)


def test_sidebar_messages_counter_advances_before_the_page_catches_up() -> None:
    """The same rule for the cross-chat list, whose pages are 20 hits."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        GLOBAL_PRELUDE
        + _functions(html, (("openGlobalMessageAt", True),))
        + """
(async () => {
    const clicks = [];
    for (let index = 0; index < 55; index++) {
        clicks.push(openGlobalMessageAt(messageSearch.value.index + 1));
    }
    await Promise.all(clicks);
    await new Promise(resolve => setTimeout(resolve, 30));

    assert.equal(messageSearch.value.index, 55);
    assert.equal(pageLoads, 3);
    assert.equal(messageSearch.value.results.length, 60);
    assert.deepEqual(opened, [56]);

    const before = messageSearch.value.index;
    messageSearch.value.total = 6000;
    await openGlobalMessageAt(5200);
    assert.equal(messageSearch.value.index, before);
})();
"""
    )
    _run_node(script)


def test_chat_row_click_selects_that_result() -> None:
    """The filtered message list is the result list: choosing row N sets the counter."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('needle');
const deletedOnly = ref(true);
const editedOnly = ref(false);
const chatSearchHits = ref([]);
const messages = ref([{ id: 11 }, { id: 12 }, { id: 13 }]);
let messageSearchNavSeq = 0;
const messageSearchIndex = ref(0);
const messageHighlight = ref(null);
const showInfoPanel = ref(false);
const selectedMessage = ref(null);
globalThis.window = { getSelection: () => null };
"""
        + _search_predicates(html)
        + "\n"
        + _extract_const_arrow_function(html, "selectMessage", asynchronous=False)
        + """
const plainClick = { target: { closest: () => null } };
selectMessage(messages.value[2], plainClick);
assert.equal(messageSearchIndex.value, 2);
assert.deepEqual(messageHighlight.value, { query: 'needle', messageId: 13 });
assert.equal(messageSearchNavSeq, 1);
assert.equal(selectedMessage.value, null, 'the info panel stays closed');

showInfoPanel.value = true;
selectMessage(messages.value[1], plainClick);
assert.equal(selectedMessage.value.id, 12);

const before = messageSearchIndex.value;
selectMessage(messages.value[0], { target: { closest: selector => selector.includes('button') ? {} : null } });
assert.equal(messageSearchIndex.value, before, 'a click on an inner control is not a result choice');

// Chat mode: the whole timeline is shown; only a click on a hit moves the counter.
deletedOnly.value = false;
showInfoPanel.value = false;
chatSearchHits.value = [{ id: 13 }, { id: 11 }];
messageSearchIndex.value = 0;
selectMessage({ id: 12 }, plainClick);
assert.equal(messageSearchIndex.value, 0, 'a message that is not a hit leaves the counter alone');
selectMessage({ id: 11 }, plainClick);
assert.equal(messageSearchIndex.value, 1);
assert.deepEqual(messageHighlight.value, { query: 'needle', messageId: null });
"""
    )
    _run_node(script)


def test_chat_show_as_list_toggles_and_selecting_a_row_navigates() -> None:
    """Android's Show as List is a dedicated list: selecting a row is not a media click."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('needle');
const deletedOnly = ref(false);
const editedOnly = ref(false);
// Chat mode: the list shows the hit pages, not the timeline.
const chatSearchHits = ref([{ id: 11 }, { id: 12 }, { id: 13 }]);
const chatSearchListRows = { get value() { return messageFilterOn() ? messages.value : chatSearchHits.value; } };
const chatSearchTag = ref(null);
const chatSearchTagTab = ref('chat');
const chatSearchScopeIsCrossChat = () => !!chatSearchTag.value && chatSearchTagTab.value !== 'chat';
const messageSearchTotal = ref(3);
const messageSearchTotalLoading = ref(false);
const chatSearchListOpen = ref(false);
const chatSearchOpen = ref(false);
const messages = ref([{ id: 11 }, { id: 12 }, { id: 13 }]);
const loading = ref(false);
let messageSearchNavSeq = 0;
const scrolled = [];
const chatSearchHitsError = ref(false);
const focused = [];
const chatSearchResults = ref({
    scrollTo: options => scrolled.push(options && options.top),
    querySelector: () => ({ focus: () => focused.push('result') }),
});
const nextTick = async () => {};
let timelineLoads = 0;
let hitPageLoads = 0;
const loadMessages = async () => { timelineLoads++; };
const loadChatSearchHitsPage = async () => { hitPageLoads++; };
const jumps = [];
const goToSearchResult = async index => { jumps.push(index); };
"""
        + _search_predicates(html)
        + "\n"
        + _extract_const_arrow_function(html, "toggleChatSearchList", asynchronous=True)
        + "\n"
        + _extract_const_arrow_function(html, "selectChatSearchListResult", asynchronous=True)
        + """
(async () => {
    await toggleChatSearchList();
    assert.equal(chatSearchListOpen.value, true);
    assert.equal(hitPageLoads + timelineLoads, 0, 'the first page is already loaded');
    assert.deepEqual(scrolled, [0]);
    assert.deepEqual(focused, ['result']);

    await toggleChatSearchList();
    assert.equal(chatSearchListOpen.value, false);

    messageSearchTotalLoading.value = true;
    await toggleChatSearchList();
    assert.equal(chatSearchListOpen.value, false, 'no list while the count is still loading');

    messageSearchTotalLoading.value = false;
    chatSearchListOpen.value = true;
    await selectChatSearchListResult(2);
    assert.equal(chatSearchListOpen.value, false);
    assert.deepEqual(jumps, [2]);

    // Opened with no hits loaded yet, the list loads the hit page, not the timeline.
    chatSearchHits.value = [];
    await toggleChatSearchList();
    assert.equal(chatSearchListOpen.value, true);
    assert.equal(hitPageLoads, 1);
    assert.equal(timelineLoads, 0);
})();
"""
    )
    _run_node(script)


def test_search_list_makes_the_covered_timeline_inert() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    timeline = re.search(r'<div ref="messagesContainer"[^>]*>', html)
    assert timeline
    assert ':inert="chatSearchPanelOn() && chatSearchListOpen && !showMediaGallery && !showPinnedOnly"' in timeline[0]


def test_text_search_dispatches_to_chat_context_not_a_filtered_list() -> None:
    """Android chat mode keeps the timeline; only deleted/edited still filter it."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('needle');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const messageFilterOn = () => deletedOnly.value || editedOnly.value;
const messageSearchActive = () => !!messageSearchQuery.value.trim();
const calls = [];
const searchFilteredMessages = async () => { calls.push('filtered'); };
const startChatSearch = async () => { calls.push('chat'); };
const clearChatSearchView = async () => { calls.push('clear'); };
"""
        + _extract_const_arrow_function(html, "searchMessages", asynchronous=True)
        + """
(async () => {
    await searchMessages();
    assert.deepEqual(calls, ['chat']);

    deletedOnly.value = true;
    await searchMessages();
    assert.deepEqual(calls, ['chat', 'filtered']);

    deletedOnly.value = false;
    messageSearchQuery.value = '   ';
    await searchMessages();
    assert.deepEqual(calls, ['chat', 'filtered', 'clear']);
})();
"""
    )
    _run_node(script)


def test_chat_search_loads_the_selected_hit_in_its_real_context() -> None:
    """The hit list is navigation data; the pane keeps the surrounding chat."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('needle');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const messageFilterOn = () => deletedOnly.value || editedOnly.value;
const messageSearchActive = () => !!messageSearchQuery.value;
const chatSearchPanelOn = () => messageSearchActive() || messageFilterOn();
const messageSearchTotal = ref(100);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchTotalLoading = ref(false);
const messageSearchIndex = ref(0);
let messageSearchNavSeq = 0;
let chatSearchHitsSeq = 0;
const chatSearchHitsLoading = ref(false);
const chatSearchHitsHasMore = ref(false);
const chatSearchHits = ref(Array.from({ length: 60 }, (_, index) => ({ id: 100 + index })));
const messages = ref([]);
const messageHighlight = ref(null);
const chatSearchTag = ref(null);
const hasMore = ref(false);
const hasMoreNewer = ref(false);
const loading = ref(false);
const loadingNewer = ref(false);
const loadMoreMessages = async () => {};
const loadNewerMessages = async () => {};
const waitForMessagesIdle = async () => {};
const waitForNewerIdle = async () => {};
const contexts = [];
const scrolls = [];
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async id => { contexts.push(id); };
const scrollToMessage = async (id, instant) => { scrolls.push([id, instant]); };
"""
        + _nav_functions(html)
        + """
(async () => {
    await goToSearchResult(10);
    assert.equal(messageSearchIndex.value, 10);
    assert.deepEqual(contexts, [110], 'loads around the hit, not 50 filter pages');
    assert.deepEqual(scrolls, [[110, true]]);
    assert.deepEqual(messageHighlight.value, { query: 'needle', messageId: null });
})();
"""
    )
    _run_node(script)


def test_chat_up_goes_to_the_older_hit_and_down_to_the_newer_one() -> None:
    """Official direction: the up control increments the position, down decrements it."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index('class="chat-search-nav-buttons"')
    block = html[start : html.index("</div>", start)]
    up, down = block.split('<button type="button" class="chat-search-nav-button"', 2)[1:]
    assert '@click="searchResultNext"' in up
    assert "messageSearchIndex >= messageSearchLastIndex()" in up
    assert '@click="searchResultPrev"' in down
    assert "messageSearchIndex <= 0" in down


def test_chat_search_loads_the_next_message_page_before_replacing_the_window() -> None:
    """An older hit one page away extends the timeline; it does not swap the window."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('needle');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const messageFilterOn = () => deletedOnly.value || editedOnly.value;
const messageSearchActive = () => !!messageSearchQuery.value;
const chatSearchPanelOn = () => messageSearchActive() || messageFilterOn();
const messageSearchTotal = ref(100);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchTotalLoading = ref(false);
const messageSearchIndex = ref(9);
let messageSearchNavSeq = 0;
let chatSearchHitsSeq = 0;
const chatSearchHitsLoading = ref(false);
const chatSearchHitsHasMore = ref(false);
const chatSearchHits = ref(Array.from({ length: 60 }, (_, index) => ({ id: 100 + index })));
const messages = ref([{ id: 150 }]);
const messageHighlight = ref(null);
const chatSearchTag = ref(null);
const hasMore = ref(true);
const hasMoreNewer = ref(false);
const loading = ref(false);
const loadingNewer = ref(false);
let pageLoads = 0;
const loadMoreMessages = async () => {
    if (loading.value) return;
    loading.value = true;
    await new Promise(resolve => setTimeout(resolve, 5));
    messages.value = messages.value.concat([{ id: 120 }, { id: 110 }]);
    pageLoads++;
    loading.value = false;
    hasMore.value = false;
};
const loadNewerMessages = async () => {};
const waitForMessagesIdle = async () => { while (loading.value) await new Promise(r => setTimeout(r, 2)); };
const waitForNewerIdle = async () => {};
let contextLoads = 0;
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async () => { contextLoads++; };
const scrolls = [];
const scrollToMessage = async (id, instant) => { scrolls.push([id, instant]); };
"""
        + _nav_functions(html)
        + """
(async () => {
    await goToSearchResult(10);
    assert.equal(pageLoads, 1);
    assert.equal(contextLoads, 0, 'the window is extended, not replaced');
    assert.deepEqual(scrolls, [[110, undefined]]);
    assert.equal(messageSearchIndex.value, 10);
})();
"""
    )
    _run_node(script)


def test_tag_tabs_switch_the_searched_scope_in_list_mode() -> None:
    """This Chat / My Messages / All Chats reload that scope as a result list."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const chatSearchTag = ref('#tag');
const chatSearchTagTab = ref('chat');
const chatSearchOpen = ref(false);
const chatSearchListOpen = ref(false);
const selectedChat = ref({ ref: 'c1' });
const messageHighlight = ref({ query: 'stale', messageId: null });
let messageSearchNavSeq = 0;
let chatSearchHitsSeq = 0;
let chatSearchHitsOffset = 0;
const chatSearchTagTruncated = ref(false);
const messageSearchIndex = ref(9);
const messageSearchTotal = ref(100);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchCountError = ref(false);
const messageSearchTotalLoading = ref(false);
const chatSearchHits = ref([{ id: 1 }]);
const chatSearchHitsHasMore = ref(false);
const chatSearchHitsLoading = ref(false);
const chatSearchHitsError = ref(false);
const loads = [];
const loadChatSearchHitsPage = async seq => { loads.push(seq); };
"""
        + _extract_const_arrow_function(html, "setChatSearchTagTab", asynchronous=True)
        + """
(async () => {
    await setChatSearchTagTab('all');
    assert.equal(chatSearchTagTab.value, 'all');
    assert.equal(chatSearchListOpen.value, true);
    assert.equal(chatSearchOpen.value, true);
    assert.equal(messageSearchTotalLoading.value, true);
    assert.deepEqual(loads.map(seq => seq > 0), [true]);

    const seq = chatSearchHitsSeq;
    await setChatSearchTagTab('mine');
    assert.equal(chatSearchTagTab.value, 'mine');
    assert.ok(chatSearchHitsSeq > seq);
})();
"""
    )
    _run_node(script)


def test_the_android_search_surfaces_are_present() -> None:
    """The panel, the counter, the list toggle and the tag scopes ship together."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    for marker in (
        "SearchResultNav",
        "search-result-nav",
        "search-result-label",
        "messageSearchTotalLoading",
        "messageSearchCountError",
        "searchResultPrev",
        "searchResultNext",
        "chat-search-panel",
        "chat-search-list-toggle",
        "chat-search-results-overlay",
        "chat-search-nav-buttons",
        "chatSearchListOpen",
        "toggleChatSearchList",
        "selectChatSearchListResult",
        "searchFilteredMessages",
        "startChatSearch",
        "loadChatSearchHitsPage",
        "chatSearchHits",
        "messageSearchActive",
        "chatSearchListRows",
        "Show as List",
        "Show as Chat",
        "globalSearchPrev",
        "globalSearchNext",
        "openChatTagSearch",
        "chatSearchTag",
        "chatSearchTagTab",
        "chatSearchTagTabs",
        "tag-search-tabs",
        "scope: tab",
        "setChatSearchTagTab",
        "chatSearchListTitle",
        "lastReachable",
        "globalSearchLastIndex",
        "/messages/search-count",
    ):
        assert marker in html, marker


def test_chat_mode_rapid_clicks_walk_the_hit_pages() -> None:
    """Chat mode: fast clicks stack on the counter, load hit pages, and open only the last hit."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('needle');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const messageSearchTotal = ref(500);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchTotalLoading = ref(false);
const messageSearchIndex = ref(0);
let messageSearchNavSeq = 0;
const chatSearchHits = ref(Array.from({ length: 50 }, (_, index) => ({ id: 1000 - index })));
const chatSearchHitsHasMore = ref(true);
const chatSearchHitsLoading = ref(false);
let hitPages = 0;
const loadChatSearchHitsPage = async () => {
    chatSearchHitsLoading.value = true;
    await new Promise(resolve => setTimeout(resolve, 10));
    const start = chatSearchHits.value.length;
    chatSearchHits.value = chatSearchHits.value.concat(
        Array.from({ length: 50 }, (_, index) => ({ id: 1000 - start - index })));
    hitPages++;
    chatSearchHitsLoading.value = false;
};
// Every hit is already in the timeline, so the walk ends in a plain scroll.
const messages = { get value() { return chatSearchHits.value; } };
const messageHighlight = ref(null);
const chatSearchTag = ref(null);
const hasMore = ref(false);
const hasMoreNewer = ref(false);
const loading = ref(false);
const loadingNewer = ref(false);
const loadMoreMessages = async () => {};
const loadNewerMessages = async () => {};
const waitForMessagesIdle = async () => {};
const waitForNewerIdle = async () => {};
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async () => { throw new Error('no window swap expected'); };
const scrolled = [];
const scrollToMessage = async (id) => { scrolled.push(id); };
"""
        + _search_predicates(html)
        + "\n"
        + _nav_functions(html)
        + """
(async () => {
    const clicks = [];
    for (let index = 0; index < 55; index++) clicks.push(goToSearchResult(messageSearchIndex.value + 1));
    await Promise.all(clicks);
    assert.equal(messageSearchIndex.value, 55);
    assert.equal(hitPages, 1, 'one hit page, not one per click');
    // Hits 2-50 are loaded and scroll at once; of the clicks that waited for
    // page two, only the latest scrolls.
    assert.equal(scrolled.length, 50);
    assert.deepEqual(scrolled.slice(-2), [1000 - 49, 1000 - 55]);
    assert.deepEqual(messageHighlight.value, { query: 'needle', messageId: null });
})();
"""
    )
    _run_node(script)


TIMELINE_RESET_PRELUDE = """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('lantern');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const messageSearchTotal = ref(160);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchIndex = ref(155);
const messageHighlight = ref({ query: 'lantern', messageId: null });
const selectedMessage = ref(null);
const previewFallback = ref({});
const page = ref(3);
const hasMore = ref(false);
let oldestMessageCursor = 'x';
let loadFailureStreak = 0;
const messagesLoadError = ref(false);
const hasMoreNewer = ref(true);
const loadingNewer = ref(false);
const newerLoadError = ref('');
let newestMessageId = 5;
let newerLoadRequestSeq = 0;
const resetCalendarAvailability = () => {};
const viewingPinnedWindow = ref(true);
const resetPendingMediaNotice = () => {};
const messageWindowIsContiguous = ref(true);
const unseenMessageCount = ref(0);
const showScrollToBottom = ref(true);
let chatVersion = 0;
const loading = ref(false);
const messages = ref([{ id: 9 }]);
const loadMessages = async () => { messages.value = [{ id: 1 }, { id: 2 }]; };
const nextTick = async () => {};
const setupMessagesScrollObserver = () => {};
const startMessageRefresh = () => {};
const scrollToBottom = () => {};
"""


def test_scroll_to_latest_keeps_the_search_counter_and_its_marks() -> None:
    """Back to the newest messages from a far hit: the search is still open, so "156 of 160" stays."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        TIMELINE_RESET_PRELUDE
        + _search_predicates(html)
        + "\n"
        + _extract_const_arrow_function(html, "resetMessagePagination", asynchronous=False)
        + "\n"
        + _extract_const_arrow_function(html, "scrollToLatest", asynchronous=True)
        + """
(async () => {
    await scrollToLatest();
    assert.equal(viewingPinnedWindow.value, false, 'the live tail was reloaded');
    assert.equal(messageSearchTotal.value, 160);
    assert.equal(messageSearchIndex.value, 155);
    assert.deepEqual(messageHighlight.value, { query: 'lantern', messageId: null });

    // Without an open search the reset still drops every emphasis.
    messageSearchQuery.value = '';
    messageHighlight.value = { query: 'x', messageId: 4 };
    resetMessagePagination();
    assert.equal(messageHighlight.value, null);
})();
"""
    )
    _run_node(script)


def test_chat_switch_clears_the_tag_scope_and_the_counter() -> None:
    """Another chat opens without the last chat's hashtag tabs, hits or "N of M"."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    watcher = html[html.index("watch(() => [selectedChat.value?.ref, selectedPaneTopic.value?.id]") :]
    watcher = watcher[: watcher.index("})")]
    assert "resetChatSearchState()" in watcher
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
let chatSearchHitsSeq = 4;
let chatSearchHitsOffset = 1;
const chatSearchTagTruncated = ref(true);
let messageSearchNavSeq = 4;
let messageSearchCountSeq = 4;
const chatSearchHits = ref([{ id: 1 }]);
const chatSearchHitsHasMore = ref(true);
const chatSearchHitsLoading = ref(true);
const chatSearchHitsError = ref(false);
const chatSearchTag = ref('#trailnotes');
const chatSearchTagTab = ref('all');
const chatSearchListOpen = ref(true);
const messageSearchIndex = ref(3);
const messageSearchTotal = ref(214);
const messageSearchTotalCapped = ref(true);
const messageSearchTotalFromHits = ref(true);
const messageSearchCountError = ref(true);
const messageSearchTotalLoading = ref(true);
"""
        + _extract_const_arrow_function(html, "resetChatSearchState", asynchronous=False)
        + """
resetChatSearchState();
assert.equal(chatSearchTag.value, null);
assert.equal(chatSearchTagTab.value, 'chat');
assert.equal(chatSearchListOpen.value, false);
assert.deepEqual(chatSearchHits.value, []);
assert.equal(chatSearchHitsOffset, 0);
assert.equal(chatSearchTagTruncated.value, false);
assert.equal(chatSearchHitsHasMore.value, false);
assert.equal(chatSearchHitsLoading.value, false);
assert.equal(messageSearchIndex.value, 0);
assert.equal(messageSearchTotal.value, 0);
assert.equal(messageSearchTotalCapped.value, false);
assert.equal(messageSearchCountError.value, false);
assert.equal(messageSearchTotalFromHits.value, false);
assert.equal(messageSearchTotalLoading.value, false);
assert.ok(chatSearchHitsSeq > 4 && messageSearchNavSeq > 4 && messageSearchCountSeq > 4,
    'answers still in flight for the old chat are dropped');
"""
    )
    _run_node(script)


def test_a_failed_count_falls_back_to_the_loaded_hits() -> None:
    """The count is an extra: when it fails, the loaded hits stay walkable as "50+"."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const selectedChat = ref({ ref: 'c1' });
const messageSearchQuery = ref('lantern');
const deletedOnly = ref(false);
const editedOnly = ref(false);
let chatSearchHitsSeq = 0;
let chatSearchHitsOffset = 0;
const chatSearchTagTruncated = ref(false);
let messageSearchNavSeq = 0;
const messageSearchIndex = ref(0);
const messageSearchTotal = ref(0);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchCountError = ref(false);
const messageSearchTotalLoading = ref(false);
const chatSearchHits = ref([]);
const chatSearchHitsHasMore = ref(false);
const chatSearchHitsLoading = ref(false);
const chatSearchHitsError = ref(false);
const messageHighlight = ref(null);
const chatSearchTag = ref(null);
const chatSearchTagTab = ref('chat');
const chatSearchListOpen = ref(false);
const chatSearchTagForQuery = () => null;
const loadMessageSearchTotal = async () => {
    messageSearchTotalLoading.value = false;
    messageSearchCountError.value = true;
};
const loadChatSearchHitsPage = async () => {
    chatSearchHits.value = Array.from({ length: 50 }, (_, index) => ({ id: 500 - index }));
    chatSearchHitsHasMore.value = true;
};
const jumps = [];
const goToSearchResult = async index => { jumps.push([index, messageSearchTotal.value]); };
"""
        + _search_predicates(html)
        + "\nconst noteViewPick = () => {};\n"
        + _STILL_TICKET
        + _extract_const_arrow_function(html, "startChatSearch", asynchronous=True)
        + """
(async () => {
    await startChatSearch();
    assert.equal(messageSearchCountError.value, false);
    assert.equal(messageSearchTotal.value, 50);
    assert.equal(messageSearchTotalCapped.value, true, 'shown as 50+');
    assert.equal(messageSearchTotalFromHits.value, true, 'later hit pages grow the total');
    assert.deepEqual(jumps, [[0, 50]], 'the first hit opens');
})();
"""
    )
    _run_node(script)


def test_a_text_search_unfolds_its_hits_only() -> None:
    """The whole timeline stays on screen, so the deletions that are not hits stay folded."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const messageSearchQuery = ref('lantern');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const chatSearchHits = ref([{ id: 2 }]);
const openDeletedMessages = ref({});
const selectedChat = ref({ id: 77 });
const deletedFoldable = msg => !!msg.is_deleted;
"""
        + _search_predicates(html)
        + "\n"
        + "\n".join(
            _const_line(html, name) for name in ("deletedKey", "isDeletedOpen", "isChatSearchHit", "isDeletedFolded")
        )
        + """
assert.equal(isDeletedFolded({ id: 2, is_deleted: 1 }), false, 'a deleted hit is shown');
assert.equal(isDeletedFolded({ id: 3, is_deleted: 1 }), true, 'a deleted non-hit stays folded');
messageSearchQuery.value = '';
assert.equal(isDeletedFolded({ id: 2, is_deleted: 1 }), true, 'no search, no unfolding');
deletedOnly.value = true;
assert.equal(isDeletedFolded({ id: 3, is_deleted: 1 }), false, 'the Deleted only list shows every row');
"""
    )
    _run_node(script)


def test_sidebar_walk_stops_when_the_query_changes() -> None:
    """A Next still loading its page must not page or open the new query's results."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        GLOBAL_PRELUDE
        + _functions(html, (("openGlobalMessageAt", True),))
        + """
(async () => {
    messageSearch.value.results = Array.from({ length: 20 }, (_, index) => ({ id: index + 1 }));
    messageSearch.value.index = 19;
    const walk = openGlobalMessageAt(20);
    // The reader types a new query while page two is loading.
    searchQuery.value = 'campfire';
    await runMessageSearch(false);
    await walk;
    await new Promise(resolve => setTimeout(resolve, 30));
    assert.deepEqual(opened, [], 'no hit of the new query opens unasked');
    assert.equal(messageSearch.value.results.length, 20, 'the new query is not paged');
    assert.equal(messageSearch.value.index, 0);
})();
"""
    )
    _run_node(script)


def test_sidebar_keeps_the_first_page_total_when_later_pages_answer_null() -> None:
    """The server counts on the first page only; an appended page must not zero "N of M"."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const MESSAGE_SEARCH_MAX_OFFSET = 5000;
const searchQuery = ref('lantern');
const messageSearch = ref({ results: [], loading: false, hasMore: true, error: '', truncated: false,
    indexed: true, total: 0, total_capped: false, index: 0 });
let searchGeneration = 0;
const isAuthenticated = ref(true);
const nextTick = async () => {};
const observeMessageSearchSentinel = () => {};
globalThis.fetch = async (url) => {
    const offset = Number(new URL(url, 'http://viewer').searchParams.get('offset'));
    const rows = Array.from({ length: 20 }, (_, index) => ({ id: offset + index + 1 }));
    const body = offset === 0
        ? { results: rows, has_more: true, indexed: true, total: 189, total_capped: false }
        : { results: rows, has_more: true, indexed: true, total: null, total_capped: null };
    return { ok: true, status: 200, json: async () => body };
};
"""
        + _extract_const_arrow_function(html, "runMessageSearch", asynchronous=True)
        + """
(async () => {
    await runMessageSearch(false);
    assert.equal(messageSearch.value.total, 189);
    await runMessageSearch(true);
    assert.equal(messageSearch.value.results.length, 40);
    assert.equal(messageSearch.value.total, 189);
    assert.equal(messageSearch.value.total_capped, false);
})();
"""
    )
    _run_node(script)


def test_the_list_rows_follow_the_chat_query_and_mark_the_current_hit() -> None:
    """Template refs are unwrapped: `.value` there is undefined and fell back to the sidebar query."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index('class="chat-search-results-overlay"')
    block = html[start : html.index("</div>", html.index('class="chat-search-results-list"', start))]
    assert "searchSnippetHtml(chatSearchRowText(msg), messageSearchQuery)" in block
    assert "messageSearchQuery.value" not in block
    assert "'is-active': !chatSearchScopeIsCrossChat() && index === messageSearchIndex" in block


def test_tag_rows_never_name_an_unnamed_sender_deleted_account() -> None:
    """The tag API returns no sender id or user name: an unnamed sender is blank, as the old tag dialog showed."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const chatSearchTag = ref('#trailnotes');
const chatSearchTagTab = ref('chat');
const chatSearchScopeIsCrossChat = () => !!chatSearchTag.value && chatSearchTagTab.value !== 'chat';
const getSenderName = msg => msg.sender_name || 'Deleted Account';
"""
        + _extract_const_arrow_function(html, "chatSearchListTitle", asynchronous=False)
        + """
assert.equal(chatSearchListTitle({ sender_name: null }), '');
assert.equal(chatSearchListTitle({ sender_name: 'Juniper Vale' }), 'Juniper Vale');
chatSearchTag.value = null;
assert.equal(chatSearchListTitle({ sender_name: null }), 'Deleted Account', 'text search rows keep the timeline name');
"""
    )
    _run_node(script)


def test_scroll_to_latest_sits_above_the_search_panel() -> None:
    """The panel (44px) and the up/down column (56px + 88px) covered the button; it moves above both."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    button = html[html.index('@click="scrollToLatest"') :]
    button = button[: button.index(">")]
    assert "'is-above-search': chatSearchPanelOn() && !showMediaGallery && !showPinnedOnly" in button
    rule = re.search(r"\.scroll-to-bottom-btn\.is-above-search \{([^}]*)\}", html)
    assert rule, "the lifted position is styled"
    bottom = int(re.search(r"bottom:\s*(\d+)px", rule.group(1)).group(1))
    nav = re.search(r"\.chat-search-nav-buttons \{([^}]*)\}", html).group(1)
    nav_bottom = int(re.search(r"bottom:\s*(\d+)px", nav).group(1))
    assert bottom >= nav_bottom + 2 * 40 + 8, (bottom, nav_bottom)
    # Declared after the playbar rule, which has the same specificity.
    assert html.index(".scroll-to-bottom-btn.is-above-search {") > html.index(
        ".audio-player-open .scroll-to-bottom-btn {"
    )


# The count answered 500, so the panel walks the loaded hits: 50 of the 160
# this chat holds, shown as "50+". The hit pages come from the real loader.
FALLBACK_PRELUDE = """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const hidePendingMedia = ref(false);
const hideServiceMessages = ref(false);
const selectedChat = ref({ ref: 'c1' });
const messageSearchQuery = ref('lantern');
const deletedOnly = ref(false);
const editedOnly = ref(false);
let chatSearchHitsSeq = 1;
let chatSearchHitsOffset = 50;
let messageSearchNavSeq = 0;
const chatSearchTag = ref(null);
const chatSearchTagTab = ref('chat');
const chatSearchHits = ref(Array.from({ length: 50 }, (_, index) => ({ id: 1000 - index })));
const chatSearchHitsHasMore = ref(true);
const chatSearchHitsLoading = ref(false);
const chatSearchHitsError = ref(false);
const messageSearchIndex = ref(0);
const messageSearchTotal = ref(50);
const messageSearchTotalCapped = ref(true);
const messageSearchTotalLoading = ref(false);
const messageSearchCountError = ref(false);
const messageSearchTotalFromHits = ref(true);
const activeTopicId = () => null;
const fetched = [];
globalThis.fetch = async (url) => {
    const offset = Number(new URL(url, 'http://viewer').searchParams.get('offset'));
    fetched.push(offset);
    const size = Math.max(0, Math.min(50, 160 - offset));
    const rows = Array.from({ length: size }, (_, index) => ({ id: 1000 - offset - index }));
    return { ok: true, status: 200, json: async () => rows };
};
// Every hit is already in the timeline, so opening one is a plain scroll.
const messages = { get value() { return chatSearchHits.value; } };
const messageHighlight = ref(null);
const hasMore = ref(false);
const hasMoreNewer = ref(false);
const loading = ref(false);
const loadingNewer = ref(false);
const loadMoreMessages = async () => {};
const loadNewerMessages = async () => {};
const waitForMessagesIdle = async () => {};
const waitForNewerIdle = async () => {};
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async () => { throw new Error('no window swap expected'); };
const scrolled = [];
const scrollToMessage = async (id) => { scrolled.push(id); };
"""


def _fallback_script(html: str, body: str) -> str:
    return (
        FALLBACK_PRELUDE
        + _search_predicates(html)
        + "\n"
        + _extract_const_arrow_function(html, "loadChatSearchHitsPage", asynchronous=True)
        + "\n"
        + _nav_functions(html)
        + body
    )


def test_without_a_count_load_more_grows_the_total_until_the_last_page() -> None:
    """Show as List's Load more keeps going past the first page, and the "+" goes on the last one."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = _fallback_script(
        html,
        """
(async () => {
    const seen = [];
    while (chatSearchHitsHasMore.value) {
        await loadChatSearchHitsPage();
        seen.push([chatSearchHits.value.length, messageSearchTotal.value, messageSearchTotalCapped.value]);
    }
    assert.deepEqual(seen, [[100, 100, true], [150, 150, true], [160, 160, false]]);
    assert.deepEqual(fetched, [50, 100, 150]);
    assert.equal(await loadChatSearchHitsPage(), false, 'no request after the last page');
    assert.deepEqual(fetched, [50, 100, 150]);
})();
""",
    )
    _run_node(script)


def test_without_a_count_the_arrows_and_rows_reach_every_hit() -> None:
    """The step past the loaded hits loads the next page; rows 51 and 101 open their own hits."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = _fallback_script(
        html,
        """
(async () => {
    // The older-hit arrow on hit 50 of "50+".
    messageSearchIndex.value = 49;
    await goToSearchResult(50);
    assert.equal(messageSearchIndex.value, 50);
    assert.equal(scrolled.at(-1), 1000 - 50, 'hit 51 opens');
    assert.equal(messageSearchTotal.value, 100);
    // A list row on the third page, after Load more.
    await loadChatSearchHitsPage();
    await goToSearchResult(100);
    assert.equal(messageSearchIndex.value, 100);
    assert.equal(scrolled.at(-1), 1000 - 100, 'row 101 opens hit 101');
    // Step to the oldest hit, and once more: the walk stops on hit 160.
    for (let step = 0; step < 70; step++) await goToSearchResult(messageSearchIndex.value + 1);
    assert.equal(messageSearchIndex.value, 159);
    assert.equal(scrolled.at(-1), 1000 - 159);
    assert.equal(messageSearchTotal.value, 160);
    assert.equal(messageSearchTotalCapped.value, false, 'the "+" goes with the last page');
    assert.equal(chatSearchHitsHasMore.value, false);
    assert.deepEqual(fetched, [50, 100, 150]);
})();
""",
    )
    _run_node(script)


def test_empty_terminal_hit_page_lowers_the_navigation_bound() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _fallback_script(
            html,
            """
(async () => {
    messageSearchTotalFromHits.value = false;
    messageSearchTotalCapped.value = false;
    messageSearchTotal.value = 51;
    messageSearchIndex.value = 49;
    fetch = async () => ({ ok: true, json: async () => [] });
    await goToSearchResult(50);
    assert.equal(messageSearchIndex.value, 49);
    assert.equal(messageSearchLastIndex(), 49);
    assert.equal(messageSearchTotal.value, 50);
    assert.equal(chatSearchHitsHasMore.value, false);
})();
""",
        )
    )


def test_a_failed_later_page_can_be_asked_for_again() -> None:
    """One failed hit page keeps Load more and the next-hit arrow; the retry reaches hit 51."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = _fallback_script(
        html,
        """
(async () => {
    const realFetch = globalThis.fetch;
    let failures = 1;
    globalThis.fetch = async (url) => {
        if (failures > 0) {
            failures -= 1;
            fetched.push('failed');
            return { ok: false, status: 503, json: async () => ({}) };
        }
        return realFetch(url);
    };
    messageSearchIndex.value = 49;
    await goToSearchResult(50);
    assert.deepEqual(fetched, ['failed'], 'one request: the walk never retries a failed page by itself');
    assert.equal(messageSearchIndex.value, 49, 'the failed page leaves the reader on hit 50');
    assert.equal(chatSearchHitsHasMore.value, true, 'Load more and the next-hit arrow stay');
    assert.equal(chatSearchHitsLoading.value, false);
    assert.equal(messageSearchTotalCapped.value, true, 'the count still says 50+');
    await goToSearchResult(50);
    assert.equal(messageSearchIndex.value, 50);
    assert.equal(scrolled.at(-1), 1000 - 50, 'the retry opens hit 51');
    assert.deepEqual(fetched, ['failed', 50]);
})();
""",
    )
    _run_node(script)


def test_a_stale_search_never_applies_the_count_fallback() -> None:
    """A search whose count returns after a newer search began leaves that search's total alone."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const selectedChat = ref({ ref: 'c1' });
const messageSearchQuery = ref('lantern');
const deletedOnly = ref(false);
const editedOnly = ref(false);
let chatSearchHitsSeq = 0;
let chatSearchHitsOffset = 0;
const chatSearchTagTruncated = ref(false);
let messageSearchNavSeq = 0;
const messageSearchIndex = ref(0);
const messageSearchTotal = ref(0);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchCountError = ref(false);
const messageSearchTotalLoading = ref(false);
const chatSearchHits = ref([]);
const chatSearchHitsHasMore = ref(false);
const chatSearchHitsLoading = ref(false);
const chatSearchHitsError = ref(false);
const messageHighlight = ref(null);
const chatSearchTag = ref(null);
const chatSearchTagTab = ref('chat');
const chatSearchListOpen = ref(false);
const chatSearchTagForQuery = () => null;
// The count of the first search is slow; its answer is dropped as stale.
let releaseCount;
const loadMessageSearchTotal = () => new Promise(resolve => { releaseCount = resolve; });
const loadChatSearchHitsPage = async () => {
    chatSearchHits.value = Array.from({ length: 50 }, (_, index) => ({ id: 500 - index }));
    chatSearchHitsHasMore.value = true;
};
const jumps = [];
const goToSearchResult = async index => { jumps.push(index); };
"""
        + _search_predicates(html)
        + "\nconst noteViewPick = () => {};\n"
        + _STILL_TICKET
        + _extract_const_arrow_function(html, "startChatSearch", asynchronous=True)
        + """
(async () => {
    const first = startChatSearch();
    await new Promise(resolve => setTimeout(resolve, 0));
    // A newer tag search took over: 214 results, then its Load more failed.
    chatSearchHitsSeq++;
    messageSearchQuery.value = '#trailnotes';
    chatSearchTag.value = '#trailnotes';
    chatSearchHits.value = Array.from({ length: 50 }, (_, index) => ({ id: 900 - index }));
    chatSearchHitsHasMore.value = false;
    messageSearchTotal.value = 214;
    messageSearchCountError.value = true;
    releaseCount();
    await first;
    assert.equal(messageSearchTotal.value, 214);
    assert.equal(messageSearchCountError.value, true, 'the tag error stays on screen');
    assert.equal(messageSearchTotalFromHits.value, false);
    assert.deepEqual(jumps, []);
})();
"""
    )
    _run_node(script)


def test_sidebar_walk_stops_when_the_same_words_are_searched_again() -> None:
    """A fresh search of the same text replaces the state; the old walk must not open its stale hit."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        GLOBAL_PRELUDE
        + _functions(html, (("openGlobalMessageAt", True),))
        + """
(async () => {
    messageSearch.value.results = Array.from({ length: 20 }, (_, index) => ({ id: index + 1 }));
    messageSearch.value.index = 19;
    const walk = openGlobalMessageAt(20);
    // Cleared and typed again while page two loads: a new state, the same query.
    messageSearch.value = { results: [], loading: false, hasMore: true, total: 60, total_capped: false, index: 0 };
    searchActiveIndex.value = -1;
    await runMessageSearch(false);
    await walk;
    assert.deepEqual(opened, [], 'the old walk opens nothing');
    assert.equal(messageSearch.value.index, 0);
    assert.equal(searchActiveIndex.value, -1);
})();
"""
    )
    _run_node(script)


def test_sidebar_walk_stops_paging_as_soon_as_the_query_changes() -> None:
    """A Next two pages away must not keep paging the new query's results."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        GLOBAL_PRELUDE
        + _functions(html, (("openGlobalMessageAt", True),))
        + """
(async () => {
    messageSearch.value.results = Array.from({ length: 20 }, (_, index) => ({ id: index + 1 }));
    messageSearch.value.index = 19;
    const walk = openGlobalMessageAt(45);
    searchQuery.value = 'campfire';
    await runMessageSearch(false);
    await walk;
    await new Promise(resolve => setTimeout(resolve, 80));
    assert.deepEqual(opened, []);
    assert.equal(messageSearch.value.results.length, 20, 'the new query is not paged');
    assert.equal(pageLoads, 2, 'the one page in flight and the new search, nothing after');
})();
"""
    )
    _run_node(script)


def _chat_search_results_markup(html: str) -> str:
    return html.split('ref="chatSearchResults"', 1)[1].split("<!-- Android's search panel", 1)[0]


def test_tag_scope_buttons_expose_their_pressed_state() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    scope = html.split('class="tag-search-tabs"', 1)[1].split("</div>", 1)[0]
    assert 'role="group" :aria-label="t(\'Tag search scope\')"' in scope
    assert ':aria-pressed="chatSearchTagTab === tab.key' in scope


def test_search_result_keys_include_the_chat_reference() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    markup = _chat_search_results_markup(html)
    key = re.search(r'v-for="\(msg, index\) in chatSearchListRows"\s+:key="([^"]+)"', markup)
    assert key
    _run_node(
        """
const assert = require('node:assert/strict');
"""
        + f"""
const key = msg => ({key[1]});
assert.notEqual(key({{ chat_ref: 'first', id: 42 }}), key({{ chat_ref: 'second', id: 42 }}));
"""
    )


def test_chat_search_results_keep_native_button_semantics() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    markup = _chat_search_results_markup(html)
    assert re.search(r'<div[^>]*role="listitem"[^>]*>\s*<button\b', markup)
    button = re.search(r'<button[^>]*class="chat-search-result-row"[^>]*>', markup)
    assert button and "role=" not in button[0]


@pytest.mark.parametrize("failed", [True, False], ids=["failed", "empty"])
def test_sidebar_next_stops_on_a_page_without_progress(failed: bool) -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    prelude = GLOBAL_PRELUDE.split("const runMessageSearch", 1)[0]
    _run_node(
        prelude
        + f"""
const failed = {str(failed).lower()};
const startViewJump = () => ({{ current: () => true, pick: (open) => open() }});
"""
        + """
const runMessageSearch = async () => {
    pageLoads++;
    if (pageLoads === 1) {
        if (failed) messageSearch.value.error = 'Search failed. Try again.';
        return;
    }
    messageSearch.value.error = '';
    messageSearch.value.results.push({ id: 21 });
};
"""
        + _functions(html, (("openGlobalMessageAt", True),))
        + """
(async () => {
    const state = messageSearch.value;
    state.results = Array.from({ length: 20 }, (_, i) => ({ id: i + 1 }));
    state.index = 19;
    await openGlobalMessageAt(20);
    assert.equal(pageLoads, 1, 'one click asked for one page');
    assert.equal(state.index, 19);
    assert.equal(state.hasMore, true);
    assert.deepEqual(opened, []);
    await openGlobalMessageAt(20);
    assert.equal(pageLoads, 2);
    assert.equal(state.index, 20);
    assert.deepEqual(opened, [21]);
})();
"""
    )


@pytest.mark.parametrize("stage", ["chat", "topic", "window"])
def test_latest_sidebar_selection_owns_the_jump(stage: str) -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    prelude = GLOBAL_PRELUDE.split("const openMessageSearchResult", 1)[0]
    _run_node(
        prelude
        + f"\nconst stage = '{stage}';\n"
        + """
const selectedChat = ref({ ref: 'start' });
const messageHighlight = ref(null);
const picks = [];
const toasts = [];
const showToast = message => toasts.push(message);
const nextTick = async () => {};
const jumpTarget = ref(null);
const stopHoldingJumpTarget = () => {};
let heldLink = null;
const holdLink = () => {};
const topics = ref([{ id: 3, title: 'Topic' }]);
const GENERAL_TOPIC_ID = 1;
const reloadViewAfterFailedJump = async () => assert.fail('no reload');
let unblock;
let started;
const waiting = new Promise(resolve => { started = resolve; });
let completed = false;
process.on('beforeExit', () => assert.ok(completed, 'sidebar jump assertions did not complete'));
const pause = () => new Promise(resolve => { unblock = resolve; started(); });
const resolveChatById = async ref => {
    if (ref === 'older' && stage === 'chat') await pause();
    return { ref, is_forum: ref === 'older' && stage === 'topic' };
};
const selectChat = async chat => {
    noteViewPick();
    picks.push(chat.ref);
    selectedChat.value = chat;
};
const selectTopic = async () => { noteViewPick(); picks.push('topic'); };
const fetch = async () => {
    await pause();
    return { ok: true, json: async () => [{ id: 22, reply_to_top_id: 3 }] };
};
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async (id, current) => {
    if (id === 22 && stage === 'window') await pause();
    if (current && !current()) return;
    opened.push(id);
    return true;
};
"""
        + "\n// No chat search is waiting for its debounce.\nlet messageSearchDebounceTimer = null;\n"
        + _view_epoch(html)
        + _functions(
            html,
            (
                ("selectGlobalMessageResult", True),
                ("openGlobalMessageAt", True),
                ("openMessageSearchResult", True),
                ("openNotificationTarget", True),
            ),
        )
        + """
(async () => {
    const first = { chat: { ref: 'latest' }, id: 11 };
    messageSearch.value.results = [first, { chat: { ref: 'older' }, id: 22 }];
    const old = openGlobalMessageAt(1);
    await Promise.race([
        waiting,
        old.then(() => assert.ok(unblock, `old selection never reached the ${stage} pause`)),
    ]);
    await selectGlobalMessageResult(first, 0);
    unblock();
    await old;
    assert.deepEqual(opened, [11]);
    assert.equal(picks.at(-1), 'latest');
    assert.equal(selectedChat.value.ref, 'latest');
    assert.equal(messageHighlight.value.messageId, 11);
    assert.deepEqual(toasts, []);
    completed = true;
})();
"""
    )


def test_clicking_a_tag_leaves_deleted_or_edited_filter() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        """
const assert = require('node:assert/strict');
const ref = value => ({ value });
const selectedChat = ref({ ref: 'chat' });
const messageSearchQuery = ref('');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const chatSearchTagTab = ref('all');
const chatSearchOpen = ref(false);
const chatSearchListOpen = ref(false);
const nextTick = async () => {};
const calls = [];
const clearChatSearchView = async () => calls.push(['timeline', messageFilterOn()]);
const startChatSearch = async () => calls.push(['tag scopes', chatSearchTagTab.value]);
const searchFilteredMessages = async () => calls.push(['filtered', messageSearchQuery.value]);
"""
        + _search_predicates(html)
        + "\n"
        + _functions(html, (("searchMessages", True), ("openChatTagSearch", True)))
        + """
(async () => {
    for (const filter of [deletedOnly, editedOnly]) {
        filter.value = true;
        messageSearchQuery.value = '#news';
        await searchMessages();
        await openChatTagSearch('#news');
        assert.equal(messageFilterOn(), false);
        assert.equal(chatSearchOpen.value, true);
        assert.equal(chatSearchListOpen.value, true);
        assert.deepEqual(calls.splice(0), [['filtered', '#news'], ['timeline', false], ['tag scopes', 'chat']]);
    }
})();
"""
    )


def test_only_hashtags_of_at_most_64_characters_open_tag_scopes() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    is_tag = html.split("const isTagToken =", 1)[1].split("const tagifyText", 1)[0]
    _run_node(
        "const assert = require('node:assert/strict');\nconst isTagToken ="
        + is_tag
        + _functions(html, (("chatSearchTagForQuery", False),))
        + r"""
assert.equal(chatSearchTagForQuery('#news'), '#news');
const letter = '\u{10400}';
assert.equal(chatSearchTagForQuery('#' + letter.repeat(64)), '#' + letter.repeat(64));
assert.equal(chatSearchTagForQuery('#' + letter.repeat(65)), null);
assert.equal(chatSearchTagForQuery('$ABCDEFGH'), '$ABCDEFGH');
"""
    )


HIT_PAGE_PRELUDE = """
const assert = require('node:assert/strict');
const ref = value => ({ value });
const hidePendingMedia = ref(false);
const hideServiceMessages = ref(false);
const selectedChat = ref({ ref: 'chat' });
const messageSearchQuery = ref('#news');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const chatSearchTag = ref('#news');
const chatSearchTagTab = ref('mine');
const chatSearchTagTruncated = ref(false);
const chatSearchHits = ref([]);
let chatSearchHitsOffset = 0;
let chatSearchHitsSeq = 0;
const chatSearchHitsHasMore = ref(true);
const chatSearchHitsLoading = ref(false);
const chatSearchHitsError = ref(false);
const messageSearchTotal = ref(0);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchTotalLoading = ref(true);
const messageSearchCountError = ref(false);
const activeTopicId = () => null;
const requests = [];
let replies = [];
const fetch = async url => {
    requests.push(new URL(url, 'https://example.test').searchParams);
    const reply = replies.shift();
    return { ok: reply !== null, status: reply === null ? 503 : 200, json: async () => reply };
};
"""


def _hit_page_script(html: str, body: str) -> str:
    return (
        HIT_PAGE_PRELUDE
        + _search_predicates(html)
        + "\n"
        + _functions(html, (("loadChatSearchHitsPage", True),))
        + body
    )


def test_first_tag_page_failure_offers_a_retry_in_the_same_scope() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_page_script(
            html,
            """
(async () => {
    replies = [null, { results: [{ id: 15 }], total: 1, has_more: false, truncated: false }];
    await loadChatSearchHitsPage();
    assert.equal(chatSearchHitsError.value, true);
    await loadChatSearchHitsPage();
    assert.equal(chatSearchHitsError.value, false);
    assert.equal(messageSearchTotal.value, 1);
    assert.deepEqual(requests.map(q => [q.get('scope'), q.get('offset')]), [['mine', '0'], ['mine', '0']]);
})();
""",
        )
    )
    markup = _chat_search_results_markup(html)
    assert '@click="loadChatSearchHitsPage()"' in markup
    assert "{{ t('Retry') }}" in markup


def test_first_text_hit_page_failure_retries_the_same_query() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_page_script(
            html,
            """
(async () => {
    chatSearchTag.value = null;
    messageSearchQuery.value = 'needle';
    messageSearchTotal.value = 3;
    messageSearchTotalLoading.value = false;
    replies = [null, [{ id: 15 }, { id: 16 }, { id: 17 }]];
    await loadChatSearchHitsPage();
    assert.equal(chatSearchHitsError.value, true);
    assert.equal(messageSearchCountError.value, false);
    assert.equal(messageSearchTotal.value, 3);
    await loadChatSearchHitsPage();
    assert.equal(chatSearchHitsError.value, false);
    assert.equal(chatSearchHits.value.length, 3);
    assert.deepEqual(requests.map(q => [q.get('search'), q.get('offset')]), [['needle', '0'], ['needle', '0']]);
})();
""",
        )
    )
    markup = _chat_search_results_markup(html)
    assert 'v-if="chatSearchHitsError"' in markup
    assert '@click="loadChatSearchHitsPage()"' in markup
    assert "{{ t('Retry') }}" in markup


def test_loaded_text_hits_are_never_capped_by_a_stale_count() -> None:
    """A count taken before newer matches arrived cannot hide hits already on screen."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    page = "Array.from({ length: 50 }, (_, index) => ({ id: 900 - index }))"
    for label, total, loading, failFirst, want in (
        # Retry after a failed first page: the count said 49, the page has 50.
        ("retry after a 49 count", 49, "false", True, "[50, true, true]"),
        # The count answered 0 before a bulk import; the page sees 50.
        ("zero count", 0, "false", False, "[50, true, true]"),
        # The count is still running: it owns the total, the page does not.
        ("count still loading", 0, "true", False, "[0, false, false]"),
        # An exact count that agrees with the rows stays exact.
        ("exact count", 120, "false", False, "[120, false, false]"),
    ):
        _run_node(
            _hit_page_script(
                html,
                f"""
let completed = false;
process.on('beforeExit', () => assert.ok(completed, 'assertions did not complete: {label}'));
(async () => {{
    chatSearchTag.value = null;
    messageSearchQuery.value = 'needle';
    messageSearchTotal.value = {total};
    messageSearchTotalLoading.value = {loading};
    replies = {"[null, " + page + "]" if failFirst else "[" + page + "]"};
    {"await loadChatSearchHitsPage();" if failFirst else ""}
    await loadChatSearchHitsPage();
    assert.equal(chatSearchHits.value.length, 50);
    assert.deepEqual(
        [messageSearchTotal.value, messageSearchTotalCapped.value, messageSearchTotalFromHits.value],
        {want},
        '{label}',
    );
    assert.equal(chatSearchHitsHasMore.value, true, 'a full page still asks for the next one');
    completed = true;
}})();
""",
            )
        )


def test_a_count_that_lands_after_a_fuller_page_follows_the_hits() -> None:
    """The count runs beside the first page; if it answers fewer than the page holds, the hits win."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require("node:assert/strict");
const ref = value => ({ value });
const hidePendingMedia = ref(false);
const hideServiceMessages = ref(false);
const selectedChat = ref({ ref: 'c1' });
const messageSearchQuery = ref('lantern');
const deletedOnly = ref(false);
const editedOnly = ref(false);
let chatSearchHitsSeq = 0;
let chatSearchHitsOffset = 0;
const chatSearchTagTruncated = ref(false);
let messageSearchNavSeq = 0;
const messageSearchIndex = ref(0);
const messageSearchTotal = ref(0);
const messageSearchTotalCapped = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchCountError = ref(false);
const messageSearchTotalLoading = ref(false);
const chatSearchHits = ref([]);
const chatSearchHitsHasMore = ref(false);
const chatSearchHitsLoading = ref(false);
const chatSearchHitsError = ref(false);
const messageHighlight = ref(null);
const chatSearchTag = ref(null);
const chatSearchTagTab = ref('chat');
const chatSearchListOpen = ref(false);
const chatSearchTagForQuery = () => null;
let releaseCount;
const loadMessageSearchTotal = () => new Promise(resolve => {
    releaseCount = () => {
        messageSearchTotal.value = 0;
        messageSearchTotalLoading.value = false;
        resolve();
    };
});
const loadChatSearchHitsPage = async () => {
    chatSearchHits.value = Array.from({ length: 50 }, (_, index) => ({ id: 500 - index }));
    chatSearchHitsHasMore.value = true;
};
const jumps = [];
const goToSearchResult = async index => { jumps.push(index); };
let completed = false;
process.on('beforeExit', () => assert.ok(completed, 'assertions did not complete'));
"""
        + _search_predicates(html)
        + "\nconst noteViewPick = () => {};\n"
        + _STILL_TICKET
        + _extract_const_arrow_function(html, "startChatSearch", asynchronous=True)
        + """
(async () => {
    const search = startChatSearch();
    await new Promise(resolve => setTimeout(resolve, 0));
    releaseCount();
    await search;
    assert.equal(messageSearchTotal.value, 50, 'the 50 loaded hits stay reachable');
    assert.equal(messageSearchTotalCapped.value, true, 'and more may follow');
    assert.equal(messageSearchTotalFromHits.value, true);
    completed = true;
})();
"""
    )
    _run_node(script)


def test_tag_hit_pages_skip_repeats_by_chat_and_message_id() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_page_script(
            html,
            """
(async () => {
    const first = { chat_ref: 'first', id: 15 };
    const second = { chat_ref: 'second', id: 15 };
    const third = { chat_ref: 'second', id: 12 };
    replies = [
        { results: [first], total: 3, has_more: true },
        { results: [first, second], has_more: true },
        { results: [third], has_more: false },
    ];
    await loadChatSearchHitsPage();
    await loadChatSearchHitsPage();
    await loadChatSearchHitsPage();
    assert.deepEqual(chatSearchHits.value, [first, second, third]);
    assert.deepEqual(requests.map(q => q.get('offset')), ['0', '1', '3']);
})();
""",
        )
    )


def test_empty_tag_scan_keeps_the_server_truncation_signal() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_page_script(
            html,
            """
(async () => {
    replies = [
        { results: [], total: 0, total_capped: true, has_more: false, truncated: true },
        { results: [], total: 0, total_capped: false, has_more: false, truncated: false },
    ];
    await loadChatSearchHitsPage();
    assert.equal(chatSearchTagTruncated.value, true);
    assert.equal(chatSearchHitsHasMore.value, false);
    await loadChatSearchHitsPage();
    assert.equal(chatSearchTagTruncated.value, false);
})();
""",
        )
    )
    assert 'v-if="chatSearchTagTruncated"' in _chat_search_results_markup(html)


def test_chat_hits_skip_repeats_without_reusing_the_same_offset() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_page_script(
            html,
            """
(async () => {
    chatSearchTag.value = null;
    messageSearchQuery.value = 'needle';
    messageSearchTotal.value = 101;
    const rows = (start, length) => Array.from({ length }, (_, i) => ({ id: start - i }));
    replies = [rows(101, 50), rows(52, 50), rows(2, 2)];
    await loadChatSearchHitsPage();
    await loadChatSearchHitsPage();
    assert.equal(chatSearchHits.value.length, 99);
    assert.equal(chatSearchHitsHasMore.value, true);
    await loadChatSearchHitsPage();
    assert.deepEqual(requests.map(q => q.get('offset')), ['0', '50', '100']);
    assert.deepEqual(chatSearchHits.value.map(row => row.id), rows(101, 101).map(row => row.id));
    assert.equal(chatSearchHitsHasMore.value, false);
})();
""",
        )
    )


def test_stale_count_failure_keeps_the_new_tag_total() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        HIT_PAGE_PRELUDE.split("const fetch", 1)[0]
        + """
let finish;
const fetch = () => new Promise(resolve => { finish = resolve; });
let messageSearchCountSeq = 0;
const messageSearchIndex = ref(0);
chatSearchTag.value = null;
messageSearchQuery.value = 'needle';
"""
        + _search_predicates(html)
        + "\n"
        + _functions(html, (("loadMessageSearchTotal", True),))
        + """
(async () => {
    const old = loadMessageSearchTotal();
    messageSearchQuery.value = '#news';
    chatSearchTag.value = '#news';
    messageSearchTotal.value = 123;
    messageSearchTotalCapped.value = true;
    messageSearchTotalLoading.value = false;
    finish({ ok: false, status: 503 });
    await old;
    assert.equal(messageSearchTotal.value, 123);
    assert.equal(messageSearchTotalCapped.value, true);
    assert.equal(messageSearchCountError.value, false);
})();
"""
    )


HIT_JUMP_PRELUDE = """
const assert = require('node:assert/strict');
const ref = value => ({ value });
const viewerFilterParams = () => '';
const resetPendingMediaNotice = () => {};
const syncPendingMediaNotice = () => {};
const selectedChat = ref({ ref: 'chat', is_forum: true });
const messageSearchQuery = ref('needle');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const chatSearchTag = ref(null);
const chatSearchTagTab = ref('chat');
const chatSearchHits = ref([{ id: 15, matched_in: 'transcript', reply_to_top_id: 3 }]);
const chatSearchHitsHasMore = ref(false);
const messageSearchTotal = ref(1);
const messageSearchTotalLoading = ref(false);
const messageSearchTotalFromHits = ref(false);
const messageSearchIndex = ref(0);
const messageHighlight = ref(null);
let messageSearchNavSeq = 0;
const messages = ref([{ id: 27 }]);
const hasMore = ref(false);
const hasMoreNewer = ref(false);
const transcriptHitClosed = ref({});
const transcriptKey = msg => msg.id;
const opened = [];
const scrollToMessage = async id => opened.push(id);
const GENERAL_TOPIC_ID = 1;
const activeTopicId = () => 3;
const openTagResultInChat = async row => opened.push(['topic jump', row.id]);
"""


def _hit_jump_script(html: str, body: str) -> str:
    return (
        HIT_JUMP_PRELUDE
        + _search_predicates(html)
        + "\n"
        + _nav_functions(html)
        + "\n"
        + _functions(html, (("messageBelongsToCurrentTopic", False), ("transcriptSearchHit", False)))
        + body
    )


@pytest.mark.parametrize("already_loaded", [True, False], ids=["visible", "window"])
def test_selected_chat_hit_reveals_its_transcript(already_loaded: bool) -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_jump_script(
            html,
            "\n"
            + _functions(
                html,
                (
                    ("resetMessagePagination", False),
                    ("loadMessagesAroundDate", False),
                    ("loadMessagesAroundId", True),
                ),
            )
            + f"\nconst alreadyLoaded = {str(already_loaded).lower()};\n"
            + """
const jumpDateById = new Map();
let chatVersion = 0;
let viewEpoch = 0;
const page = ref(0);
const loading = ref(false);
const messagesLoadError = ref(false);
const loadingNewer = ref(false);
const newerLoadError = ref('');
const viewingPinnedWindow = ref(false);
const messageWindowIsContiguous = ref(false);
const unseenMessageCount = ref(0);
const selectedMessage = ref(null);
const previewFallback = ref({});
let oldestMessageCursor, loadFailureStreak, newestMessageId, newerLoadRequestSeq = 0;
const resetCalendarAvailability = () => {};
const newestLoadedMessageId = () => messages.value[0].id;
const startMessageRefresh = () => {};
const nextTick = async () => {};
const setupMessagesScrollObserver = () => {};
const messagesScrollObserver = null;
const messagesNewerObserver = null;
const showToast = message => assert.fail(message);
const fetch = async url => ({
    ok: true,
    json: async () => url.includes('before_id=16') ? [{ id: 15 }] : [],
});
(async () => {
    if (alreadyLoaded) messages.value = [{ id: 15 }];
    await goToSearchResult(0);
    assert.deepEqual(opened, alreadyLoaded ? [15] : [15, 15]);
    assert.equal(messageHighlight.value.messageId, null, 'text marks still cover the timeline');
    assert.equal(transcriptSearchHit(messages.value[0]), true);
    assert.equal(transcriptSearchHit({ id: 27 }), false);
})();
""",
        )
    )


@pytest.mark.parametrize("change", ["selection", "query"])
def test_stale_chat_search_window_cannot_replace_the_timeline(change: str) -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_jump_script(
            html,
            f"\nconst change = '{change}';\n"
            + """
let finish;
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async (id, current) => {
    await new Promise(resolve => { finish = resolve; });
    if (!current || current()) messages.value = [{ id }];
};
(async () => {
    const old = goToSearchResult(0);
    if (change === 'selection') messageSearchNavSeq++;
    else messageSearchQuery.value = 'other';
    finish();
    await old;
    assert.deepEqual(messages.value, [{ id: 27 }]);
    assert.deepEqual(opened, []);
})();
""",
        )
    )


def test_this_chat_tag_hit_uses_its_topic_context() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        _hit_jump_script(
            html,
            """
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async id => opened.push(['window', id]);
(async () => {
    messageSearchQuery.value = '#news';
    chatSearchTag.value = '#news';
    chatSearchHits.value = [{ id: 15, reply_to_top_id: 4, chat_ref: 'chat' }];
    await goToSearchResult(0);
    assert.deepEqual(opened.splice(0), [['topic jump', 15]]);
    chatSearchHits.value = [{ id: 27, reply_to_top_id: 3, chat_ref: 'chat' }];
    await goToSearchResult(0);
    assert.deepEqual(opened, [27]);
})();
""",
        )
    )


@pytest.mark.parametrize(
    ("stage", "leave"),
    [
        *((stage, "another chat") for stage in ("chat", "topic", "window", "none")),
        *((stage, "a new search") for stage in ("chat", "topic", "window")),
        *((stage, "typing") for stage in ("chat", "topic", "window")),
    ],
)
def test_tag_jump_yields_to_a_new_view_pick(stage: str, leave: str) -> None:
    """A cross-chat tag jump stops once the reader picks another view.

    Picking another chat is one such pick. Starting a new search in the chat on
    screen is another: the old jump must not move on and clear that search.
    Typing that search is one already, before its 300 ms debounce ends: a jump
    that resolves inside the debounce must not switch the chat and clear the
    query, or the debounced search finds the view changed and never runs.
    """
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        HIT_PAGE_PRELUDE.split("const fetch =", 1)[0]
        + f"\nconst stage = '{stage}';\nconst leave = '{leave}';\n"
        + """
const chatSearchListOpen = ref(true);
const chatSearchOpen = ref(true);
const messageHighlight = ref(null);
const jumpTarget = ref(null);
let heldLink = null;
const holdLink = () => {};
const stopHoldingJumpTarget = () => {};
const location = { href: 'https://example.test/' };
const views = [];
const opened = [];
const topics = ref([{ id: 3 }]);
const GENERAL_TOPIC_ID = 1;
const nextTick = async () => {};
const showToast = message => assert.fail(message);
const reloadViewAfterFailedJump = async () => assert.fail('no reload');
let reached;
let resume;
const waiting = new Promise(resolve => { reached = resolve; });
let completed = false;
process.on('beforeExit', () => assert.ok(completed, `tag jump assertions did not complete (${stage})`));
const pause = () => new Promise(resolve => { resume = resolve; reached(); });
const resolveChatById = async ref => {
    if (stage === 'chat') await pause();
    return { ref, is_forum: stage === 'topic' || stage === 'none' };
};
const fetch = async () => {
    if (stage === 'topic') await pause();
    return { ok: true, json: async () => [{ id: 22, reply_to_top_id: 3 }] };
};
// Like the real ones, a pick clears the chat search's query.
const selectChat = async chat => {
    noteViewPick();
    views.push(chat.ref);
    selectedChat.value = chat;
    messageSearchQuery.value = '';
    chatSearchHitsSeq++;
};
const selectTopic = async (chat, topic) => {
    noteViewPick();
    views.push(topic.id);
    messageSearchQuery.value = '';
    chatSearchHitsSeq++;
};
// The window keeps the pane, but jumps into it only under its epoch.
const loadMessagesAroundDate = (id, date, ...rest) => loadMessagesAroundId(id, ...rest);
const loadMessagesAroundId = async (id, current) => {
    const epoch = viewEpoch;
    if (stage === 'window') await pause();
    if (current && !current()) return;
    if (epoch !== viewEpoch) return;
    opened.push(id);
    return true;
};
// What typing in the chat search closes over.
let messageSearchDebounceTimer = null;
const searchFilteredMessages = async () => assert.fail('no filtered search');
const clearChatSearchView = async () => assert.fail('no cleared search');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
// What a new text search in the chat on screen closes over.
let messageSearchNavSeq = 0;
const messageSearchIndex = ref(0);
const chatSearchTagForQuery = () => null;
const loadMessageSearchTotal = async () => {
    messageSearchTotal.value = 1;
    messageSearchTotalLoading.value = false;
};
const loadChatSearchHitsPage = async () => {
    chatSearchHits.value = [{ id: 5 }];
    chatSearchHitsHasMore.value = false;
};
const searchJumps = [];
const goToSearchResult = async index => { searchJumps.push(index); };
"""
        + _search_predicates(html)
        + "\n"
        + _view_epoch(html)
        + _functions(
            html,
            (
                ("openNotificationTarget", True),
                ("openTagResultInChat", True),
                ("startChatSearch", True),
                ("searchMessages", True),
                ("onMessageSearchInput", False),
            ),
        )
        + ("\n" + _functions(html, (("armChatSearch", False),)) if "const armChatSearch = () =>" in html else "")
        + """
(async () => {
    const jump = openTagResultInChat({ chat_ref: 'tag-chat', id: 22 });
    if (stage === 'none') {
        await jump;
        assert.deepEqual(views, ['tag-chat', 3]);
        assert.deepEqual(opened, [22]);
        assert.deepEqual(messageHighlight.value, { query: '#news', messageId: 22 });
        completed = true;
        return;
    }
    await Promise.race([
        waiting,
        jump.then(() => assert.ok(resume, `tag jump never reached the ${stage} pause`)),
    ]);
    if (leave === 'typing') {
        // The reader opens the search again and types while the jump waits.
        const viewsBefore = [...views];
        const chatBefore = selectedChat.value.ref;
        messageSearchQuery.value = 'lantern';
        onMessageSearchInput();
        resume();
        await jump;
        assert.deepEqual(views, viewsBefore, 'the old jump picked a view while the reader typed');
        assert.equal(selectedChat.value.ref, chatBefore);
        assert.deepEqual(opened, []);
        assert.equal(messageSearchQuery.value, 'lantern', 'the old jump cleared what the reader typed');
        await sleep(350);
        assert.deepEqual(chatSearchHits.value, [{ id: 5 }], 'the typed search never ran');
        assert.deepEqual(searchJumps, [0]);
        completed = true;
        return;
    }
    if (leave === 'a new search') {
        const viewsBefore = [...views];
        const chatBefore = selectedChat.value.ref;
        messageSearchQuery.value = 'lantern';
        await startChatSearch();
        resume();
        await jump;
        assert.deepEqual(views, viewsBefore, 'the old jump picked a view after the new search');
        assert.equal(selectedChat.value.ref, chatBefore);
        assert.deepEqual(opened, []);
        assert.equal(messageSearchQuery.value, 'lantern');
        assert.deepEqual(chatSearchHits.value, [{ id: 5 }]);
        assert.deepEqual(searchJumps, [0]);
        assert.equal(messageHighlight.value, null);
        completed = true;
        return;
    }
    await selectChat({ ref: 'new-chat' });
    resume();
    await jump;
    assert.equal(views.at(-1), 'new-chat');
    assert.equal(selectedChat.value.ref, 'new-chat');
    assert.deepEqual(opened, []);
    assert.equal(messageHighlight.value, null);
    completed = true;
})();
"""
    )


def test_clearing_the_chat_search_is_a_view_pick() -> None:
    """Back to the plain timeline stops a jump still on its way, before the reload."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        """
const assert = require('node:assert/strict');
const ref = value => ({ value });
const order = [];
let chatVersion = 0;
const messageHighlight = ref({ query: 'old', messageId: 3 });
const loading = ref(false);
const messages = ref([{ id: 3 }]);
const selectedChat = ref({ ref: 'chat' });
const noteViewPick = () => order.push('pick');
const resetChatSearchState = () => order.push('reset');
const resetMessagePagination = () => {};
const loadMessages = async () => { order.push('load'); };
const nextTick = async () => {};
const setupMessagesScrollObserver = () => {};
const startMessageRefresh = () => {};
const scrollToBottom = () => {};
"""
        + _functions(html, (("clearChatSearchView", True),))
        + """
(async () => {
    await clearChatSearchView();
    assert.deepEqual(order, ['pick', 'reset', 'load']);
    assert.equal(messageHighlight.value, null);
})().catch(error => {
    process.stderr.write(`${error.stack}\\n`);
    process.exitCode = 1;
});
"""
    )


def _still_epoch(html: str) -> str:
    """The template's viewTicket over a bare epoch the program moves itself."""
    return "let viewEpoch = 0;\nlet jumpPicking = false;\n" + _extract_const_arrow_function(
        html, "viewTicket", asynchronous=False
    )


@pytest.mark.parametrize("change", ["none", "chat switch", "view change"])
def test_a_failed_page_toasts_only_in_the_view_that_asked(change: str) -> None:
    """A page that fails after the reader moved on names no view he left."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const loading = ref(false);
const hasMore = ref(true);
const selectedChat = ref({ ref: 'c1' });
const messages = ref([]);
const page = ref(0);
const messagesLoadError = ref(false);
const isAuthenticated = ref(true);
const messageSearchQuery = ref('');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const viewerFilterParams = () => '';
const activeTopicId = () => null;
const messageFilterOn = () => false;
let chatVersion = 0;
let loadFailureStreak = 0;
let messagesScrollObserver = null;
const loadMoreSentinel = ref(null);
const nextTick = async () => {};
const TOASTS = [];
const showToast = (m) => TOASTS.push(m);
let CHANGE = () => {};
// The network fails: the request rejects after the reader may have moved on.
const fetch = async () => { await Promise.resolve(); CHANGE(); throw new TypeError('offline'); };
"""
        + _still_epoch(html)
        + "\n"
        + _extract_const_arrow_function(html, "loadMessages", asynchronous=True)
        + f"""
const change = {change!r};
(async () => {{
    if (change === 'chat switch') CHANGE = () => {{ viewEpoch++; chatVersion++; selectedChat.value = {{ ref: 'c2' }}; }};
    // A chat search typed while the page loads: the pane stays, the view changed.
    if (change === 'view change') CHANGE = () => {{ viewEpoch++; }};
    await loadMessages();
    if (change === 'none') assert.deepEqual(TOASTS, ['Failed to load messages']);
    else assert.deepEqual(TOASTS, [], 'the toast named a view the reader left');
    // The pane's own error stays with the pane that failed.
    assert.equal(messagesLoadError.value, change !== 'chat switch');
}})().catch((e) => {{ console.error(e); process.exit(1); }});
"""
    )
    _run_node(script)


@pytest.mark.parametrize("mode", ["openDeletedOnly", "openEditedOnly"])
@pytest.mark.parametrize("change", [False, True])
def test_a_filter_list_opens_its_field_only_in_its_own_view(mode: str, change: bool) -> None:
    """The deleted or edited list reopens and focuses the search field only while it is the view."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const chatMenuOpen = ref(true);
const deletedOnly = ref(false);
const editedOnly = ref(false);
let messageSearchDebounceTimer = null;
const closePinnedView = () => {};
let CHANGE = false;
let opened = 0;
"""
        + _still_epoch(html)
        + """
// The list is a view change of its own, then it loads.
const searchMessages = async () => { viewEpoch++; await Promise.resolve(); if (CHANGE) viewEpoch++; };
const openChatSearch = async () => { opened++; };
"""
        + _extract_const_arrow_function(html, mode, asynchronous=True)
        + f"""
(async () => {{
    CHANGE = {str(change).lower()};
    await {mode}();
    assert.equal(opened, CHANGE ? 0 : 1);
}})().catch((e) => {{ console.error(e); process.exit(1); }});
"""
    )
    _run_node(script)


@pytest.mark.parametrize("change", [False, True])
def test_a_change_card_marks_only_the_history_it_still_shows(change: bool) -> None:
    """An entry's "earlier versions" marks the history as the feed's only while the reader stays there."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    script = (
        """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const window = { getSelection: () => null };
const closeChangesFeed = () => {};
const messages = ref([{ id: 42 }]);
const versionsMessage = ref(null);
const versionsFromFeed = ref(false);
let CHANGE = false;
"""
        + _still_epoch(html)
        + """
const startViewJump = () => { viewEpoch++; return viewTicket(); };
const openNotificationTarget = async () => { await Promise.resolve(); return true; };
// The history opens, then loads its versions; the reader may move on meanwhile.
const toggleMessageVersions = async (msg) => {
    versionsMessage.value = msg;
    versionsFromFeed.value = false;
    await Promise.resolve();
    if (CHANGE) viewEpoch++;
};
"""
        + _extract_const_arrow_function(html, "openChangeCard", asynchronous=True)
        + f"""
(async () => {{
    CHANGE = {str(change).lower()};
    await openChangeCard({{ chatRef: 'c1', messageId: 42 }}, true);
    assert.equal(versionsFromFeed.value, !CHANGE);
}})().catch((e) => {{ console.error(e); process.exit(1); }});
"""
    )
    _run_node(script)
