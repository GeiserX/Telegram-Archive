"""The app's Back guard: phone Back closes one view and stays in the archive.

The viewer renders chat list, chat, topics, gallery, info panel and modals by
swapping Vue state, so without a history entry a phone's Back button leaves the
whole document. The viewer keeps ONE guard entry while any back-able view is
open; Back consumes it, closes the topmost view, and re-arms if more remain.
Using an in-app close button mutates state as before, and the watcher drops the
guard when the last view closes.
"""

from pathlib import Path

from test_frontend_audit_fixes import _run_node, _search_predicates
from test_frontend_bootstrap import _setup_slice

INDEX_HTML = Path(__file__).resolve().parents[1] / "telegram_archive" / "web" / "templates" / "index.html"
GUARD_START = "                // ---- App Back / browser history"
GUARD_END = "                return {"

PRELUDE = r"""
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const computed = getter => ({ get value() { return getter(); } });
const watched = [];
const watch = (source, cb) => watched.push({ source, cb });
const historyCalls = { pushes: 0, backs: 0, states: [] };
// A session history like Chromium's: one list of entries and the one the page
// is on. history.back() is asynchronous, and its target is fixed when it is
// called: a pushState before the popstate arrives does not move it.
const entries = [{ state: null, url: 'http://localhost/' }];
let entryIndex = 0;
const pendingBacks = [];
let leftApp = false;
let popstateHandler = null;
const window = {
    history: {
        get state() { return entries[entryIndex].state; },
        pushState(state, title, url) {
            const next = url ? new URL(url, location.href).href : location.href;
            entries.splice(entryIndex + 1);
            entries.push({ state, url: next });
            entryIndex += 1;
            historyCalls.pushes += 1;
            historyCalls.states.push(state);
        },
        replaceState(state, title, url) {
            const next = url ? new URL(url, location.href).href : location.href;
            entries[entryIndex] = { state, url: next };
        },
        back() {
            historyCalls.backs += 1;
            pendingBacks.push(entryIndex - 1);
        },
    },
    addEventListener(type, fn) {
        if (type === 'popstate') popstateHandler = fn;
    },
};
const location = { get href() { return entries[entryIndex].url; } };
const history = window.history;
const goTo = (target) => {
    if (target < 0) { leftApp = true; return; }
    if (target >= entries.length) return;
    entryIndex = target;
    popstateHandler({ state: entries[entryIndex].state });
};
// The popstate events of the page's own history.back() calls arrive.
const deliverHistory = () => {
    while (pendingBacks.length) goTo(pendingBacks.shift());
};
// The reader presses Back (or Forward) once the page is idle.
const pressBack = () => { deliverHistory(); goTo(entryIndex - 1); deliverHistory(); };
const pressForward = () => { deliverHistory(); goTo(entryIndex + 1); deliverHistory(); };
const confirmState = ref(null);
const settleConfirm = (v) => { confirmState.value = null; };
const lightboxOpen = ref(false);
const messageMenu = ref(null);
const closeMessageMenu = () => { messageMenu.value = null; };
const showDatePickerModal = ref(false);
const showExportModal = ref(false);
const showAdminPanel = ref(false);
const versionsMessage = ref(null);
const senderInfoMessage = ref(null);
const showMediaGallery = ref(false);
const showInfoPanel = ref(false);
const chatSearchOpen = ref(false);
const messageSearchQuery = ref('');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const chatMenuOpen = ref(false);
const changesFilterOpen = ref(false);
const selectedChat = ref(null);
const selectedPaneTopic = ref(null);
const selectedMessage = ref(null);
const searchQuery = ref('');
const searchActive = computed(() => searchQuery.value.trim().length > 0);
const showPinnedOnly = ref(false);
const showChangesFeed = ref(false);
const mainMenuOpen = ref(false);
const mainMenuPage = ref('main');
const navStack = ref([{ type: 'chatList', filter: 'all' }]);
const currentNav = computed(() => navStack.value[navStack.value.length - 1]);
const closeLightbox = () => { lightboxOpen.value = false; };
const closeDatePicker = () => { showDatePickerModal.value = false; };
const closeVersionsPanel = () => { versionsMessage.value = null; };
const closeSenderInfo = () => { senderInfoMessage.value = null; };
const closePinnedView = () => { showPinnedOnly.value = false; };
const closeInfoPanel = () => { showInfoPanel.value = false; };
const closeChangesFeed = () => { showChangesFeed.value = false; };
const closeMainMenu = () => { mainMenuOpen.value = false; };
const openMainMenuPage = (page) => { mainMenuPage.value = page; };
const closeChatSearch = async () => {
    chatSearchOpen.value = false;
    messageSearchQuery.value = '';
    deletedOnly.value = false;
    editedOnly.value = false;
};
const CLEAR_SEARCH_CALLS = [];
const clearSearch = (options = {}) => { CLEAR_SEARCH_CALLS.push(options); searchQuery.value = ''; };
const stopMessageRefresh = () => {};
const closeChat = () => { selectedChat.value = null; };
const navigateBack = () => {
    if (navStack.value.length > 1) navStack.value.pop();
};
const navigateBackToChats = () => {
    navStack.value = [navStack.value[0]];
};
const runAppWatch = () => {
    const watcher = watched[0];
    watcher.cb(watcher.source.value);
};
"""


