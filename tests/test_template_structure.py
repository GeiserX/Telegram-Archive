"""The viewer template must be structurally sound HTML (8.3.0 regression).

8.3.0 shipped with the export modal's closing tags amputated (a modal was
spliced in mid-element). Browsers recover from that per spec by force-closing
open elements — which ejected every later modal OUT of the ``#app`` mount
target. Vue compiled only the top of the page; the ejected modals rendered as
raw ``{{ mustaches }}`` stacked over the UI with no working close buttons.
No gate could catch it: ``node --check`` sees only the script, and there is
no browser test in CI.

This test enforces the invariant that makes spec-recovery unreachable: the
template's element tree is PERFECTLY balanced (every non-void element closed,
no stray close tags, no button-in-button), and every piece of the app UI —
the late modals and the toast included — sits inside ``#app``. It fails on
the exact 8.3.0 template.
"""

import json
import os
import shutil
import subprocess
import sys
from html.parser import HTMLParser
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

TEMPLATE = Path(__file__).resolve().parents[1] / "telegram_archive" / "web" / "templates" / "index.html"

VOID_ELEMENTS = {
    "area",
    "base",
    "br",
    "col",
    "embed",
    "hr",
    "img",
    "input",
    "link",
    "meta",
    "source",
    "track",
    "wbr",
}

# Elements whose nesting the HTML parser rewrites via implied end tags —
# nesting them is exactly the recovery behavior this test exists to keep
# unreachable. (li/td/etc. are legal to repeat as siblings only when closed;
# this template always closes them explicitly, so the strict rule holds.)
NO_SELF_NESTING = {"button", "form", "a", "p", "select", "option", "label"}

# The only elements this template legitimately self-closes: SVG icon children,
# where foreign-content parsing honors the slash. Deliberately NOT "anything
# inside <svg>" — an HTML element like <div/> stays open even there (and
# foreignObject re-enters HTML parsing), so it must keep being flagged.
SVG_SELF_CLOSING_CHILDREN = {
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "use",
    "stop",
}


