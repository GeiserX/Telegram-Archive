"""The media viewer counts the whole chat, and Next loads the next page (#988).

The Photos & Videos tab showed the chat's total (120) while the lightbox opened
from its first tile read "1 of 50": it counted only the page the grid had
loaded, and Next stopped at the 50th item. Round videos count in the tab, so
the viewer steps through them too: the "of N" always equals the items Next and
Prev can reach, and every index from 1 to N shows exactly once. The template's
own gallery loader, tile handler, Next, Prev, counter text and arrow conditions
run here under node with a stubbed server.
"""

import re

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node

HTML = INDEX_HTML.read_text(encoding="utf-8")

PRELUDE = r"""
"use strict";
const assert = require('node:assert/strict');
const console = { error: () => {}, log: () => {}, warn: () => {} };
const ref = (value) => ({ value });
const computed = (get) => ({ get value() { return get() } });
const nextTick = (fn) => Promise.resolve().then(fn);
const selectedChat = ref({ ref: '123456789' });
const mediaGalleryTab = ref('photos');
const mediaGalleryItems = ref([]);
const mediaGalleryHasMore = ref(true);
const mediaGalleryCounts = ref({});
const mediaGalleryLoading = ref(false);
const mediaGalleryError = ref(false);
let mediaGalleryRequestSeq = 0;
let mediaGalleryEmptyPages = 0;
const galleryShownCount = () => mediaGalleryItems.value.length;
const loadMoreMediaIfInView = () => {};
const showToast = () => {};
const lightboxList = ref([]);
const lightboxIndex = ref(0);
const lightboxMedia = ref(null);
const lightboxOpen = ref(false);
const lightboxTotal = ref(0);
const mediaMessages = ref([]);
const showLightbox = () => { lightboxOpen.value = true; };
const resetLightboxZoom = () => {};
let JUMPS = 0;
const jumpToMessage = () => { JUMPS += 1; };
const t = (key, params = {}) => key.replace(/\{(\w+)\}/g, (_, name) => String(params[name]));
// TOTAL items, newest first, 50 a page, as /api/chats/<ref>/media pages them.
// ROUND holds the grid positions of round videos (video_note).
const PHOTOS = Array.from({ length: TOTAL }, (_, i) => ({ id: 1000 - i, message_id: 5000 - i, type: ROUND.includes(i) ? 'video_note' : 'photo', media_url: '/media/' + i }));
const PAGES = [];
let COUNTS_GATE = Promise.resolve();
let FAIL = 0;
let COUNTED = TOTAL;
const fetch = async (url) => {
    const parsed = new URL(url, 'https://archive.example');
    if (parsed.pathname.endsWith('/media/counts')) await COUNTS_GATE;
    if (parsed.pathname.endsWith('/media/counts')) return { ok: true, json: async () => ({ photo: COUNTED - ROUND.length, video_note: ROUND.length }) };
    const before = parsed.searchParams.get('before_id');
    PAGES.push(before);
    if (FAIL > 0) { FAIL -= 1; return { ok: false, status: 502 }; }
    const start = before ? PHOTOS.findIndex((p) => p.id === Number(before)) + 1 : 0;
    const items = PHOTOS.slice(start, start + 50);
    return { ok: true, json: async () => ({ items, has_more: start + 50 < PHOTOS.length }) };
};
"""


def _arrow_condition(handler: str) -> str:
    """The shipped ``v-if`` of the lightbox arrow button that calls ``handler``."""
    match = re.search(r'<button v-if="([^"]*)" @click\.stop="' + handler + '"', HTML)
    assert match, handler
    return match.group(1)


def _counter_expression() -> str:
    start = HTML.index('class="lightbox-control lightbox-counter">')
    body = HTML[start : HTML.index("</div>", start)]
    return body[body.index("{{") + 2 : body.index("}}")].strip()