def _guard_script(body: str, history: str = "") -> str:
    """The guard code between the prelude and ``body``.

    ``history`` runs before the guard code, so it sets the history the page
    starts on, as after a reload.
    """
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index(GUARD_START)
    end = html.index(GUARD_END, start)
    guard = html[start:end]
    return "\n".join(
        [
            PRELUDE,
            _search_predicates(html),
            # The real link state the guard reads: dropLinkParams and the flag
            # it sets when the link leaves the address bar.
            _setup_slice(html, "const dropLinkParams = (...names) =>"),
            history,
            guard,
            body,
            """
const fail = (error) => {
    process.stderr.write(`${error.stack}\\n`);
    process.exitCode = 1;
};
Promise.resolve().then(async () => {
    // body runs above; nothing to await unless a test needs it
}).catch(fail);
""",
        ]
    )


def test_lightbox_video_plays_inline_on_a_phone() -> None:
    """Without playsinline iOS/Android can take the video fullscreen on open.

    The first Back then only leaves fullscreen, which still feels like the
    player swallowing the gesture; inline playback keeps the lightbox as the
    view whose Back closes it.
    """
    html = INDEX_HTML.read_text(encoding="utf-8")
    video = html[html.index("<!-- Video -->") :]
    video = video[: video.index("<!-- Media Info -->")]
    assert "controls autoplay playsinline" in video
    # Every other <video> in the template uses the standard attribute alone.
    assert "webkit-playsinline" not in html


def test_one_guard_covers_a_chat_gallery_and_lightbox_in_order() -> None:
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
runAppWatch();
assert.equal(historyCalls.pushes, 1, 'opening a chat should arm exactly one guard');

showMediaGallery.value = true;
runAppWatch();
assert.equal(historyCalls.pushes, 1, 'a gallery must reuse the open guard');

lightboxOpen.value = true;
runAppWatch();
assert.equal(historyCalls.pushes, 1, 'a lightbox must reuse the open guard');

pressBack();  // Back: lightbox
assert.equal(lightboxOpen.value, false);
assert.equal(historyCalls.pushes, 2, 'the guard is re-armed while the chat remains');
assert.equal(showMediaGallery.value, true);

pressBack();  // Back: gallery
assert.equal(showMediaGallery.value, false);
assert.equal(historyCalls.pushes, 3);

pressBack();  // Back: chat
assert.equal(selectedChat.value, null);
assert.equal(historyCalls.pushes, 3, 'the last view must not re-arm a guard');

pressBack();  // Back at root: no app view to close, so it leaves
assert.equal(leftApp, true);
assert.equal(historyCalls.pushes, 3);
assert.equal(historyCalls.backs, 0);
"""
        )
    )


def test_in_app_close_keeps_the_guard_until_the_last_view_closes() -> None:
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
runAppWatch();
showMediaGallery.value = true;
runAppWatch();
assert.equal(historyCalls.pushes, 1);

// Closing the gallery while the chat remains must not pop the guard.
showMediaGallery.value = false;
runAppWatch();
assert.equal(historyCalls.backs, 0);
assert.equal(appGuardActive, true);

// Closing the last view drops the guard with one history.back().
selectedChat.value = null;
runAppWatch();
assert.equal(historyCalls.backs, 1);
assert.equal(appGuardActive, false);
assert.equal(appGuardClosing, true);

deliverHistory();  // the echo from our own history.back()
assert.equal(appGuardClosing, false);
assert.equal(historyCalls.backs, 1, 'the echo must not drop a second entry');
"""
        )
    )


