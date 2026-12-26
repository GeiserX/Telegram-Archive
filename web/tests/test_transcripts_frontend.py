"""Voice transcripts in the page: the bubble, the voice gallery and search hits.

The markup is checked as text. The behaviour is the transcript block of the
template, lifted verbatim and run under node with a stubbed ``localStorage``
and ``fetch``.
"""

import json
import re
import unittest

from page import INDEX_HTML, rust_strings
from test_frontend_audit_fixes import _run_node

BLOCK_START = "                // Voice transcripts (docs/TRANSCRIPTION.md"


BLOCK_END = "                // End of the voice transcript block.\n"


def _html() -> str:
    return INDEX_HTML.read_text(encoding="utf-8")


def _between(html: str, start: str, end: str) -> str:
    begin = html.index(start)
    return html[begin : html.index(end, begin)]


def _audio_bubble(html: str) -> str:
    return _between(html, '<div v-else-if="isAudioFile(msg)"', "<!-- GIFs / Animations")


def _round_video(html: str) -> str:
    return _between(
        html,
        "<div v-else-if=\"msg.media?.type === 'video_note' && !msg.mediaPreviewFailed\">",
        "<!-- Videos - click to open",
    )


def _video(html: str) -> str:
    return _between(html, "<!-- Videos - click to open in lightbox -->", "<!-- Stickers")


def _file(html: str) -> str:
    return _between(html, "<!-- Other documents / files -->", "<!-- Text with clickable links")


def _assert_accessible_toggle(test: unittest.TestCase, block: str) -> None:
    """The bubble's button is the audio bubble's: named, tied to its region, busy while loading."""
    button = block[block.index("<button v-if=") :]
    button = button[: button.index("</button>")]
    test.assertIn("hasTranscriptButton(msg)", button)
    test.assertIn('type="button"', button)
    test.assertIn('@click.stop="pressTranscript(msg)"', button)
    test.assertIn(":aria-expanded=\"isTranscriptExpanded(msg) ? 'true' : 'false'\"", button)
    test.assertIn(':aria-controls="transcriptRegionId(msg)"', button)
    test.assertIn(":aria-busy=\"transcriptStatus(msg) === 'loading' ? 'true' : 'false'\"", button)
    test.assertIn("t('Hide transcript') : t('Show transcript')", button)
    test.assertIn('class="transcript-loop"', button)
    region = block[block.index(':id="transcriptRegionId(msg)"') :]
    test.assertEqual(block.count(':id="transcriptRegionId(msg)"'), 1)
    test.assertIn('<p class="transcript-text', region)
    test.assertIn("transcriptErrorText(msg)", region)
    # Several versions: "1 of 2" at the end of the text steps through them.
    test.assertIn('@click.stop="nextTranscript(msg)"', region)


