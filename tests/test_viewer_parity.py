"""Tablet layout, message actions, picture zoom and desktop shortcuts.

The functions run in node against the real code sliced out of the template.
Template wiring that node cannot run (a class binding, an attribute, a media
query) is checked as text, next to the behaviour it enables.
"""

import re
from pathlib import Path

from test_frontend_audit_fixes import _run_node
from test_frontend_bootstrap import _setup_function, _setup_slice

INDEX_HTML = Path(__file__).resolve().parents[1] / "telegram_archive" / "web" / "templates" / "index.html"


def _html() -> str:
    return INDEX_HTML.read_text(encoding="utf-8")


def _between(html: str, start: str, end: str) -> str:
    begin = html.index(start)
    return html[begin : html.index(end, begin)]


COMMON = r"""
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const computed = getter => ({ get value() { return getter(); } });
const watchers = [];
const watch = (source, cb) => watchers.push({ source, cb, last: source() });
const runWatchers = () => {
    for (const w of watchers) {
        const next = w.source();
        if (next !== w.last) { const prev = w.last; w.last = next; w.cb(next, prev); }
    }
};
const ticks = [];
const nextTick = (fn) => { if (fn) ticks.push(fn); return Promise.resolve(); };
const flushTicks = () => { while (ticks.length) ticks.shift()(); };
let now = 100000;
Date.now = () => now;
const timers = [];
const setTimeout = (fn, ms) => { const t = { fn, at: now + ms }; timers.push(t); return t; };
const clearTimeout = (t) => { const i = timers.indexOf(t); if (i >= 0) timers.splice(i, 1); };
const advance = (ms) => {
    now += ms;
    for (const t of [...timers]) if (t.at <= now) { clearTimeout(t); t.fn(); }
};
const mediaListeners = [];
let selection = { isCollapsed: true, toString: () => '', containsNode: () => false };
const window = {
    innerWidth: 1280,
    innerHeight: 800,
    matchMedia(query) {
        const max = Number(/max-width:\s*(\d+)px/.exec(query)[1]);
        return {
            get matches() { return window.innerWidth <= max; },
            addEventListener(type, fn) { mediaListeners.push(fn); },
        };
    },
    getSelection: () => selection,
};
const docListeners = {};
const makeEvent = (type, extra = {}) => ({
    type,
    defaultPrevented: false,
    stopped: false,
    preventDefault() { this.defaultPrevented = true; },
    stopPropagation() { this.stopped = true; },
    ...extra,
});
let openDialog = null;
const document = {
    addEventListener(type, fn) { (docListeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) { docListeners[type] = (docListeners[type] || []).filter(f => f !== fn); },
    dispatch(type, extra) {
        const event = makeEvent(type, extra);
        for (const fn of [...(docListeners[type] || [])]) fn(event);
        return event;
    },
    createElement: () => ({ click() {}, remove() {} }),
    body: { appendChild() {} },
    querySelector: () => openDialog,
};
"""

INFO_STUBS = r"""
const showMediaGallery = ref(false);
const mediaGalleryTab = ref(null);
const switchMediaTab = () => {};
let closed = 0;
const closeInfoPanel = () => { closed += 1; };
const openDeletedOnly = () => {};
const openEditedOnly = () => {};
"""


def test_info_panel_actions_close_the_overlay_below_desktop_width() -> None:
    html = _html()
    helper = _setup_slice(html, "const infoPanelCoversChat = ") if "const infoPanelCoversChat = " in html else ""
    functions = "\n".join(
        _setup_function(html, name)
        for name in ("const openSharedMedia = ", "const openDeletedOnlyFromInfo = ", "const openEditedOnlyFromInfo = ")
    )
    _run_node(
        COMMON
        + INFO_STUBS
        + helper
        + "\n"
        + functions
        + r"""
const runAll = () => {
    closed = 0;
    showMediaGallery.value = false;
    openSharedMedia('media');
    openDeletedOnlyFromInfo();
    openEditedOnlyFromInfo();
    return closed;
};
window.innerWidth = 820;
assert.equal(runAll(), 3, 'at tablet width the overlay would hide the gallery and the filter chip');
window.innerWidth = 1023;
assert.equal(runAll(), 3);
window.innerWidth = 390;
assert.equal(runAll(), 3);
window.innerWidth = 1024;
assert.equal(runAll(), 0, 'from 1024 px the panel is a column beside the chat');
"""
    )