def test_back_closes_a_root_modal_without_rearming() -> None:
    _run_node(
        _guard_script(
            """
showAdminPanel.value = true;
runAppWatch();
assert.equal(historyCalls.pushes, 1);

pressBack();
assert.equal(showAdminPanel.value, false);
assert.equal(historyCalls.pushes, 1, 'nothing remained, so no new guard');
assert.equal(historyCalls.backs, 0);
"""
        )
    )


def test_back_order_is_lightbox_gallery_info_chat() -> None:
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
showInfoPanel.value = true;
showMediaGallery.value = true;
lightboxOpen.value = true;
runAppWatch();
assert.equal(historyCalls.pushes, 1);

pressBack();  // lightbox
assert.equal(lightboxOpen.value, false);
pressBack();  // gallery
assert.equal(showMediaGallery.value, false);
pressBack();  // info panel
assert.equal(showInfoPanel.value, false);
pressBack();  // chat
assert.equal(selectedChat.value, null);
assert.equal(historyCalls.pushes, 4);
"""
        )
    )


def test_search_and_pinned_views_are_backable() -> None:
    _run_node(
        _guard_script(
            """
searchQuery.value = 'holiday';
runAppWatch();
assert.equal(historyCalls.pushes, 1);
pressBack();
assert.equal(searchQuery.value, '', 'Back must clear the chat-list search');
assert.equal(historyCalls.pushes, 1, 'root has no guard to re-arm');

selectedChat.value = { ref: 'c1' };
showPinnedOnly.value = true;
runAppWatch();
assert.equal(historyCalls.pushes, 2);
pressBack();
assert.equal(showPinnedOnly.value, false);
assert.equal(historyCalls.pushes, 3, 'the chat is still open');
pressBack();
assert.equal(selectedChat.value, null);
assert.equal(historyCalls.pushes, 3);
"""
        )
    )


def test_deep_link_suppression_does_not_push_before_url_cleanup() -> None:
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
appGuardSuppressed = true;
ensureAppGuard();
assert.equal(historyCalls.pushes, 0, 'the deep link must be scrubbed before the guard');
appGuardSuppressed = false;
syncAppGuard();
assert.equal(historyCalls.pushes, 1);
"""
        )
    )


def test_chat_header_back_closes_the_gallery_before_the_chat() -> None:
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
showMediaGallery.value = true;
runAppWatch();
assert.equal(historyCalls.pushes, 1);

closeChatFromHeader();
assert.equal(showMediaGallery.value, false);
assert.equal(selectedChat.value, null);
runAppWatch();
assert.equal(historyCalls.backs, 1, 'the last view closed, so the guard is dropped');
"""
        )
    )


def test_every_view_in_the_back_table_arms_the_guard_and_back_closes_it() -> None:
    # hasAppBack and handleAppBack read one table. Each view below, opened on
    # its own (with the chat it lives in), is the top entry of that table, arms
    # the guard, and is gone after one Back. A view added to the table without
    # an opener here fails the length check.
    _run_node(
        _guard_script(
            """
