"""The media viewer counts the whole chat, and Next loads the next page (#988).

The Photos & Videos tab showed the chat's total (120) while the lightbox opened
from its first tile read "1 of 50": it counted only the page the grid had
loaded, and Next stopped at the 50th item. The template's own gallery loader,
tile handler, Next and counter run here under node with a stubbed server.
"""

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node

HTML = INDEX_HTML.read_text(encoding="utf-8")

PRELUDE = """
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
const jumpToMessage = () => {};
// 120 photos, newest first, 50 a page, as /api/chats/<ref>/media pages them.
const PHOTOS = Array.from({ length: 120 }, (_, i) => ({ id: 1000 - i, message_id: 5000 - i, type: 'photo', media_url: '/media/' + i }));
const PAGES = [];
let VIDEO_NOTES = 0;
const fetch = async (url) => {
    const parsed = new URL(url, 'https://archive.example');
    if (parsed.pathname.endsWith('/media/counts')) return { ok: true, json: async () => ({ photo: 120, video_note: VIDEO_NOTES }) };
    const before = parsed.searchParams.get('before_id');
    PAGES.push(before);
    const start = before ? PHOTOS.findIndex((p) => p.id === Number(before)) + 1 : 0;
    const items = PHOTOS.slice(start, start + 50);
    return { ok: true, json: async () => ({ items, has_more: start + 50 < PHOTOS.length }) };
};
"""


def _program(epilogue: str) -> str:
    parts = [PRELUDE]
    if "const galleryLightboxList = " in HTML:
        parts.append(_extract_const_arrow_function(HTML, "galleryLightboxList", asynchronous=False))
    parts.append(_extract_const_arrow_function(HTML, "loadMediaGallery", asynchronous=True))
    parts.append(_extract_const_arrow_function(HTML, "loadMediaCounts", asynchronous=True))
    parts.append(_extract_const_arrow_function(HTML, "openMediaItem", asynchronous=False))
    asynchronous = "const lightboxNext = async () =>" in HTML
    parts.append(_extract_const_arrow_function(HTML, "lightboxNext", asynchronous=asynchronous))
    start = HTML.index("const lightboxCount = computed(")
    parts.append(HTML[start : HTML.index("\n", start)])
    parts.append(
        ";(async () => {\n"
        + epilogue
        + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
    )
    return "\n".join(parts)


def test_the_counter_shows_the_chat_total_and_next_loads_the_next_page() -> None:
    _run_node(
        _program(
            """
            await loadMediaCounts();
            await loadMediaGallery();
            assert.equal(mediaGalleryItems.value.length, 50);
            openMediaItem(mediaGalleryItems.value[0]);
            assert.equal(lightboxIndex.value, 0);
            assert.equal(lightboxCount.value, 120, 'the counter reads "1 of ' + lightboxCount.value + '", not the tab total of 120');
            for (let step = 0; step < 49; step += 1) await lightboxNext();
            assert.equal(lightboxIndex.value, 49);
            await lightboxNext();
            assert.equal(PAGES.length, 2, 'Next past the 50th item did not ask /media for the next page');
            assert.equal(lightboxIndex.value, 50, 'Next stopped at the last loaded item');
            assert.equal(lightboxMedia.value.id, PHOTOS[50].message_id);
            for (let step = 0; step < 80; step += 1) await lightboxNext();
            assert.equal(lightboxIndex.value, 119, 'Next did not reach the last photo of the chat');
            assert.equal(PAGES.length, 3);
            assert.equal(lightboxCount.value, 120);
            """
        )
    )


def test_round_videos_count_in_the_tab_but_not_in_the_viewer() -> None:
    # The grid shows round videos (a tile jumps to its message); the viewer
    # cannot show them, so its total leaves them out.
    _run_node(
        _program(
            """
            VIDEO_NOTES = 3;
            await loadMediaCounts();
            assert.equal(mediaGalleryCounts.value.photos, 123, 'the tab badge stopped counting round videos');
            await loadMediaGallery();
            openMediaItem(mediaGalleryItems.value[0]);
            assert.equal(lightboxCount.value, 120);
            """
        )
    )