def test_the_tablet_scrim_is_for_touch_only() -> None:
    html = _html()
    rules = re.findall(r"@media ([^{]*)\{\s*\.info-panel-scrim \{\s*display: block;", html)
    assert rules, "the scrim shows somewhere"
    for query in rules:
        assert "(pointer: coarse)" in query, "with a mouse a click on a message selects it for the panel"
    assert "@media (min-width: 768px) and (max-width: 1023px)" in html
    assert html.count('class="pane-resize-handle hidden lg:block"') == 2


LIGHTBOX_STUBS = r"""
const lightboxMedia = ref({ id: 1 });
const isLightboxImage = () => true;
const lightboxImage = ref(null);
const lightboxVideo = ref(null);
const pointer = (extra = {}) => ({
    pointerId: 1, pointerType: 'mouse', button: 0, clientX: 0, clientY: 0,
    currentTarget: { setPointerCapture() {}, releasePointerCapture() {} },
    preventDefault() {},
    ...extra,
});
"""


def _lightbox_program(body: str) -> str:
    html = _html()
    section = _between(
        html, "                const lightboxZoom = ref(1)", "                // The caption of the picture's message"
    )
    return COMMON + LIGHTBOX_STUBS + section + "\n" + body


def test_a_zoomed_picture_pans_only_to_its_own_edges() -> None:
    _run_node(
        _lightbox_program(r"""
lightboxImage.value = { offsetWidth: 400, offsetHeight: 300 };
toggleLightboxZoom();
assert.equal(lightboxZoom.value, 2);
onLightboxPointerDown(pointer());
onLightboxPointerMove(pointer({ clientX: 4000, clientY: 2000 }));
assert.equal(lightboxPanX.value, 200, 'half of the 400 px overhang');
assert.equal(lightboxPanY.value, 150);
onLightboxPointerUp(pointer());
lightboxZoomOut();
assert.equal(lightboxZoom.value, 1.5);
assert.equal(lightboxPanX.value, 100, 'zooming out pulls the picture back in');
assert.equal(lightboxPanY.value, 75);
""")
    )


def test_wheel_zoom_follows_the_distance_scrolled() -> None:
    _run_node(
        _lightbox_program(r"""
const wheel = (deltaY, deltaMode = 0) => ({ deltaY, deltaMode, preventDefault() {} });
for (let i = 0; i < 8; i += 1) onLightboxWheel(wheel(-4));
assert.ok(lightboxZoom.value > 1 && lightboxZoom.value < 1.2,
    `eight small trackpad steps stay a small zoom, got ${lightboxZoom.value}`);
resetLightboxZoom();
onLightboxWheel(wheel(-100));
assert.ok(lightboxZoom.value > 1.15, 'one mouse-wheel notch still zooms visibly');
resetLightboxZoom();
onLightboxWheel(wheel(-3, 1));
assert.ok(lightboxZoom.value > 1.05, 'a wheel that counts in lines zooms too');
onLightboxWheel(wheel(100000));
assert.equal(lightboxZoom.value, 1, 'never below 100%');
""")
    )


def test_the_template_keeps_tap_zones_off_a_zoomed_picture_and_the_mouse_drag_ours() -> None:
    html = _html()
    image = _between(html, '<img v-if="lightboxMedia && isLightboxImage(lightboxMedia)"', ">")
    assert 'draggable="false"' in image and "@dragstart.prevent" in image, "a native image drag cancels the pan"
    zones = re.findall(r'<div v-if="[^"]*" class="lightbox-tap [\s\S]*?></div>', html)
    assert len(zones) == 2
    for zone in zones:
        assert ":class=\"{ 'is-zoomed': lightboxZoom > 1 }\"" in zone, "a tap meant for panning moved to the next item"
        assert '@pointerdown="onLightboxPointerDown"' in zone, "a pinch that starts on a zone still zooms"
    assert re.search(r"\.lightbox-tap\.is-zoomed \{\s*pointer-events: none;", html)