class TestBubbleMarkup(unittest.TestCase):
    def test_the_audio_bubble_button_is_an_accessible_toggle(self):
        bubble = _audio_bubble(_html())
        button = _between(bubble, '<button v-if="hasTranscriptButton(msg)"', "</button>")
        self.assertIn('type="button"', button)
        # hit-40: a 40px touch target around the 32px square.
        self.assertIn('class="transcript-btn hit-40"', button)
        self.assertIn(":aria-expanded=\"isTranscriptExpanded(msg) ? 'true' : 'false'\"", button)
        self.assertIn(':aria-controls="transcriptRegionId(msg)"', button)
        self.assertIn(":aria-busy=\"transcriptStatus(msg) === 'loading' ? 'true' : 'false'\"", button)
        self.assertIn("t('Hide transcript') : t('Show transcript')", button)
        # The waveform glyph, a chevron up once the text is open, and a small dot
        # when the transcript failed; aria-expanded carries the state.
        self.assertIn('<svg v-else class="transcript-icon"', button)
        self.assertIn(
            '<svg v-if="isTranscriptExpanded(msg) && transcriptStatus(msg) === \'done\'" class="transcript-icon"',
            button,
        )
        self.assertIn('<span v-if="transcriptStatus(msg) === \'error\'" class="transcript-dot"', button)
        self.assertNotIn("A→", button)
        self.assertIn('class="transcript-loop"', button)
        self.assertIn('pathLength="100"', button)

    def test_the_button_sits_on_the_waveform_row_and_the_text_under_it(self):
        bubble = _audio_bubble(_html())
        row_end = bubble.index("<!-- The transcript under the row")
        self.assertLess(bubble.index('<button v-if="hasTranscriptButton(msg)"'), row_end)
        region = bubble[row_end:]
        self.assertIn(':id="transcriptRegionId(msg)"', region)
        self.assertIn('<p class="transcript-text', region)
        self.assertIn("whitespace-pre-wrap", region)
        # No line cap and no "show more": a long transcript makes the bubble taller.
        for cap in ("line-clamp", "truncate", "max-h-", "Show more"):
            self.assertNotIn(cap, _between(region, '<p class="transcript-text', "</p>"))
        self.assertIn("transcriptErrorText(msg)", region)
        # No heading line and no select inside the bubble: the text straight
        # under the row, and a "Version 1 of 2" chip at its end.
        self.assertNotIn("<select", region)
        self.assertNotIn(">Transcript</span>", region)
        self.assertIn('class="transcript-version hit-40"', region)
        self.assertIn("{{ t('Version {version}', { version: transcriptVersionLabel(msg) }) }}", region)
        # The transcript's own paragraph direction, so a right-to-left one reads right.
        # The text inside carries none of its own: dir="auto" on the body skips a
        # child with its own dir, and resolved left-to-right for every transcript.
        self.assertIn('class="transcript-body" dir="auto"', region)
        self.assertNotIn('<p dir="auto" class="transcript-text', _html())
        self.assertNotIn('<p dir="auto" class="transcript-note', _html())

    def test_the_time_does_not_ride_a_right_to_left_transcript(self):
        """An RTL transcript's last line ends on the left, away from the time."""
        html = _html()
        rides = html[html.index("const metaRidesTranscript = (msg) => {") :]
        rides = rides[: rides.index("\n                }\n")]
        self.assertIn("if (transcriptIsRtl(msg)) return false", rides)

    def test_the_round_video_keeps_its_circle_and_the_button_sits_on_the_corner(self):
        block = _round_video(_html())
        self.assertIn('v-show="!isTranscriptExpanded(msg)"', block)
        self.assertIn('class="round-video gif-video cursor-pointer"', block)
        overlay = _between(block, "transcript-btn--overlay", "</button>")
        self.assertIn(":class=\"isOwnMessage(msg) ? 'left-1' : 'right-1'\"", overlay)
        self.assertIn(':aria-controls="transcriptRegionId(msg)"', overlay)
        # Expanded, it becomes a voice bubble with a placeholder waveform.
        self.assertIn('v-for="(h, i) in transcriptPlaceholderBars"', block)
        self.assertIn('<p class="transcript-text', block)
        self.assertEqual(block.count(':id="transcriptRegionId(msg)"'), 1)

    def test_a_video_carries_the_button_over_the_corner_and_the_text_under_the_player(self):
        block = _video(_html())
        _assert_accessible_toggle(self, block)
        overlay = _between(block, "<button v-if=", "</button>")
        self.assertIn('class="transcript-btn transcript-btn--overlay hit-40"', overlay)
        self.assertIn(":class=\"isOwnMessage(msg) ? 'left-1' : 'right-1'\"", overlay)
        # Beside the button that opens the lightbox, never inside it, and no
        # ancestor opens it either, so the press must not open it too.
        opener = block.index('<button type="button" class="video-open')
        opener_end = block.index("</button>", opener)
        toggle = block.index("<button v-if=")
        self.assertIn('@click="openMedia(msg)"', block[opener:opener_end])
        self.assertEqual(block.count("openMedia(msg)"), 1)
        self.assertLess(opener_end, toggle)
        self.assertLess(block.index("</button>", toggle), block.index(':id="transcriptRegionId(msg)"'))

    def test_a_file_carries_the_button_beside_its_name_and_the_text_under_it(self):
        block = _file(_html())
        _assert_accessible_toggle(self, block)
        self.assertIn('<button v-if="hasTranscriptButton(msg)" type="button"', block)
        # A button inside the download link would be invalid markup and a nested control.
        link = _between(block, "<a :href=", "</a>")
        self.assertNotIn("<button", link)
        self.assertLess(block.index("</a>"), block.index("<button v-if="))

    def test_a_done_transcript_with_no_text_says_no_speech_detected(self):
        """Silence comes back as an empty text; the bubble says so in the error states' grey, as the official apps do."""
        html = _html()
        pairs = re.findall(
            r'<p class="transcript-text[^\n]*v-if="selectedTranscript\(msg\)\.text"></p>\n'
            r" *<p v-else class=\"transcript-note italic\">\{\{ t\('No speech detected'\) \}\}</p>",
            html,
        )
        self.assertEqual(len(pairs), 4)
        self.assertEqual(len(pairs), html.count('class="transcript-text text-sm'))
        # The same 13px time-coloured style as the failed and skipped reasons,
        # never the warning colour.
        self.assertIn('class="transcript-note">{{ transcriptErrorText(msg) }}</p>', html)

    def test_a_polite_live_region_announces_the_result(self):
        html = _html()
        self.assertIn(
            '<div class="sr-only" role="status" aria-live="polite" aria-atomic="true">{{ transcriptAnnouncement }}</div>',
            html,
        )

    def test_the_nudge_names_the_variable_and_links_akou(self):
        banner = _between(_html(), '<div v-if="transcriptNudgeVisible"', "<!-- Pinned Message Banner")
        self.assertIn("Voice messages can be transcribed automatically.", banner)
        self.assertIn("TRANSCRIPTION_URL", banner)
        self.assertIn('href="https://github.com/GeiserX/akou"', banner)
        self.assertIn('@click="dismissTranscriptNudge"', banner)

    def test_the_header_toggle_and_the_settings_row(self):
        html = _html()
        toggle = _between(html, '<button v-if="transcriptionState.enabled"', "</button>")
        self.assertIn('@click="toggleExpandAllTranscripts"', toggle)
        self.assertIn(":aria-pressed=", toggle)
        self.assertIn("t('Collapse all transcripts') : t('Expand all transcripts')", toggle)
        # Archive status: a "Voice transcripts" row, the engine as a link or the
        # state in words as its value, and how to set one up when none is set.
        self.assertIn('<span v-else class="tg-row-value">{{ transcriptionSettingText }}</span>', html)
        self.assertIn(
            'class="tg-row-value text-tg-accent-soft hover:underline">{{ transcriptionSettingText }}</a>', html
        )
        self.assertIn(':href="TRANSCRIPTION_DOCS_URL"', html)

    def test_the_button_styles_read_theme_tokens(self):
        html = _html()
        css = _between(html, ".transcript-btn {", "@media (prefers-reduced-motion: reduce)")
        # The bubble side's link colour on its quote tint, measured in every palette.
        self.assertIn("color: rgb(var(--tg-quote));", css)
        self.assertIn("background: var(--tg-quote-bg);", css)
        # The overlay's white-on-scrim is the media pill's tokens, like the other media overlays.
        self.assertIn("color: var(--tg-media-meta-fg);", css)
        self.assertIn("background: var(--tg-media-meta-bg);", css)
        self.assertEqual(re.findall(r"#[0-9a-fA-F]{3,6}\b", css), [])

    def test_the_setup_returns_what_the_markup_uses(self):
        html = _html()
        returned = html[html.rindex("return {") :]
        for name in (
            "transcriptionState",
            "transcriptionSettingText",
            "transcriptPlaceholderBars",
            "transcriptAnnouncement",
            "transcriptRegionId",
            "hasTranscriptButton",
            "transcriptStatus",
            "isTranscriptExpanded",
            "showTranscriptText",
            "selectedTranscript",
            "doneTranscripts",
            "pickTranscript",
            "transcriptCaption",
            "transcriptTitle",
            "transcriptErrorText",
            "transcriptHtml",
            "pressTranscript",
            "transcriptsExpandedForChat",
            "toggleExpandAllTranscripts",
            "transcriptNudgeVisible",
            "dismissTranscriptNudge",
        ):
            self.assertIn(f"                    {name},\n", returned, name)