const chat = () => { selectedChat.value = { ref: 'c1' }; };
const OPENERS = [
    ['confirm', () => { confirmState.value = { action: 'Delete' }; }],
    ['lightbox', () => { lightboxOpen.value = true; }],
    ['message menu', () => { chat(); messageMenu.value = { msg: { id: 1 } }; }],
    ['main menu', () => { mainMenuOpen.value = true; }],
    ['chat menu', () => { chat(); chatMenuOpen.value = true; }],
    ['what changed filter', () => { showChangesFeed.value = true; changesFilterOpen.value = true; }],
    ['date picker', () => { chat(); showDatePickerModal.value = true; }],
    ['export', () => { chat(); showExportModal.value = true; }],
    ['admin panel', () => { showAdminPanel.value = true; }],
    ['edit history', () => { chat(); versionsMessage.value = { id: 1 }; }],
    ['sender info', () => { chat(); senderInfoMessage.value = { id: 1 }; }],
    ['gallery', () => { chat(); showMediaGallery.value = true; }],
    ['info panel', () => { chat(); showInfoPanel.value = true; }],
    ['chat search', () => { chat(); chatSearchOpen.value = true; }],
    ['pinned view', () => { chat(); showPinnedOnly.value = true; }],
    ['what changed', () => { showChangesFeed.value = true; }],
    ['topic', () => { chat(); navStack.value = [navStack.value[0], { type: 'topics' }, { type: 'chat', topicId: 7 }]; }],
    ['chat', () => { chat(); }],
    ['topic list', () => { navStack.value = [navStack.value[0], { type: 'topics' }]; }],
    ['chat-list search', () => { searchQuery.value = 'holiday'; }],
    ['archived chats', () => { navStack.value = [navStack.value[0], { type: 'chatList', filter: 'archived' }]; }],
];
assert.equal(OPENERS.length, appBackViews.length, 'every table entry needs an opener here');
const reset = () => {
    confirmState.value = null; lightboxOpen.value = false; mainMenuOpen.value = false;
    chatMenuOpen.value = false; changesFilterOpen.value = false;
    deletedOnly.value = false; editedOnly.value = false;
    mainMenuPage.value = 'main'; showDatePickerModal.value = false; showExportModal.value = false;
    showAdminPanel.value = false; versionsMessage.value = null;
    senderInfoMessage.value = null; showMediaGallery.value = false; showInfoPanel.value = false;
    chatSearchOpen.value = false; messageSearchQuery.value = ''; searchQuery.value = '';
    showPinnedOnly.value = false; showChangesFeed.value = false; selectedChat.value = null;
    navStack.value = [{ type: 'chatList', filter: 'all' }];
};
reset();
assert.equal(hasAppBack.value, false, 'nothing is open at the root');
assert.equal(handleAppBack(), false);
OPENERS.forEach(([name, open], index) => {
    reset();
    open();
    assert.equal(hasAppBack.value, true, `${name} must arm the guard`);
    assert.equal(topAppBackView(), appBackViews[index], `${name} must be entry ${index}`);
    assert.equal(handleAppBack(), true, `${name}: Back closes something`);
    assert.notEqual(topAppBackView(), appBackViews[index], `${name} must close on Back`);
});
"""
        )
    )


def test_a_view_that_opens_while_the_guard_drops_gets_a_new_guard() -> None:
    # The last view closes, so dropAppGuard calls history.back(). A new view
    # opens before that popstate arrives. Chromium still goes back to the entry
    # under the old guard, so the open view needs a new guard, or the next Back
    # leaves the archive with the view open.
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
runAppWatch();
selectedChat.value = null;
runAppWatch();
assert.equal(historyCalls.backs, 1, 'closing the last view drops the guard');
selectedChat.value = { ref: 'c2' };
runAppWatch();
deliverHistory();
assert.equal(window.history.state && window.history.state.tgAppGuard, true, 'the open chat needs a guard entry');
assert.equal(appGuardActive, true);

pressBack();
assert.equal(selectedChat.value, null, 'Back closes the chat');
assert.equal(leftApp, false, 'Back must not leave the archive while a chat is open');
"""
        )
    )


def test_a_reload_on_a_guard_entry_steps_off_it() -> None:
    # A reload keeps the entry the page was on. On an old guard entry with no
    # view open, the second Back after a chat used to do nothing at all.
    _run_node(
        _guard_script(
            """
deliverHistory();
assert.ok(!(window.history.state && window.history.state.tgAppGuard), 'the page steps off the old guard entry');
assert.equal(appGuardActive, false);

selectedChat.value = { ref: 'c1' };
runAppWatch();
pressBack();
assert.equal(selectedChat.value, null);
assert.equal(leftApp, false);
pressBack();
assert.equal(leftApp, true, 'with nothing open, Back leaves the archive at once');
""",
            history="entries.push({ state: { tgAppGuard: true } });\nentryIndex = 1;",
        )
    )