MENU_STUBS = r"""
const chatMenuOpen = ref(false);
const mainMenuOpen = ref(false);
const closeMainMenu = () => { mainMenuOpen.value = false; };
const selectedChat = ref({ ref: 'chat-a' });
const messages = ref([]);
const showInfoPanel = ref(false);
const closeInfoPanel = () => { showInfoPanel.value = false; };
const showToast = () => {};
const copyText = () => {};
const copyMessageLink = () => {};
const getMediaUrl = () => null;
const isVideoMedia = () => false;
const openMedia = () => {};
const noDownload = ref(false);
const mediaDownloadUrl = url => url;
const jumpToReply = () => {};
const getForwardName = msg => msg.raw_data?.forward_from_name || null;
const hasForwardHeader = msg => Boolean(msg.forward_from_id || getForwardName(msg) || msg.raw_data?.forward_origin);
const getForwardOriginChat = msg => (msg.raw_data?.forward_origin ? { ref: 'origin-chat' } : null);
const openForwardOrigin = () => {};
const toggleMessageVersions = () => {};
const openSenderInfo = () => {};
const openMessageInfo = () => {};
const row = { isConnected: true, focus() {} };
const otherRow = { isConnected: true, focus() {} };
const plain = { closest: () => null };
const link = { closest: sel => (sel.split(',').some(s => s.trim().startsWith('a')) ? {} : null) };
const rightClick = (extra = {}) => makeEvent('contextmenu', {
    target: plain, currentTarget: row, clientX: 120, clientY: 700, shiftKey: false, ...extra,
});
const msgA = { id: 1, text: 'Trail log', sender_id: 5, date: '2026-01-02T10:00:00' };
const msgB = { id: 2, text: 'Second', sender_id: 6, date: '2026-01-02T10:01:00' };
"""


def _menu_program(body: str) -> str:
    html = _html()
    section = _between(
        html, "                // ---- Read-only message actions", "                // Global audio player (#250)"
    )
    return COMMON + MENU_STUBS + section + "\n" + body


def test_right_click_on_a_link_a_selection_or_with_shift_keeps_the_browser_menu() -> None:
    _run_node(
        _menu_program(r"""
let event = rightClick({ target: link });
openMessageMenu(msgA, event);
assert.equal(event.defaultPrevented, false, 'a link keeps Open in new tab and Copy link address');
assert.equal(messageMenu.value, null);

now += 2000;
selection = { isCollapsed: false, toString: () => 'more notes', containsNode: el => el === row };
event = rightClick();
openMessageMenu(msgA, event);
assert.equal(event.defaultPrevented, false, 'text selected in this message keeps the native Copy');
assert.equal(messageMenu.value, null);

now += 2000;
selection = { isCollapsed: false, toString: () => 'elsewhere', containsNode: el => el === otherRow };
event = rightClick();
openMessageMenu(msgA, event);
assert.equal(event.defaultPrevented, true, 'a selection in another message does not stop this menu');
assert.equal(messageMenu.value.msg, msgA);
closeMessageMenu(false);

now += 2000;
selection = { isCollapsed: true, toString: () => '', containsNode: () => false };
event = rightClick({ shiftKey: true });
openMessageMenu(msgA, event);
assert.equal(event.defaultPrevented, false, 'Shift+right-click is always the browser menu');
assert.equal(messageMenu.value, null);
""")
    )


def test_a_quick_second_right_click_opens_the_menu_again() -> None:
    _run_node(
        _menu_program(r"""
openMessageMenu(msgA, rightClick());
assert.equal(messageMenu.value.msg, msgA);
closeMessageMenu(false);
now += 150;
const event = rightClick({ currentTarget: otherRow });
openMessageMenu(msgB, event);
assert.equal(event.defaultPrevented, true);
assert.ok(messageMenu.value, 'the long-press guard must not swallow a mouse right-click');
assert.equal(messageMenu.value.msg, msgB);
""")
    )