PRELUDE = r"""
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const computed = getter => ({ get value() { return getter(); } });
const stored = new Map(Object.entries(__STORED__));
const localStorage = { getItem: k => stored.has(k) ? stored.get(k) : null, setItem: (k, v) => stored.set(k, String(v)) };
const messages = ref([]);
const messageHighlight = ref(null);
const mediaGalleryItems = ref([]);
const selectedChat = ref({ ref: 'refA' });
const toasts = [];
const showToast = message => toasts.push(message);
const t = (key, params) => key.replace(/\{(\w+)\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match);
const requests = [];
let respond = () => ({ ok: true, json: async () => ({}) });
const fetch = async (url, init) => { requests.push([url, (init && init.method) || 'GET']); return respond(url, init); };
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const done = (id, extra = {}) => ({ id, status: 'done', text: `text ${id}`, source: 'akou', engine_name: 'akou',
    models: ['parakeet-v3'], preset: 'auto', language: 'es', completed_at: '2026-01-02T03:04:05', ...extra });
const voice = (id, transcripts) => ({ id, media: { id: `${id}_voice`, type: 'voice', transcripts } });
"""


def _script(body: str, stored: dict | None = None) -> str:
    block = _between(_html(), BLOCK_START, BLOCK_END)
    prelude = PRELUDE.replace("__STORED__", json.dumps(stored or {}))
    wrapped = ";(async () => {\n" + body + "\n})().catch(e => { console.error(e); process.exit(1); });"
    return "\n".join([prelude, block, wrapped])