def test_forward_onto_a_guard_entry_steps_off_it() -> None:
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
runAppWatch();
pressBack();
assert.equal(selectedChat.value, null);
assert.equal(leftApp, false);

pressForward();  // back onto the guard entry, with no view open
assert.ok(!(window.history.state && window.history.state.tgAppGuard), 'the page steps off a guard entry no view owns');
pressBack();
assert.equal(leftApp, true, 'Back leaves the archive at once');
"""
        )
    )


def test_closing_a_chat_closes_its_panels_and_stops_its_refresh() -> None:
    # Every way out of a chat goes through closeChat: the header arrow, phone
    # Back and the link tests. The panels that show the chat close with it.
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        "\n".join(
            [
                """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const CALLS = [];
const noteViewPick = () => CALLS.push('noteViewPick');
const selectedChat = ref({ ref: 'c1' });
const selectedPaneTopic = ref({ id: 7 });
const selectedMessage = ref({ id: 42 });
const showMediaGallery = ref(true);
const showInfoPanel = ref(true);
const showPinnedOnly = ref(true);
const chatSearchOpen = ref(true);
const messageSearchQuery = ref('');
const deletedOnly = ref(false);
const editedOnly = ref(false);
const closeInfoPanel = () => { CALLS.push('closeInfoPanel'); showInfoPanel.value = false; };
const closePinnedView = () => { CALLS.push('closePinnedView'); showPinnedOnly.value = false; };
const closeChatSearch = async () => { CALLS.push('closeChatSearch'); chatSearchOpen.value = false; };
const resetPendingMediaNotice = () => {};
const stopMessageRefresh = () => CALLS.push('stopMessageRefresh');
let chatVersion = 0;
const loading = ref(true);
""",
                _search_predicates(html),
                _setup_slice(html, "const closeChat = () =>"),
                """
closeChat();
assert.equal(selectedChat.value, null);
assert.equal(selectedPaneTopic.value, null);
assert.equal(selectedMessage.value, null);
assert.equal(showMediaGallery.value, false);
assert.equal(showInfoPanel.value, false);
assert.equal(showPinnedOnly.value, false);
assert.equal(chatSearchOpen.value, false);
assert.deepEqual(CALLS, ['noteViewPick', 'closeInfoPanel', 'closePinnedView', 'closeChatSearch', 'stopMessageRefresh']);
assert.equal(chatVersion, 1, 'the loads of the closed chat discard themselves');
assert.equal(loading.value, false);
""",
            ]
        )
    )


def test_back_from_a_search_hit_returns_to_the_results() -> None:
    # On a phone the results sit under the open chat. Back closes the chat and
    # shows them again; the next Back clears the search without focusing the
    # field, so no keyboard opens.
    _run_node(
        _guard_script(
            """
searchQuery.value = 'holiday';
runAppWatch();
selectedChat.value = { ref: 'c1' };
runAppWatch();
assert.equal(historyCalls.pushes, 1);

pressBack();
assert.equal(selectedChat.value, null, 'the first Back closes the chat');
assert.equal(searchQuery.value, 'holiday', 'the results stay for the reader');
assert.equal(leftApp, false);

pressBack();
assert.equal(searchQuery.value, '', 'the next Back clears the search');
assert.deepEqual(CLEAR_SEARCH_CALLS, [{ keepFocus: false }], 'clearing must not focus the field');

pressBack();
assert.equal(leftApp, true);
"""
        )
    )


def test_back_from_a_topic_shows_the_topic_list_then_the_chat_list() -> None:
    # A phone hides the sidebar while a chat is selected. Back from a topic must
    # clear the selection and keep the topics entry, so the topic list shows.
    _run_node(
        _guard_script(
            """
const forum = { ref: 'f1', is_forum: true };
navStack.value.push({ type: 'topics', chatRef: 'f1' });
runAppWatch();
navStack.value.push({ type: 'chat', chatRef: 'f1', topicId: 7 });
selectedChat.value = forum;
runAppWatch();
// A second topic picked from the list pushes its own entry.
navStack.value.push({ type: 'chat', chatRef: 'f1', topicId: 9 });
assert.equal(historyCalls.pushes, 1);