def _program(total: int, round_videos: list, epilogue: str) -> str:
    parts = [f"const TOTAL = {total};\nconst ROUND = {round_videos};\n" + PRELUDE]
    if "const galleryLightboxList = " in HTML:
        parts.append(_extract_const_arrow_function(HTML, "galleryLightboxList", asynchronous=False))
    parts.append(_extract_const_arrow_function(HTML, "isLightboxVideo", asynchronous=False))
    parts.append(_extract_const_arrow_function(HTML, "loadMediaGallery", asynchronous=True))
    parts.append(_extract_const_arrow_function(HTML, "loadMediaCounts", asynchronous=True))
    parts.append(_extract_const_arrow_function(HTML, "openMediaItem", asynchronous=False))
    parts.append(_extract_const_arrow_function(HTML, "lightboxPrev", asynchronous=False))
    asynchronous = "const lightboxNext = async () =>" in HTML
    parts.append(_extract_const_arrow_function(HTML, "lightboxNext", asynchronous=asynchronous))
    start = HTML.index("const lightboxCount = computed(")
    parts.append(HTML[start : HTML.index("\n", start)])
    # What the screen shows: the counter text and whether each arrow is there.
    scope = "(lightboxMedia, lightboxIndex, lightboxCount) => "
    view = "[lightboxMedia.value, lightboxIndex.value, lightboxCount.value]"
    parts.append(f"const counterText = () => ({scope}({_counter_expression()}))(...{view});")
    next_if = _arrow_condition("lightboxNext")
    prev_if = _arrow_condition("lightboxPrev")
    parts.append(f"const hasNext = () => ({scope}({next_if}))(...{view});")
    parts.append(f"const hasPrev = () => ({scope}({prev_if}))(...{view});")
    parts.append(
        """
// Step with the arrows the screen shows, recording every counter text seen.
const walk = async () => {
    const seen = [counterText()];
    while (hasNext()) { await lightboxNext(); seen.push(counterText()); }
    const back = [counterText()];
    while (hasPrev()) { lightboxPrev(); back.push(counterText()); }
    return { seen, back };
};
const expected = (n) => Array.from({ length: n }, (_, i) => `${i + 1} of ${n}`);
"""
    )
    parts.append(
        ";(async () => {\n"
        + epilogue
        + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
    )
    return "\n".join(parts)


def test_a_chat_without_round_videos_steps_through_every_item_once() -> None:
    _run_node(
        _program(
            120,
            [],
            """
            await loadMediaCounts();
            await loadMediaGallery();
            assert.equal(mediaGalleryItems.value.length, 50);
            openMediaItem(mediaGalleryItems.value[0]);
            assert.equal(counterText(), '1 of 120', 'the counter does not show the tab total of 120');
            const { seen, back } = await walk();
            assert.deepEqual(seen, expected(120), 'Next did not show 1..120 once each');
            assert.equal(PAGES.length, 3, 'Next did not load the later gallery pages');
            assert.deepEqual(back, expected(120).reverse(), 'Prev did not step back to 1 through every index');
            """,
        )
    )


def test_round_videos_are_steps_too_so_both_numbers_agree() -> None:
    # Round videos at grid positions 2, 49 (the last item of the first page)
    # and 100. The tab says 123; the viewer must count and reach all 123.
    _run_node(
        _program(
            123,
            [2, 49, 100],
            """
            await loadMediaCounts();
            assert.equal(mediaGalleryCounts.value.photos, 123, 'the tab badge stopped counting round videos');
            await loadMediaGallery();
            openMediaItem(mediaGalleryItems.value[0]);
            assert.equal(counterText(), '1 of 123', 'the viewer total disagrees with the tab total of 123');
            const { seen, back } = await walk();
            assert.deepEqual(seen, expected(123), 'Next skipped an index or ended early');
            assert.deepEqual(back, expected(123).reverse(), 'Prev did not step back to 1 through every index');
            assert.equal(JUMPS, 0);
            """,
        )
    )