def test_the_states_follow_the_design_table() -> None:
    _run_node(
        _script(
            """
            const none = voice(1, [])
            assert.equal(hasTranscriptButton(none), false, 'feature off: no button')
            transcriptionState.value = { enabled: true, configured: false }
            assert.equal(hasTranscriptButton(none), true)
            assert.equal(transcriptStatus(none), 'unconfigured')
            transcriptionState.value = { enabled: true, configured: true }
            assert.equal(transcriptStatus(none), 'none')
            transcriptionState.value = { enabled: true, configured: false }
            const stuck = voice(11, [{ id: 12, status: 'queued' }])
            assert.equal(transcriptStatus(stuck), 'unconfigured', 'no stroke on a row that cannot move')
            assert.equal(transcriptStatus(voice(12, [{ id: 13, status: 'queued' }, done(4)])), 'done')
            transcriptionState.value = { enabled: true, configured: true }
            assert.equal(transcriptStatus(stuck), 'loading')
            assert.equal(transcriptStatus(voice(2, [{ id: 5, status: 'queued' }])), 'loading')
            assert.equal(transcriptStatus(voice(3, [{ id: 5, status: 'running' }, done(4)])), 'loading')
            assert.equal(transcriptStatus(voice(4, [done(4)])), 'done')
            assert.equal(transcriptStatus(voice(5, [{ id: 6, status: 'failed', error: 'submit_failed' }, done(4)])), 'done')
            const skipped = voice(6, [{ id: 7, status: 'skipped', error: 'longer than the 1800 second limit' }])
            assert.equal(transcriptStatus(skipped), 'error')
            assert.equal(transcriptErrorText(skipped), 'Longer than the 30 minute limit')
            assert.equal(transcriptErrorText(voice(7, [{ id: 8, status: 'failed', error: 'file_missing' }])), 'The audio file is missing')
            // Every media with sound shows the button before any row exists.
            assert.equal(hasTranscriptButton({ id: 8, media: { id: '8_audio', type: 'audio' } }), true)
            assert.equal(hasTranscriptButton({ id: 9, media: { id: '9_video', type: 'video' } }), true)
            assert.equal(hasTranscriptButton({ id: 14, media: { id: '14_document', type: 'document', mime_type: 'audio/flac' } }), true)
            assert.equal(hasTranscriptButton({ id: 15, media: { id: '15_document', type: 'document', mime_type: 'Video/x-matroska' } }), true)
            // No sound, no button: a PDF, a document with no mime type, a GIF-style clip.
            assert.equal(hasTranscriptButton({ id: 16, media: { id: '16_document', type: 'document', mime_type: 'application/pdf' } }), false)
            assert.equal(hasTranscriptButton({ id: 17, media: { id: '17_document', type: 'document' } }), false)
            assert.equal(hasTranscriptButton({ id: 18, media: { id: '18_animation', type: 'animation' } }), false)
            // A row found another way still shows, whatever the type.
            assert.equal(hasTranscriptButton({ id: 19, media: { id: '19_photo', type: 'photo', transcripts: [done(1)] } }), true)
            assert.equal(hasTranscriptButton({ id: 10, media: { id: '10_video_note', type: 'video_note' } }), true)
            // A no-download login reads no transcript; the routes would answer 403.
            assert.equal(hasTranscriptButton({ id: 13, media: { id: '13_voice', type: 'voice', no_download: true } }), false)
            """
        )
    )


def test_the_bubble_rule_is_the_drains_rule() -> None:
    """The template's isTranscribable mirrors is_transcribable in rust/crates/ta-transcription/src/contract.rs."""
    cases = [
        (media_type, mime)
        for media_type in ("voice", "video_note", "audio", "video", "document", "animation", "photo", "sticker")
        for mime in (None, "audio/ogg", "Audio/FLAC", "video/x-matroska", "application/pdf", "image/png", "")
    ]
    # Sound always; a document only when its MIME type, in any case, is audio or video.
    always = ("voice", "video_note", "audio", "video")
    document_mimes = ("audio/ogg", "Audio/FLAC", "video/x-matroska")
    expected = [t in always or (t == "document" and mime in document_mimes) for t, mime in cases]
    assert rust_strings("ta-transcription/src/contract.rs", "TRANSCRIBABLE_TYPES") == [*always, "document"]
    assert any(expected) and not all(expected)
    media = [{"id": i, "media": {"id": f"{i}_x", "type": t, "mime_type": m}} for i, (t, m) in enumerate(cases)]
    _run_node(
        _script(
            f"""
            transcriptionState.value = {{ enabled: true, configured: true }}
            const media = {json.dumps(media)}
            assert.deepEqual(media.map(hasTranscriptButton), {json.dumps(expected)})
            """
        )
    )