pressBack();
assert.equal(selectedChat.value, null, 'the topic pane closes, so the topic list shows');
assert.equal(currentNav.value.type, 'topics', 'the topic list stays');
assert.equal(leftApp, false);

pressBack();
assert.equal(navStack.value.length, 1, 'the next Back shows the chat list');
assert.equal(leftApp, false);

pressBack();
assert.equal(leftApp, true);
"""
        )
    )


def test_the_header_arrow_in_a_topic_shows_the_topic_list() -> None:
    _run_node(
        _guard_script(
            """
navStack.value.push({ type: 'topics', chatRef: 'f1' });
navStack.value.push({ type: 'chat', chatRef: 'f1', topicId: 7 });
selectedChat.value = { ref: 'f1', is_forum: true };
showMediaGallery.value = true;
runAppWatch();

closeChatFromHeader();
assert.equal(showMediaGallery.value, false);
assert.equal(selectedChat.value, null);
assert.equal(currentNav.value.type, 'topics');
runAppWatch();
assert.equal(historyCalls.backs, 0, 'the topic list still holds the guard');
"""
        )
    )


def test_back_clears_a_folded_chat_filter_before_the_chat() -> None:
    # On a phone the search field folds back to its icon while a deleted or
    # edited filter still applies. Back clears the filter first.
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
deletedOnly.value = true;
runAppWatch();
pressBack();
assert.equal(deletedOnly.value, false);
assert.ok(selectedChat.value, 'the chat stays open');
pressBack();
assert.equal(selectedChat.value, null);
"""
        )
    )


def test_a_left_link_does_not_come_back_with_the_entry_under_the_guard() -> None:
    # The page opened /?chat=...&msg=... and the link failed on the way, so the
    # URL kept it for a retry and the guard entry copied it. The reader then
    # left the link (the address bar drops it), and closing the last view goes
    # back to the entry under the guard. That entry must lose the link too, or
    # a refresh opens the link the reader left.
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
runAppWatch();
assert.equal(new URL(location.href).searchParams.get('chat'), 'c1', 'the guard copies the retryable link');

dropLinkParams('chat', 'msg');  // the reader picked another view
selectedChat.value = null;
runAppWatch();
deliverHistory();
assert.ok(!(window.history.state && window.history.state.tgAppGuard));
assert.equal(new URL(location.href).search, '', 'the entry under the guard must lose the link');
""",
            history="entries[0].url = 'http://localhost/?chat=c1&msg=5';",
        )
    )


def test_a_left_link_is_scrubbed_from_the_entry_under_the_guard() -> None:
    # The same with a view still open: Back closes the lightbox, lands on the
    # entry under the guard (it still holds the link) and re-arms the guard
    # for the chat. Neither entry may keep the link.
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
runAppWatch();
lightboxOpen.value = true;
runAppWatch();
dropLinkParams('chat', 'msg');  // the reader picked another view
assert.equal(entries[0].url, 'http://localhost/?chat=c1&msg=5&keep=1', 'only the guard entry is clean yet');

pressBack();
assert.equal(lightboxOpen.value, false);
assert.ok(selectedChat.value, 'the chat stays open');
assert.equal(entries[0].url, 'http://localhost/?keep=1', 'the entry under the guard must lose the link');
assert.equal(location.href, 'http://localhost/?keep=1');
""",
            history="entries[0].url = 'http://localhost/?chat=c1&msg=5&keep=1';",
        )
    )


def test_a_guard_armed_while_a_link_loads_leaves_the_link_under_it() -> None:
    # The linked chat shows while its window still loads. The guard entry has
    # no link, so the first Back closes the chat; the entry under it keeps the
    # link, which the chat's close then drops.
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
syncAppGuard({ withoutLink: true });
assert.equal(historyCalls.pushes, 1);
assert.equal(location.href, 'http://localhost/?keep=1', 'the guard entry leaves the link out');
assert.equal(entries[0].url, 'http://localhost/?chat=c1&msg=5&keep=1', 'the entry under it keeps the link');
pressBack();
assert.equal(selectedChat.value, null, 'the first Back closes the linked chat');
assert.equal(leftApp, false);
""",
            history="entries[0].url = 'http://localhost/?chat=c1&msg=5&keep=1';",
        )
    )


def test_a_reload_on_a_link_guard_entry_steps_back_onto_the_link() -> None:
    # A reload while the link loads lands on the guard entry, which has no
    # link. No view is open yet, so the guard steps back onto the entry under
    # it, and the link opens again from there.
    _run_node(
        _guard_script(
            """