class StrictBalanceAuditor(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.stack: list[tuple[str, int]] = []
        self.errors: list[str] = []
        self.app_depth: int | None = None
        self.inside_app_text: list[str] = []

    def _line(self) -> int:
        return self.getpos()[0]

    def handle_starttag(self, tag, attrs):
        if tag in VOID_ELEMENTS:
            return
        if tag in NO_SELF_NESTING and any(open_tag == tag for open_tag, _ in self.stack):
            self.errors.append(f"line {self._line()}: <{tag}> opened inside an unclosed <{tag}>")
        if dict(attrs).get("id") == "app":
            self.app_depth = len(self.stack)
        self.stack.append((tag, self._line()))

    def handle_startendtag(self, tag, attrs):
        # WHATWG parsing IGNORES a trailing solidus on non-void HTML elements:
        # `<div/>` opens a div that stays open. Only SVG/MathML foreign
        # content honors self-closing. Treat the HTML-side illusion as an
        # error so the gate can't be green while a browser sees an unclosed
        # element.
        if tag in VOID_ELEMENTS:
            return
        if tag in SVG_SELF_CLOSING_CHILDREN and any(open_tag == "svg" for open_tag, _ in self.stack):
            return  # foreign content: the slash really closes these
        self.errors.append(
            f"line {self._line()}: <{tag}/> self-closing syntax on a non-void HTML element — "
            "browsers ignore the slash and the element stays OPEN; close it explicitly"
        )
        self.stack.append((tag, self._line()))

    def handle_endtag(self, tag):
        if tag in VOID_ELEMENTS:
            return
        if not self.stack:
            self.errors.append(f"line {self._line()}: stray </{tag}> with nothing open")
            return
        open_tag, open_line = self.stack[-1]
        if open_tag != tag:
            self.errors.append(
                f"line {self._line()}: </{tag}> closes <{open_tag}> opened at line {open_line} — "
                "an element in between was never closed"
            )
            # Recover the audit (not the document): unwind to the matching tag
            # if one is open, so one amputation doesn't drown the report.
            open_tags = [t for t, _ in self.stack]
            if tag in open_tags:
                while self.stack and self.stack[-1][0] != tag:
                    self.stack.pop()
                self.stack.pop()
            return
        self.stack.pop()
        if self.app_depth is not None and len(self.stack) == self.app_depth:
            self.app_depth = None  # left #app

    def handle_data(self, data):
        if self.app_depth is not None:
            self.inside_app_text.append(data)


def _audit() -> StrictBalanceAuditor:
    auditor = StrictBalanceAuditor()
    auditor.feed(TEMPLATE.read_text(encoding="utf-8"))
    auditor.close()
    return auditor


def test_template_elements_are_perfectly_balanced():
    auditor = _audit()
    assert auditor.errors == [], "\n".join(auditor.errors[:10])
    leftovers = [(t, line) for t, line in auditor.stack if t != "html"]
    assert leftovers == [], f"elements never closed: {leftovers[:10]}"


def test_every_app_surface_lives_inside_the_mount_target():
    """The late modals and the toast must be Vue-compiled — i.e. inside #app.

    If any of these markers falls outside, browsers show it as raw mustaches
    stacked over the page (the 8.3.0 iPhone lock-out).
    """
    auditor = _audit()
    inside = "".join(auditor.inside_app_text)
    for marker in ("Admin settings", "toastMessage", "adminTokenError", "Add share token"):
        assert marker in inside, f"{marker!r} is OUTSIDE #app — Vue will never compile it"


def _undefined_theme_tokens(html: str) -> set[str]:
    """Every var(--tg-*) the template reads that nothing declares. A name built
    at run time (``--tg-avatar-${i}``) is checked by its prefix."""
    import re

    used = {name for name, dynamic in re.findall(r"var\((--tg-[a-z0-9-]+)(\$\{)?", html) if not dynamic}
    defined = set(re.findall(r"(--tg-[a-z0-9-]+)\s*:", html))
    return used - defined


def test_every_theme_token_the_template_reads_is_declared():
    # An undeclared custom property is invalid at computed-value time, so the
    # rule falls back to the inherited value without any error.
    html = TEMPLATE.read_text(encoding="utf-8")
    assert _undefined_theme_tokens(html) == set()


def test_the_token_check_can_fail():
    html = TEMPLATE.read_text(encoding="utf-8") + "\n.x { color: rgb(var(--tg-not-a-token)); }"
    assert _undefined_theme_tokens(html) == {"--tg-not-a-token"}


def test_the_toast_wraps_between_words():
    """A refusal such as the full transcription queue wraps on a phone. With
    break-all the toast cut words in two ("wait ing"); break-words wraps at
    spaces and still breaks a long unbroken token that would overflow.

    The toast is fixed at left 50%, so without a width of its own it shrinks
    to the half of the screen right of that edge and a short message takes
    four lines on a phone. w-max sizes it to its text, capped at 90vw."""
    html = TEMPLATE.read_text(encoding="utf-8")
    toast = next(line for line in html.splitlines() if "z-[9999]" in line and "bg-tg-n900" in line)
    assert "break-all" not in toast
    assert "break-words" in toast
    assert "w-max" in toast.split()


class _OpenMediaAuditor(HTMLParser):
    """Collect every element whose click handler opens the media viewer."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.openers: list[tuple[int, str, dict]] = []

    def handle_starttag(self, tag, attrs):
        attributes = dict(attrs)
        if "openMedia(" in (attributes.get("@click") or "") + (attributes.get("@click.stop") or ""):
            self.openers.append((self.getpos()[0], tag, attributes))

    handle_startendtag = handle_starttag


def _media_openers(source: str) -> list[tuple[int, str, dict]]:
    auditor = _OpenMediaAuditor()
    auditor.feed(source)
    auditor.close()
    return auditor.openers


def test_every_media_opener_is_a_named_keyboard_control():
    # #967: the video bubble was a bare <div @click>: Tab skipped it and a
    # screen reader had no name for it. Photos and GIFs were real buttons.
    bad = []
    for line, tag, attributes in _media_openers(TEMPLATE.read_text(encoding="utf-8")):
        keyboard = tag == "button" or (attributes.get("role") == "button" and "tabindex" in attributes)
        named = "aria-label" in attributes or ":aria-label" in attributes
        if not (keyboard and named):
            bad.append(f"line {line}: <{tag}> opens media but is not a named button")
    assert bad == [], "\n".join(bad)


def test_the_media_opener_check_can_fail():
    assert _media_openers('<div class="frame" @click="msg.mediaLoadFailed || openMedia(msg)"></div>')
    assert _media_openers('<button type="button" :aria-label="t(\'Open photo\')" @click="openMedia(msg)"></button>')


def test_the_video_bubble_is_named_play_video():
    html = TEMPLATE.read_text(encoding="utf-8")
    start = html.index("<div v-else-if=\"msg.media?.type === 'video'\">")
    openers = _media_openers(html[start : start + 6000])
    assert openers, "the video bubble has no element that opens the lightbox"
    line, tag, attributes = openers[0]
    expression = attributes.get(":aria-label")
    assert tag == "button" and expression, f"the video opener is <{tag}> with no accessible name"
    node = shutil.which("node")
    names = []
    for deleted in (False, True):
        script = (
            "const t = (key) => key;\n"
            f"const isBubbleDeleted = () => {json.dumps(deleted)};\n"
            f"const msg = {{ is_deleted: {json.dumps(deleted)}, media: {{ type: 'video' }} }};\n"
            f"process.stdout.write(JSON.stringify(({expression})));\n"
        )
        result = subprocess.run([node, "-e", script], capture_output=True, text=True, timeout=30, check=False)
        assert result.returncode == 0, result.stderr
        names.append(json.loads(result.stdout))
    assert names == ["Play video", "Play video, deleted in Telegram"]