def test_a_right_to_left_transcript_is_told_apart_by_its_first_letter() -> None:
    _run_node(
        _script(
            """
            assert.equal(transcriptIsRtl(voice(1, [done(1, { text: 'مرحبا، الخريطة على الثلاجة 12' })])), true)
            assert.equal(transcriptIsRtl(voice(2, [done(2, { text: '12 שלום עולם' })])), true, 'digits carry no direction')
            assert.equal(transcriptIsRtl(voice(3, [done(3, { text: 'The trail map is on the fridge' })])), false)
            assert.equal(transcriptIsRtl(voice(4, [done(4, { text: '— ¿Dónde está? مرحبا' })])), false, 'the first letter decides')
            assert.equal(transcriptIsRtl(voice(5, [done(5, { text: '' })])), false)
            assert.equal(transcriptIsRtl(voice(6, [])), false)
            """
        )
    )


def test_two_speakers_read_as_turns_and_the_text_stays_escaped() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const turns = [{ speaker: 1, text: 'hola <b>tú</b>' }, { speaker: 2, text: "qué tal & 'bien'" },
                { speaker: 1, text: 'vale' }]
            const two = voice(1, [done(4, { text: 'hola <b>tú</b> qué tal vale', turns })])
            assert.equal(transcriptHtml(two), [
                '<span class="text-xs font-bold">Speaker 1:</span> hola &lt;b&gt;tú&lt;/b&gt;',
                '<span class="text-xs font-bold">Speaker 2:</span> qué tal &amp; &#39;bien&#39;',
                '<span class="text-xs font-bold">Speaker 1:</span> vale',
            ].join('\\n'))
            // One speaker, or no turns at all: the plain text, escaped, as before.
            const one = voice(2, [done(5, { text: 'solo <i>yo</i>', turns: null })])
            assert.equal(transcriptHtml(one), 'solo &lt;i&gt;yo&lt;/i&gt;')
            // A leading turn with no speaker carries no label.
            const unlabelled = voice(3, [done(6, { turns: [{ speaker: null, text: 'eh' }, { speaker: 1, text: 'sí' },
                { speaker: 2, text: 'no' }] })])
            assert.ok(transcriptHtml(unlabelled).startsWith('eh\\n<span class="text-xs font-bold">Speaker 1:</span> sí'))
            """
        )
    )


def test_open_state_is_remembered_per_message_and_survives_a_reload() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const a = voice(1, [done(4)]), b = voice(2, [done(5)])
            assert.equal(isTranscriptExpanded(a), false)
            await pressTranscript(a)
            assert.equal(isTranscriptExpanded(a), true)
            assert.equal(isTranscriptExpanded(b), false)
            assert.equal(showTranscriptText(a), true)
            assert.deepEqual(JSON.parse(stored.get('transcriptOpen')), { 'refA:1': true })
            await pressTranscript(a)
            assert.equal(isTranscriptExpanded(a), false)
            assert.equal(requests.length, 0, 'a done bubble toggles without a request')
            // The same message id in another chat is another message.
            await pressTranscript(a)
            selectedChat.value = { ref: 'refB' }
            assert.equal(isTranscriptExpanded(a), false)
            """
        )
    )
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            assert.equal(isTranscriptExpanded(voice(1, [done(4)])), true, 'restored from localStorage')
            assert.equal(isTranscriptExpanded(voice(1, [])), false, 'nothing to show without a done row')
            """,
            stored={"transcriptOpen": json.dumps({"refA:1": True})},
        )
    )


def test_the_open_state_map_keeps_the_most_recent_500_entries() -> None:
    old = {f"refA:{n}": True for n in range(600)}
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            // Pressing an old entry again makes it the newest one.
            await pressTranscript(voice(5, [done(4)]))
            const kept = JSON.parse(stored.get('transcriptOpen'))
            const keys = Object.keys(kept)
            assert.equal(keys.length, 500)
            assert.equal(keys[keys.length - 1], 'refA:5')
            assert.equal(kept['refA:5'], false)
            assert.equal(keys[0], 'refA:101', 'the oldest entries went first')
            assert.equal('refA:100' in kept, false)
            assert.equal(Object.keys(transcriptOpen.value).length, 500)
            """,
            stored={"transcriptOpen": json.dumps(old)},
        )
    )