def test_forwarded_from_is_offered_only_when_the_origin_chat_can_open() -> None:
    _run_node(
        _menu_program(r"""
const ids = () => messageMenuActions.value.map(a => a.id);
openMessageMenu({ ...msgA, forward_from_id: 7100003, raw_data: { forward_from_name: 'Sender A' } }, rightClick());
assert.ok(!ids().includes('forward'), 'a forward from a user has no origin chat to open');
closeMessageMenu(false);
now += 2000;
openMessageMenu({ ...msgA, raw_data: { forward_origin: { chat_id: 9, message_id: 3 } } }, rightClick());
assert.ok(ids().includes('forward'));
""")
    )


def test_the_menu_closes_when_the_chat_changes_or_the_window_crosses_the_phone_width() -> None:
    _run_node(
        _menu_program(r"""
openMessageMenu(msgA, rightClick());
assert.ok(messageMenu.value);
selectedChat.value = { ref: 'chat-b' };
runWatchers();
assert.equal(messageMenu.value, null, 'a link copied from it would name the new chat with the old message');

now += 2000;
openMessageMenu(msgA, rightClick());
assert.ok(messageMenu.value);
assert.equal(messageMenu.value.sheet, false);
window.innerWidth = 700;
assert.ok(mediaListeners.length > 0, 'the phone breakpoint is watched');
mediaListeners.forEach(fn => fn({ matches: true }));
assert.equal(messageMenu.value, null, 'a popover never turns into a 60 px sheet');
""")
    )


def test_the_popover_stays_inside_the_window_by_its_measured_height() -> None:
    _run_node(
        _menu_program(r"""
openMessageMenu(msgA, rightClick({ clientX: 1250, clientY: 760 }));
messageMenuEl.value = { offsetWidth: 260, offsetHeight: 400, querySelector: () => ({ focus() {} }) };
flushTicks();
const style = messageMenuStyle.value;
assert.equal(style.top, `${800 - 400 - 8}px`, 'an eight-item menu ends above the bottom edge');
assert.equal(style.left, `${1280 - 260 - 8}px`);
""")
    )


def test_lifting_the_finger_after_a_long_press_does_not_run_a_menu_item() -> None:
    _run_node(
        _menu_program(r"""
window.innerWidth = 390;
const press = { pointerType: 'touch', target: plain, currentTarget: row, clientX: 60, clientY: 400 };
startMessageLongPress(msgA, press);
advance(500);
assert.ok(messageMenu.value, 'a 500 ms hold opens the sheet');
assert.equal(messageMenu.value.sheet, true);

// The same press may also fire a contextmenu: no second menu, no native one.
const late = rightClick({ currentTarget: row });
openMessageMenu(msgA, late);
assert.equal(late.defaultPrevented, true);
assert.equal(messageMenu.value.msg, msgA);

document.dispatch('pointerup');
const lift = document.dispatch('click');
assert.equal(lift.defaultPrevented, true, 'the click under the lifted finger is swallowed');
assert.equal(lift.stopped, true);

advance(600);
const tap = document.dispatch('click');
assert.equal(tap.defaultPrevented, false, 'a later, real tap on an item works');
""")
    )


def test_a_cancelled_long_press_or_one_that_selected_text_leaves_clicks_alone() -> None:
    _run_node(
        _menu_program(r"""
window.innerWidth = 390;
const press = { pointerType: 'touch', target: plain, currentTarget: row, clientX: 60, clientY: 400 };
startMessageLongPress(msgA, press);
advance(500);
assert.ok(messageMenu.value);
document.dispatch('pointercancel');
advance(10);
assert.equal(document.dispatch('click').defaultPrevented, false, 'no click follows a cancel, so none is swallowed');
closeMessageMenu(false);

now += 5000;
startMessageLongPress(msgA, press);
selection = { isCollapsed: false, toString: () => 'Trail', containsNode: el => el === row };
advance(500);
assert.equal(messageMenu.value, null, 'the system selection handles own a press that selected text');
""")
    )


def test_the_template_lets_the_native_menu_through_and_names_the_full_date() -> None:
    html = _html()
    assert '@contextmenu="openMessageMenu(msg, $event)"' in html
    assert '@contextmenu.prevent="openMessageMenu' not in html, "openMessageMenu decides when to prevent"
    head = _between(html, '<div class="message-menu-head">', "</div>")
    assert "formatDateTitle(messageMenu.msg.date)" in head, "today's messages showed the time twice"
    assert 'role="menu" aria-label="Message actions"' in html
    assert "[() => messageMenu.value, () => closeMessageMenu()]" in html, "Back closes the menu"


