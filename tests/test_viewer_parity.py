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