def test_expand_all_is_per_chat_remembered_and_wins_over_hand_set_states() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const a = voice(1, [done(4)]), b = voice(2, [done(5)])
            await pressTranscript(a)
            await pressTranscript(a)
            assert.equal(isTranscriptExpanded(a), false)
            toggleExpandAllTranscripts()
            assert.equal(transcriptsExpandedForChat(), true)
            assert.equal(isTranscriptExpanded(a), true, 'the toggle clears the hand-set close')
            assert.equal(isTranscriptExpanded(b), true)
            assert.deepEqual(JSON.parse(stored.get('transcriptExpandAll')), { refA: true })
            await pressTranscript(b)
            assert.equal(isTranscriptExpanded(b), false, 'one message can still be closed by hand')
            selectedChat.value = { ref: 'refB' }
            assert.equal(transcriptsExpandedForChat(), false)
            assert.equal(isTranscriptExpanded(a), false)
            """
        )
    )


def test_asking_now_posts_once_holds_loading_and_opens_when_the_row_is_done() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const msg = voice(3, [])
            messages.value = [msg]
            respond = (url, init) => ({ ok: true, json: async () => (init && init.method === 'POST')
                ? { id: 11, status: 'queued' } : [done(11)] })
            const started = Date.now()
            const pressing = pressTranscript(msg)
            assert.equal(transcriptStatus(msg), 'loading', 'loading shows at once')
            await pressing
            assert.ok(Date.now() - started >= 340, 'loading lasts at least 350 ms')
            assert.deepEqual(requests, [['/api/chats/refA/media/3_voice/transcripts', 'POST']])
            assert.equal(transcriptStatus(msg), 'loading', 'the queued row keeps the stroke')
            assert.equal(msg.media.transcripts[0].id, 11)
            await pressTranscript(msg)
            assert.equal(requests.length, 1, 'no second ask while one is open')
            // The realtime frame refetches the rows; the bubble opens and says so.
            await refreshTranscripts(msg)
            assert.equal(transcriptStatus(msg), 'done')
            assert.equal(isTranscriptExpanded(msg), true)
            assert.equal(msg.media.transcript.id, 11)
            await sleep(80)
            assert.equal(transcriptAnnouncement.value, 'Transcript ready')
            """
        )
    )


def test_a_failed_ask_says_so_and_leaves_the_bubble_as_it_was() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const msg = voice(3, [])
            respond = () => ({ ok: false, status: 404, json: async () => ({}) })
            await pressTranscript(msg)
            assert.deepEqual(toasts, ['Could not ask for a transcript'])
            assert.equal(transcriptStatus(msg), 'none')
            """
        )
    )


def test_the_nudge_shows_for_a_voice_message_and_the_button_reopens_it() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: false }
            assert.equal(transcriptNudgeVisible.value, false, 'no voice message on screen')
            messages.value = [{ id: 7, media: { id: '7_video_note', type: 'video_note' } }, { id: 8, media: { id: '8_video', type: 'video' } }]
            assert.equal(transcriptNudgeVisible.value, false, 'only a voice message, the default type, shows it')
            messages.value = [voice(1, [])]
            assert.equal(transcriptNudgeVisible.value, true)
            dismissTranscriptNudge()
            assert.equal(transcriptNudgeVisible.value, false)
            assert.equal(stored.get('transcriptNudgeDismissed'), '1')
            await pressTranscript(messages.value[0])
            assert.equal(transcriptNudgeVisible.value, true, 'the unconfigured button opens the nudge')
            assert.equal(requests.length, 0, 'and asks nothing')
            dismissTranscriptNudge()
            const failed = voice(2, [{ id: 3, status: 'failed', error: 'submit_failed' }, { id: 2, status: 'queued' }])
            await pressTranscript(failed)
            assert.equal(transcriptNudgeVisible.value, true, 'a failed or stuck bubble opens it too')
            assert.equal(requests.length, 0)
            transcriptionState.value = { enabled: true, configured: true }
            assert.equal(transcriptNudgeVisible.value, false)
            transcriptionState.value = { enabled: false, configured: false }
            assert.equal(transcriptNudgeVisible.value, false)
            """
        )
    )
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: false }
            messages.value = [voice(1, [])]
            assert.equal(transcriptNudgeVisible.value, false, 'dismissed stays dismissed')
            """,
            stored={"transcriptNudgeDismissed": "1"},
        )
    )


def test_attribution_picker_and_settings_row() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const msg = voice(1, [done(9), { id: 8, status: 'failed' },
                done(7, { source: 'openai', engine_name: 'speaches', models: ['whisper-1'], language: 'en', completed_at: '2026-01-01T00:00:00' })])
            assert.deepEqual(doneTranscripts(msg).map(r => r.id), [9, 7])
            assert.equal(selectedTranscript(msg).id, 9, 'the newest done row is the default')
            assert.deepEqual(transcriptCaption(msg),
                { engine: 'akou', link: 'https://github.com/GeiserX/akou', rest: ['parakeet-v3', 'es', '2026-01-02'] })
            assert.equal(transcriptTitle(msg), 'Transcribed by akou · parakeet-v3 · es · 2026-01-02')
            pickTranscript(msg, '7')
            assert.equal(selectedTranscript(msg).id, 7)
            assert.deepEqual(transcriptCaption(msg), { engine: 'speaches', link: null, rest: ['whisper-1', 'en', '2026-01-01'] })

            assert.equal(transcriptionSettingText.value, 'Server not found yet')
            transcriptionState.value = { enabled: true, configured: true, server_name: 'akou', server_version: '0.2.0' }
            assert.equal(transcriptionSettingText.value, 'akou 0.2.0')
            transcriptionState.value = { enabled: true, configured: false }
            assert.equal(transcriptionSettingText.value, 'No server set')
            transcriptionState.value = { enabled: false, configured: false }
            assert.equal(transcriptionSettingText.value, 'Off')
            """
        )
    )


