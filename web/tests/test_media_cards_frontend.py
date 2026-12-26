"""Cards that stand for a media row: missing-file reasons, link previews, open-with flags."""

import json
import subprocess
import unittest

from page import INDEX_HTML, NODE


class TestViewerSurfaces:
    def test_placeholder_names_the_reason(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        # The reason is read once (mediaMissingReason) and worded once
        # (MISSING_REASONS), for the placeholder and an album's tile alike.
        reasons = html[html.index("const MISSING_REASONS = {") :]
        reasons = reasons[: reasons.index("}")]
        assert "oversize: 'over the download limit'" in reasons
        assert "filtered: 'skipped by the media filter'" in reasons
        # A genuine pending row: never "will download on next backup", which is
        # false once the retries gave up.
        assert "pending: 'not downloaded yet'" in reasons
        assert "Will download on next backup" not in html
        which = html[html.index("const mediaMissingReason = (msg) => {") :]
        which = which[: which.index("\n                }\n")]
        assert "if (media.skip_reason === 'oversize') return 'oversize'" in which
        assert "if (media.skip_reason === 'filtered') return 'filtered'" in which
        assert "return 'pending'" in which
        body = html[html.index("const mediaPlaceholder = (msg) => {") :]
        body = body[: body.index("\n                }\n")]
        assert "const reason = t(MISSING_REASONS[kind])" in body
        # The status window counts the skipped rows too.
        assert "statusData.media.skipped" in html


class TestNoDownloadSessionKeepsTheReason:
    def test_the_placeholder_reason_branches_do_not_depend_on_the_session(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        body = html[html.index("const mediaMissingReason = (msg) => {") :]
        body = body[: body.index("\n                }\n")]
        # A no-download login has every file_path blanked, so a generic "will
        # download" line would be a lie for archived files; the reason branches
        # still win for a skipped row, and the login's own reason comes after.
        no_download = body.index("if (media.no_download) return 'hidden'")
        assert body.index("media.skip_reason === 'oversize'") < no_download
        assert body.index("media.skip_reason === 'filtered'") < no_download


def _matching_brace(source: str, opening: int) -> int:
    depth = 0
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return index
    raise ValueError("unbalanced")


def _function_source(name: str) -> str:
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index(f"const {name} = (msg) => {{")
    return html[start : _matching_brace(html, html.index("{", start)) + 1]


def _const_source(name: str) -> str:
    """``const <name> = ...`` from the template: to its closing brace, or to the end of a one-line arrow."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index(f"const {name} = ")
    line_end = html.index("\n", start)
    first_line = html[start:line_end].rstrip()
    if not first_line.endswith(("{", "[")):
        return first_line
    opening = start + len(first_line) - 1
    if first_line.endswith("["):
        return html[start : html.index("])", opening) + 2]
    return html[start : _matching_brace(html, opening) + 1]


def _run_node(script: str) -> str:
    # The script is built here from the shipped template; no input reaches a shell.
    result = subprocess.run([NODE, "-e", script], capture_output=True, text=True, timeout=30, check=False)
    assert result.returncode == 0, result.stderr
    return result.stdout.strip()


class TestThePlaceholderReason:
    def test_a_failed_load_of_a_row_marked_for_a_new_download_is_not_downloaded_yet(self):
        cases = {
            "marked": {"file_path": "a.mp4", "downloaded": False},
            "kept": {"file_path": "a.mp4", "downloaded": True},
            "older_payload": {"file_path": "a.mp4"},
            "no_path": {"downloaded": False},
            "oversize": {"downloaded": False, "skip_reason": "oversize"},
        }
        script = f"""
{_function_source("mediaMissingReason")}
const cases = {json.dumps(cases)}
const out = {{}}
for (const [name, media] of Object.entries(cases)) {{
    out[name] = mediaMissingReason({{ media, mediaLoadFailed: !!media.file_path }})
}}
console.log(JSON.stringify(out))
"""
        assert json.loads(_run_node(script)) == {
            "marked": "pending",
            "kept": "missing",
            "older_payload": "missing",
            "no_path": "pending",
            "oversize": "oversize",
        }

    def test_a_row_marked_for_a_new_download_shows_its_placeholder_before_any_load(self):
        """No load is tried, so neither the cut-short bytes nor a broken player ever show; audio included."""
        cases = {
            "video_marked": {"type": "video", "file_path": "a.mp4", "downloaded": False},
            "audio_marked": {"type": "audio", "file_path": "a.m4a", "mime_type": "audio/mp4", "downloaded": False},
            "voice_marked": {"type": "voice", "file_path": "a.ogg", "downloaded": False},
            "video_kept": {"type": "video", "file_path": "a.mp4", "downloaded": True},
            "older_payload": {"type": "video", "file_path": "a.mp4"},
            "marked_then_oversize": {
                "type": "video",
                "file_path": "a.mp4",
                "downloaded": False,
                "skip_reason": "oversize",
            },
        }
        names = ("mediaUnavailable", "mediaMissingReason", "mediaPlaceholder", "MISSING_REASONS", "STICKER_REASONS")
        sources = "\n".join(_const_source(name) for name in names)
        script = f"""
const METADATA_ONLY_TYPES = new Set()
const MEDIA_TYPE_WORDS = {{ video: 'Video', audio: 'Audio', voice: 'Voice message' }}
const sessionWord = {{ value: 'login' }}
const t = (key) => key
const formatBytes = (n) => `${{n}} B`
const getExtendedMediaChip = () => null
const isLockedAudio = () => false
const getMediaDisplayName = (media) => media.file_name
{sources}
const cases = {json.dumps(cases)}
const out = {{}}
for (const [name, media] of Object.entries(cases)) {{
    const msg = {{ media, mediaLoadFailed: false }}
    const ph = mediaPlaceholder(msg)
    out[name] = [mediaUnavailable(msg), ph ? ph.kind : null]
}}
console.log(JSON.stringify(out))
"""
        assert json.loads(_run_node(script)) == {
            "video_marked": [True, "pending"],
            "audio_marked": [True, "pending"],
            "voice_marked": [True, "pending"],
            "video_kept": [False, None],
            "older_payload": [False, None],
            "marked_then_oversize": [True, "oversize"],
        }


class TestViewerCard(unittest.TestCase):
    """Structural guards for the template card."""

    def test_card_renders_from_raw_data_and_guards_the_scheme(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        # The card draws the newest kept state (message_snapshots, 038) over
        # the first capture in raw_data.
        self.assertIn('v-if="currentPreview(msg)"', html)
        self.assertIn(
            "const currentPreview = (msg) => msg?.snapshots?.preview?.payload || msg?.raw_data?.webpage || null", html
        )
        # The clickable title exists only behind the scheme guard, so a
        # javascript: URL can never become a clickable card.
        self.assertIn('v-if="isHttpUrl(currentPreview(msg).url)"', html)
        self.assertIn("const isHttpUrl = (url) => /^https?:\\/\\//i.test(url || '')", html)
        # Card text renders through Vue interpolation (escaped), never v-html.
        card = html.split('v-if="currentPreview(msg)"', 1)[1].split("</div>\n\n", 1)[0]
        self.assertNotIn("v-html", card)


class TestViewerTemplate(unittest.TestCase):
    def test_card_shows_downloaded_image_and_generic_block_excludes_webpage(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        self.assertIn("msg.media?.type === 'webpage' && msg.media?.file_path", html)
        # The placeholder never stands in for a link card's picture or an
        # extended-media chip: the card and the chip are the whole rendering.
        self.assertIn("if (!media?.type || media.type === 'webpage') return null", html)
        self.assertIn("if (!media.file_path && getExtendedMediaChip(msg)) return null", html)


class TestCapabilityFlags(unittest.TestCase):
    def test_the_shipped_page_declares_the_flags(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        # assertTrue, not assertIn: a failure must not print the whole page.
        self.assertTrue("__VIEWER_MEDIA_OPEN__" in html, "the template does not declare __VIEWER_MEDIA_OPEN__")