def test_a_round_video_plays_in_the_viewer_at_its_grid_place() -> None:
    _run_node(
        _program(
            123,
            [2, 49, 100],
            """
            await loadMediaCounts();
            await loadMediaGallery();
            const round = mediaGalleryItems.value[49];
            assert.equal(round.type, 'video_note');
            openMediaItem(round);
            assert.equal(JUMPS, 0, 'a round video tile jumped to the chat instead of opening the viewer');
            assert.equal(lightboxOpen.value, true);
            assert.equal(counterText(), '50 of 123');
            assert.equal(isLightboxVideo(lightboxMedia.value), true, 'the viewer has no player for a round video');
            // Next from the page's last item crosses the page boundary.
            await lightboxNext();
            assert.equal(counterText(), '51 of 123');
            assert.equal(PAGES.length, 2);
            """,
        )
    )


def test_a_total_that_arrives_after_the_viewer_opened_is_used() -> None:
    _run_node(
        _program(
            120,
            [],
            """
            let arrive;
            COUNTS_GATE = new Promise((resolve) => { arrive = resolve; });
            const counts = loadMediaCounts();
            await loadMediaGallery();
            openMediaItem(mediaGalleryItems.value[0]);
            assert.equal(counterText(), '1 of 50');
            arrive();
            await counts;
            assert.equal(counterText(), '1 of 120', 'the viewer kept the loaded length after the counts arrived');
            const { seen } = await walk();
            assert.deepEqual(seen, expected(120));
            """,
        )
    )


def test_late_counts_never_go_below_the_loaded_items_or_touch_another_viewer() -> None:
    _run_node(
        _program(
            40,
            [],
            """
            await loadMediaGallery();
            openMediaItem(mediaGalleryItems.value[0]);
            // The count was taken before the newest ten arrived.
            COUNTED = 30;
            await loadMediaCounts();
            assert.equal(mediaGalleryCounts.value.photos, 30);
            assert.equal(counterText(), '1 of 40');
            // A viewer opened from the chat has no gallery total.
            lightboxList.value = []; lightboxTotal.value = 0;
            mediaMessages.value = [{ id: 1 }, { id: 2 }];
            await loadMediaCounts();
            assert.equal(lightboxTotal.value, 0, 'the counts changed a viewer opened from the chat');
            """,
        )
    )


def test_items_the_grid_loaded_meanwhile_are_steps_without_a_request() -> None:
    _run_node(
        _program(
            80,
            [],
            """
            await loadMediaCounts();
            await loadMediaGallery();
            openMediaItem(mediaGalleryItems.value[49]);
            // The grid loads its last page while the viewer is open.
            await loadMediaGallery(true);
            assert.equal(mediaGalleryHasMore.value, false);
            assert.equal(PAGES.length, 2);
            await lightboxNext();
            assert.equal(counterText(), '51 of 80', 'Next ignored the items the grid already holds');
            assert.equal(hasNext(), true);
            assert.equal(PAGES.length, 2, 'Next asked for a page it did not need');
            """,
        )
    )


def test_a_failed_page_keeps_the_total_and_next() -> None:
    _run_node(
        _program(
            120,
            [],
            """
            await loadMediaCounts();
            await loadMediaGallery();
            openMediaItem(mediaGalleryItems.value[49]);
            FAIL = 5;
            await lightboxNext();
            assert.equal(counterText(), '50 of 120', 'a failed page reduced the total');
            assert.equal(hasNext(), true, 'a failed page hid Next');
            assert.equal(PAGES.length, 2, 'one press asked more than once after a failure');
            // The same press works once the server answers again.
            FAIL = 0;
            await lightboxNext();
            assert.equal(counterText(), '51 of 120');
            """,
        )
    )


def test_a_gallery_shorter_than_its_count_ends_at_its_last_item() -> None:
    _run_node(
        _program(
            60,
            [],
            """
            await loadMediaGallery();
            mediaGalleryCounts.value = { photos: 75 };
            openMediaItem(mediaGalleryItems.value[0]);
            assert.equal(counterText(), '1 of 75');
            for (let i = 0; i < 59; i++) await lightboxNext();
            assert.equal(counterText(), '60 of 75');
            await lightboxNext();
            assert.equal(counterText(), '60 of 60', 'the end of the gallery did not correct the total');
            assert.equal(hasNext(), false);
            """,
        )
    )