def test_a_chat_switch_during_a_request_never_writes_into_the_other_chat() -> None:
    """Message 7 of chat A and message 7 of chat B are two messages; a late answer for A stays out of B."""
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const inA = voice(7, []), inB = voice(7, [])
            let release
            const held = body => new Promise(resolve => { release = () => resolve({ ok: true, json: async () => body }) })
            const switchChat = () => { selectedChat.value = { ref: 'refB' }; messages.value = [inB] }

            messages.value = [inA]
            respond = () => held([done(21, { text: 'chat A words' })])
            const refreshing = refreshTranscripts(inA)
            switchChat()
            release()
            await refreshing
            assert.deepEqual(inB.media.transcripts, [])
            assert.equal(inB.media.transcript, undefined)

            selectedChat.value = { ref: 'refA' }
            messages.value = [inA]
            respond = () => held({ id: 22, status: 'queued' })
            const pressing = pressTranscript(inA)
            switchChat()
            release()
            await pressing
            assert.deepEqual(inB.media.transcripts, [])
            assert.equal(transcriptStatus(inB), 'none')
            assert.deepEqual(toasts, [])
            """
        )
    )


def test_a_refused_ask_shows_the_servers_reason() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const msg = voice(3, [])
            messages.value = [msg]
            respond = () => ({ ok: false, status: 409, json: async () => ({ detail: 'Not downloaded yet' }) })
            await pressTranscript(msg)
            assert.deepEqual(toasts, ['Not downloaded yet'])
            assert.equal(transcriptStatus(msg), 'none', 'no row, no stroke')
            respond = () => ({ ok: false, status: 500, json: async () => ({ detail: 'Internal server error' }) })
            await pressTranscript(msg)
            assert.deepEqual(toasts, ['Not downloaded yet', 'Could not ask for a transcript'])
            // Past the ask limits: the server's polite reason, not the generic line.
            const slow = 'Too many transcript requests. Try again in 4 minutes.'
            respond = () => ({ ok: false, status: 429, json: async () => ({ detail: slow }) })
            await pressTranscript(msg)
            assert.deepEqual(toasts.slice(-1), [slow])
            assert.equal(transcriptStatus(msg), 'none', 'a refused press leaves the bubble as it was')
            """
        )
    )


def test_the_voice_tab_shows_the_first_line_and_filters_by_transcript() -> None:
    _run_node(
        _script(
            """
            const item = (id, file_name, transcripts) => ({ id, file_name, transcripts,
                transcript: transcripts.find(row => row.status === 'done') || null })
            const a = item('1_voice', 'a.ogg', [done(3, { text: '\\n  Harbour at nine  \\nsecond line' })])
            const b = item('2_voice', 'Harbour.ogg', [])
            const c = item('3_voice', 'c.ogg', [{ id: 4, status: 'failed', text: 'harbour' }, done(2, { text: 'older NINE take' })])
            const d = item('4_voice', 'd.ogg', [done(5, { text: 'unrelated' })])
            assert.equal(galleryTranscriptLine(a), 'Harbour at nine')
            assert.equal(galleryTranscriptLine(b), '')
            mediaGalleryItems.value = [a, b, c, d]
            assert.deepEqual(galleryVoiceItems.value.map(i => i.id), ['1_voice', '2_voice', '3_voice', '4_voice'])
            // File name or a finished transcript; a failed row's text is not a transcript.
            mediaGalleryFilter.value = '  harbour '
            assert.deepEqual(galleryVoiceItems.value.map(i => i.id), ['1_voice', '2_voice'])
            // Any finished row counts, not only the newest.
            mediaGalleryFilter.value = 'nine'
            assert.deepEqual(galleryVoiceItems.value.map(i => i.id), ['1_voice', '3_voice'])
            """
        )
    )


def test_the_voice_filter_starts_empty_when_the_gallery_opens_in_another_chat() -> None:
    _run_node(
        _script(
            """
            resetGalleryFilterForChat('refA')
            mediaGalleryFilter.value = 'harbour'
            resetGalleryFilterForChat('refA')
            assert.equal(mediaGalleryFilter.value, 'harbour', 'reopened in the same chat: kept')
            resetGalleryFilterForChat('refB')
            assert.equal(mediaGalleryFilter.value, '', 'opened in another chat: cleared')
            """
        )
    )
    html = _html()
    opened = html[html.index("watch(showMediaGallery, async (val) => {") :]
    opened = opened[: opened.index("} else {")]
    assert "resetGalleryFilterForChat(selectedChat.value?.ref ?? null)" in opened


