"""A file the browser cannot show is not a file that is missing.

An SVG or a HEIC sent as a file made the preview fail, and the bubble then said
"missing from the archive disk" with no download. The page now asks the server
after a failed load, once per file. Only a 404 means missing. Any other failure
draws the file row with the name, the size and the download.

The handlers run here under node. The template of the bubble is compiled with
the page's own copy of Vue.
"""

import json

import pytest
from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node
from test_linked_message_frontend import _VUE_RUNTIME

HTML = INDEX_HTML.read_text(encoding="utf-8")

PRELUDE = """
const assert = require('node:assert/strict');
const requests = [];
let answer = async () => ({ status: 206 });
globalThis.fetch = (url, init) => { requests.push([url, init?.headers?.Range]); return answer(url); };
const console = { error: () => {} };
const messages = { value: [] };
const getMediaUrl = (msg) => msg.media?.url || '';
const photo = (url, id = 1) => ({ id, media: { type: 'photo', file_path: 'a.jpg', url } });
const settle = () => new Promise((resolve) => setImmediate(resolve));
"""


def _handlers() -> str:
    # A page without the check draws every failure as missing: the tests then
    # fail on what the row says, not on a name.
    names = [("fileIsGone", False), ("flagFailedMedia", True), ("handleImageError", False), ("handleMediaError", False)]
    found = [
        _extract_const_arrow_function(HTML, name, asynchronous=asynchronous)
        for name, asynchronous in names
        if f"const {name} = " in HTML
    ]
    return "const goneFiles = new Map();\n" + ";\n".join(found) + ";\n"


def _run(body: str, prelude: str = "") -> None:
    _run_node(
        '"use strict";\n'
        + prelude
        + PRELUDE
        + _handlers()
        + "(async () => {\n"
        + body
        + "\n})().catch((e) => { process.stderr.write(String(e.stack)); process.exit(1); });\n"
    )


@pytest.mark.parametrize("handler", ["handleImageError", "handleMediaError"])
@pytest.mark.parametrize(
    ("answer", "missing"),
    [
        ("({ status: 404 })", True),
        ("({ status: 200 })", False),
        ("({ status: 206 })", False),
        ("({ status: 416 })", False),
        ("({ status: 401 })", False),
        ("({ status: 403 })", False),
        ("({ status: 503 })", False),
        ("{ throw new TypeError('offline') }", False),
    ],
)
def test_only_a_404_says_missing(handler: str, answer: str, missing: bool) -> None:
    _run(
        f"""
        answer = async () => {answer};
        const msg = photo('/media/r1/5_photo');
        assert.equal(requests.length, 0);
        {handler}({{ target: {{}} }}, msg);
        await settle();
        assert.equal(!!msg.mediaLoadFailed, {json.dumps(missing)});
        assert.equal(!!msg.mediaPreviewFailed, {json.dumps(not missing)});
        assert.deepEqual(requests, [['/media/r1/5_photo', 'bytes=0-0']]);
        """
    )


def test_a_file_is_asked_for_once_after_a_clear_answer() -> None:
    _run(
        """
        for (const status of [404, 206, 503, 0]) {
            requests.length = 0;
            answer = async () => {
                if (!status) throw new TypeError('offline');
                return { status, ok: status === 206 };
            };
            const url = `/media/r1/${status}_photo`;
            const first = photo(url), again = photo(url), later = photo(url);
            handleImageError({ target: {} }, first);
            handleImageError({ target: {} }, again);
            await settle();
            // The chat was opened again: new rows, the same file.
            handleImageError({ target: {} }, later);
            await settle();
            // An error or no answer settles nothing, so the new row asks again.
            assert.equal(requests.length, [404, 206].includes(status) ? 1 : 2);
            for (const row of [first, again, later]) assert.equal(!!row.mediaLoadFailed, status === 404);
        }
        """
    )


def test_the_answer_reaches_the_rows_that_show_the_file_now() -> None:
    _run(
        """
        let reply;
        answer = () => new Promise((resolve) => { reply = resolve; });
        const old = photo('/media/r1/5_photo'), edited = photo('/media/r1/6_photo');
        handleImageError({ target: {} }, old);
        const fresh = photo('/media/r1/5_photo'), other = photo('/media/r1/7_photo');
        messages.value = [fresh, other];
        reply({ status: 206 });
        await settle();
        assert.equal(fresh.mediaPreviewFailed, true, 'a row that a jump replaced stays blank');
        assert.equal(other.mediaPreviewFailed, undefined);
        // An edit gave the row another file before the answer came.
        handleImageError({ target: {} }, edited);
        edited.media = { type: 'photo', url: '/media/r1/6_photo?v=2' };
        reply({ status: 404 });
        await settle();
        assert.equal(edited.mediaLoadFailed, undefined, 'the new file took the old one\\'s answer');
        """
    )