deliverHistory();
assert.equal(new URL(location.href).searchParams.get('chat'), 'c1', 'a reload still retries the link');
assert.ok(!(window.history.state && window.history.state.tgAppGuard));
""",
            history=(
                "entries[0].url = 'http://localhost/?chat=c1&msg=5&keep=1';\n"
                "entries.push({ state: { tgAppGuard: true }, url: 'http://localhost/?keep=1' });\n"
                "entryIndex = 1;"
            ),
        )
    )


def test_a_retryable_link_stays_when_the_reader_did_not_leave_it() -> None:
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
runAppWatch();
lightboxOpen.value = true;
runAppWatch();
pressBack();
assert.equal(lightboxOpen.value, false);
assert.equal(new URL(location.href).searchParams.get('chat'), 'c1', 'a refresh still retries the link');
""",
            history="entries[0].url = 'http://localhost/?chat=c1&msg=5';",
        )
    )


def test_a_topic_list_hidden_behind_a_chat_closes_after_the_chat() -> None:
    # A desktop reader opens a chat, then a forum's topic list in the sidebar,
    # and narrows the window to a phone's width. The phone hides the sidebar
    # while a chat is open, so Back closes the chat it shows first.
    _run_node(
        _guard_script(
            """
selectedChat.value = { ref: 'c1' };
navStack.value = [navStack.value[0], { type: 'topics', chatRef: 'f1' }];
runAppWatch();

pressBack();
assert.equal(selectedChat.value, null, 'Back closes the chat on screen');
assert.equal(currentNav.value.type, 'topics', 'the topic list shows under it');

pressBack();
assert.equal(currentNav.value.type, 'chatList');
assert.equal(leftApp, false);
pressBack();
assert.equal(leftApp, true);
"""
        )
    )


def test_the_more_actions_menu_closes_when_a_phone_width_hides_it() -> None:
    # Below 640px the menu's button hides, and the menu with it. A menu left
    # open there would keep the Back guard for a view nobody can see.
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        "\n".join(
            [
                """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const QUERIES = {};
const window = {
    matchMedia: (query) => ({ addEventListener: (type, fn) => { QUERIES[query] = fn; } }),
};
""",
                _setup_slice(html, "const chatMenuOpen = ref(false)"),
                """
const narrow = QUERIES['(max-width: 639px)'];
assert.ok(narrow, 'the menu follows the width that hides its button');
chatMenuOpen.value = true;
narrow({ matches: false });  // wider again: nothing to close
assert.equal(chatMenuOpen.value, true);
narrow({ matches: true });
assert.equal(chatMenuOpen.value, false);
""",
            ]
        )
    )


def test_closing_a_chat_clears_a_folded_chat_filter() -> None:
    # The field folded back to its icon, but its deleted filter still applies.
    # It closes with the chat, so no hidden filter keeps the Back guard armed.
    html = INDEX_HTML.read_text(encoding="utf-8")
    _run_node(
        "\n".join(
            [
                """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const CALLS = [];
const noteViewPick = () => {};
const selectedChat = ref({ ref: 'c1' });
const selectedPaneTopic = ref(null);
const selectedMessage = ref(null);
const showMediaGallery = ref(false);
const showInfoPanel = ref(false);
const showPinnedOnly = ref(false);
const chatSearchOpen = ref(false);
const deletedOnly = ref(true);
const messageSearchQuery = ref('');
const editedOnly = ref(false);
const closeInfoPanel = () => {};
const closePinnedView = () => {};
const closeChatSearch = async () => { CALLS.push('closeChatSearch'); deletedOnly.value = false; };
const resetPendingMediaNotice = () => {};
const stopMessageRefresh = () => {};
let chatVersion = 0;
const loading = ref(false);
""",
                _search_predicates(html),
                _setup_slice(html, "const closeChat = () =>"),
                """
closeChat();
assert.deepEqual(CALLS, ['closeChatSearch']);
assert.equal(deletedOnly.value, false);
""",
            ]
        )
    )