def test_the_markup_uses_what_the_setup_returns() -> None:
    html = _html()
    voice_tab = html[html.index("<template v-else-if=\"mediaGalleryTab === 'voice'\">") :]
    voice_tab = voice_tab[: voice_tab.index("</template>")]
    assert 'v-for="item in galleryVoiceItems"' in voice_tab
    assert 'v-model="mediaGalleryFilter"' in voice_tab
    assert "galleryTranscriptLine(item)" in voice_tab
    returned = html[html.rindex("return {") :]
    for name in ("mediaGalleryFilter", "galleryVoiceItems", "galleryTranscriptLine"):
        assert f"                    {name},\n" in returned, name
    # What changed renders the transcript kind with its own body, not as an edit:
    # its own header ("Transcribed in ..."), and a recording row over the text.
    assert (
        "const CHANGE_PILL_WORDS = { deleted: 'Deleted', edited: 'Edited', transcript: 'Transcribed',"
        " reaction: 'Reaction taken back' }" in html
    )
    assert '<div v-if="card.kind === \'transcript\'" class="flex items-center gap-2.5 mb-1.5">' in html


def test_a_transcript_hit_opens_the_bubble_until_pressed() -> None:
    _run_node(
        _script(
            """
            transcriptionState.value = { enabled: true, configured: true }
            const hit = voice(1, [done(4)]), other = voice(2, [done(5)])
            assert.equal(isTranscriptExpanded(hit), false)
            // A global hit found in the transcript opens only the row it landed on.
            messageHighlight.value = { query: 'harbour', messageId: 1, transcript: true }
            assert.equal(isTranscriptExpanded(hit), true)
            assert.equal(isTranscriptExpanded(other), false)
            // A global hit found in the message text opens nothing.
            messageHighlight.value = { query: 'harbour', messageId: 1 }
            assert.equal(isTranscriptExpanded(hit), false)
            // The in-chat filter opens every row the server marked.
            messageHighlight.value = { query: 'harbour', messageId: null }
            hit.matched_in = 'transcript'
            other.matched_in = 'message'
            assert.equal(isTranscriptExpanded(hit), true)
            assert.equal(isTranscriptExpanded(other), false)
            // A press closes it for this search; the next search opens it again.
            await pressTranscript(hit)
            assert.equal(isTranscriptExpanded(hit), false)
            messageHighlight.value = { query: 'harbou', messageId: null }
            assert.equal(isTranscriptExpanded(hit), true)
            // No search: the remembered state rules again.
            messageHighlight.value = null
            assert.equal(isTranscriptExpanded(hit), false)
            assert.equal(requests.length, 0)
            """
        )
    )


def test_the_marks_reach_the_transcript_text() -> None:
    html = _html()
    # Rendered through v-html like message text, so a mark never replaces a node Vue patches.
    # One per bubble that shows a transcript: audio, round video, video, and a video sent as a file.
    assert (
        html.count('class="transcript-text text-sm text-tg-ink whitespace-pre-wrap" v-html="transcriptHtml(msg)"') == 4
    )
    assert "{{ selectedTranscript(msg).text }}" not in html
    assert html.count("querySelectorAll('.message-text, .transcript-text')") == 2
    opener = html[html.index("const openMessageSearchResult") :]
    opener = opener[: opener.index("\n                }\n")]
    assert "row.matched_in === 'transcript'" in opener
    assert "{ query, messageId: row.id, transcript: true }" in opener


def test_a_transcript_hit_says_why_it_matched_in_the_sidebar() -> None:
    """A voice message usually has no text, so its snippet alone would be empty."""
    html = _html()
    row = html[html.index('<span dir="auto" v-html="searchSnippetHtml(row.text)"></span>') :]
    row = row[: row.index("</p>")]
    assert "<span v-if=\"row.matched_in === 'transcript'\"" in row
    assert "Matched in the transcript" in row


def test_the_template_fetches_the_rows_on_a_transcript_frame():
    source = _html()
    case = source.index("case 'transcript':")
    assert case > source.index("case 'reaction':")
    block = source[case : source.index("case 'delete':", case)]
    assert "refreshTranscripts(transcriptMsg)" in block
    assert "data.media_id" not in block  # the frame carries no storage id
    helper = source[source.index("const transcriptsUrl = ") : source.index("const pressTranscript = ")]
    assert "/api/chats/${encodeURIComponent(selectedChat.value?.ref || '')}/media/" in helper
    assert "target.media.transcripts = rows" in source[source.index("const storeTranscriptRows = ") :]