def test_a_link_card_picture_asks_nothing() -> None:
    _run(
        """
        const target = { style: {} };
        handleImageError({ target }, { media: { type: 'webpage', url: '/media/r1/5_webpage' } });
        await settle();
        assert.equal(target.style.display, 'none');
        assert.equal(requests.length, 0);
        """
    )


# The bubble's media block, compiled by the page's own Vue. Names the template
# reads and the test does not care about answer with an empty function.
MEDIA_START = '<div v-if="(msg.media?.file_path && !mediaUnavailable(msg)'
MEDIA_END = "<!-- The message body: the text, the link card and the reactions,"
DRAW = """
const draw = (msg, noDownload = false) => {
    const known = {
        msg, noDownload, index: 0, t: (key) => key, getMediaUrl, formatBytes: (n) => `${n} B`,
        mediaUnavailable: (m) => !!m.mediaLoadFailed, isMetadataOnlyMedia: () => false, isLockedAudio: () => false,
        isFirstInAlbum: (m) => !!m.album, getAlbumForMessage: (m) => m.album, isAudioFile: () => false,
        isImageDocument: (m) => (m.media.mime_type || '').startsWith('image/'), stickerKind: () => 'image',
        mediaDownloadUrl: (url) => `${url}?download=1`, getDocumentDisplayName: (m) => m.media.file_name,
        mediaSummaryLine: (media) => `${media.file_size} B`, MEDIA_TYPE_WORDS: { photo: 'Photo', sticker: 'Sticker' },
        hasTranscriptButton: () => false,
    };
    // Vue's own markers (__v_...) and a promise's then must read as absent.
    const absent = (k) => typeof k === 'symbol' || k.startsWith('__') || k === 'then';
    const read = (o, k) => k in o || absent(k) ? o[k] : () => '';
    const root = mount(TEMPLATE, () => new Proxy(known, {
        get: read,
        getOwnPropertyDescriptor: (o, k) => ({ configurable: true, enumerable: true, writable: true, value: read(o, k) }),
    }));
    const nodes = walk(root);
    return {
        text: nodes.map((n) => n.tag === '#comment' ? '' : n.text).join(' ').replace(/\\s+/g, ' ').trim(),
        links: nodes.filter((n) => n.tag === 'a').map((n) => n.props.href),
        previews: nodes.filter((n) => ['img', 'video'].includes(n.tag)).length,
        buttons: nodes.filter((n) => n.tag === 'button').length,
    };
};
"""


def _draw(body: str) -> None:
    start = HTML.index(MEDIA_START)
    block = HTML[start : HTML.index(MEDIA_END, start)]
    _run(body, _VUE_RUNTIME + f"const TEMPLATE = {json.dumps(block)};\n" + DRAW)


@pytest.mark.parametrize(
    ("kind", "mime"),
    [
        ("document", "image/svg+xml"),
        ("document", "image/heic"),
        ("photo", "image/jpeg"),
        ("animation", "video/mp4"),
        ("video_note", "video/mp4"),
        ("sticker", "image/webp"),
    ],
)
def test_a_preview_that_failed_becomes_the_file_row(kind: str, mime: str) -> None:
    _draw(
        f"""
        const media = {{ type: '{kind}', mime_type: '{mime}', file_name: 'sample.bin', file_path: 'x', file_size: 62, url: '/media/r1/5_x' }};
        assert.equal(draw({{ id: 5, media }}).previews, 1, 'a file that loads keeps its preview');
        const row = draw({{ id: 5, media, mediaPreviewFailed: true }});
        assert.equal(row.previews, 0);
        assert.match(row.text, /sample\\.bin/);
        assert.match(row.text, /· 62 B/);
        assert.deepEqual(row.links, ['/media/r1/5_x?download=1']);
        assert.deepEqual(draw({{ id: 5, media, mediaPreviewFailed: true }}, true).links, ['#'], 'a login without downloads got a link');
        """
    )


def test_an_album_tile_that_failed_still_opens_the_lightbox() -> None:
    _draw(
        """
        const tile = (id, more) => ({ ...photo(`/media/r1/${id}_photo`, id), ...more });
        const album = [tile(1), tile(2, { mediaPreviewFailed: true }), tile(3, { mediaLoadFailed: true })];
        const row = draw({ ...album[0], album });
        assert.equal(row.previews, 1);
        assert.equal(row.buttons, 2, 'the missing picture alone has nothing to open');
        """
    )