SHORTCUT_STUBS = r"""
const isAuthenticated = ref(true);
const searchInput = ref({ focus() {}, select() {} });
const selectedChat = ref(null);
const filteredChats = ref([{ ref: 'a' }, { ref: 'b' }, { ref: 'c' }]);
const selectChat = chat => { selectedChat.value = chat; };
let searchOpened = 0;
const openChatSearch = () => { searchOpened += 1; };
const lightboxOpen = ref(false);
const messageMenu = ref(null);
const confirmState = ref(null);
const mainMenuOpen = ref(false);
const chatMenuOpen = ref(false);
const selectionMode = ref(false);
const selectAllLoaded = () => {};
const field = { closest: sel => (sel.includes('input') ? {} : null) };
const page = { closest: () => null };
const key = (k, extra = {}) => makeEvent('keydown', {
    key: k, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, target: page, ...extra,
});
"""


def _shortcut_program(body: str) -> str:
    html = _html()
    section = _between(
        html,
        "                const shortcutIsTyping = ",
        "                window.addEventListener('keydown', handleViewerShortcut)",
    )
    return COMMON + SHORTCUT_STUBS + section + "\n" + body


def test_ctrl_f_opens_the_chat_search_only_with_a_chat_open() -> None:
    _run_node(
        _shortcut_program(r"""
let event = key('f', { ctrlKey: true });
handleViewerShortcut(event);
assert.equal(event.defaultPrevented, false, 'with no chat the browser keeps find in page');

selectedChat.value = { ref: 'b' };
event = key('f', { metaKey: true });
handleViewerShortcut(event);
assert.equal(event.defaultPrevented, true);
assert.equal(searchOpened, 1);

lightboxOpen.value = true;
event = key('f', { ctrlKey: true });
handleViewerShortcut(event);
assert.equal(event.defaultPrevented, false, 'focus must not move behind the lightbox');
assert.equal(searchOpened, 1);

lightboxOpen.value = false;
for (const k of ['k', '/']) {
    event = key(k, { ctrlKey: k === 'k' });
    handleViewerShortcut(event);
    assert.equal(event.defaultPrevented, false, `${k} stays the browser's`);
}
""")
    )


def test_alt_arrows_switch_chats_only_outside_fields_and_overlays() -> None:
    _run_node(
        _shortcut_program(r"""
selectedChat.value = { ref: 'b' };
let event = key('ArrowDown', { altKey: true, target: field });
handleViewerShortcut(event);
assert.equal(event.defaultPrevented, false, 'Option+Down moves the caret in a field');
assert.equal(selectedChat.value.ref, 'b');

messageMenu.value = { msg: { id: 1 } };
event = key('ArrowDown', { altKey: true });
handleViewerShortcut(event);
assert.equal(selectedChat.value.ref, 'b', 'the chat under an open menu stays');
messageMenu.value = null;

lightboxOpen.value = true;
handleViewerShortcut(key('ArrowUp', { altKey: true }));
assert.equal(selectedChat.value.ref, 'b', 'the chat under the lightbox stays');
lightboxOpen.value = false;

openDialog = {};
handleViewerShortcut(key('ArrowUp', { altKey: true }));
assert.equal(selectedChat.value.ref, 'b', 'a dialog owns the keys');
openDialog = null;

event = key('ArrowDown', { altKey: true });
handleViewerShortcut(event);
assert.equal(selectedChat.value.ref, 'c');
assert.equal(event.defaultPrevented, true);

event = key('ArrowDown', { altKey: true });
handleViewerShortcut(event);
assert.equal(selectedChat.value.ref, 'c', 'the last chat has no next');
assert.equal(event.defaultPrevented, false);
""")
    )


def test_archive_history_surfaces_stay_in_the_message_renderer() -> None:
    html = _html()
    # The parity pass must not hide the archive-only surfaces the viewer exists
    # for: deletions, edit versions, reaction history, transcripts and media.
    for marker in (
        "isDeletedFolded(msg)",
        "version_count",
        "messageVersions",
        "reaction",
        "transcript",
        "getMediaUrl(msg)",
    ):
        assert marker in html, marker
