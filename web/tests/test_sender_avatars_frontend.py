"""Sender avatars: initials, colours that read in every theme, and previous photos."""

import json
import re
import subprocess
import unittest

from page import INDEX_HTML, NODE
from test_frontend_audit_fixes import _run_node
from test_info_panel_frontend import PRELUDE, _panel_block


def _luminance(rgb: tuple[int, int, int]) -> float:
    def _channel(c: float) -> float:
        c = c / 255
        return c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4

    r, g, b = rgb
    return 0.2126 * _channel(r) + 0.7152 * _channel(g) + 0.0722 * _channel(b)


def _contrast(a: tuple[int, int, int], b: tuple[int, int, int]) -> float:
    """WCAG 2 contrast ratio of two opaque sRGB colours."""
    hi, lo = sorted((_luminance(a), _luminance(b)), reverse=True)
    return (hi + 0.05) / (lo + 0.05)


def _triplet(value: str) -> tuple[int, int, int]:
    r, g, b = (int(part) for part in value.split())
    return (r, g, b)


def _hex(value: str) -> tuple[int, int, int]:
    return (int(value[1:3], 16), int(value[3:5], 16), int(value[5:7], 16))


def _palettes(html: str) -> dict[str, dict[str, str]]:
    """Every palette's --tg-* declarations, one data-theme block each."""
    blocks = {}
    for match in re.finditer(r':root\[data-theme="([a-z]+)"\]\s*\{([^}]*)\}', html):
        blocks[match.group(1)] = match.group(2)
    return {name: dict(re.findall(r"(--tg-[a-z0-9-]+):\s*([^;]+);", body)) for name, body in blocks.items()}


class TestSenderInitialsTemplate(unittest.TestCase):
    """US-210: initials helper contract, expressed via the template source."""

    @classmethod
    def setUpClass(cls):
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def test_initials_and_fill_helpers_exist_and_are_exported(self):
        self.assertIn("const getSenderInitials = (msg) =>", self.html)
        self.assertIn("const getAvatarFill = (msg) =>", self.html)
        # Must be returned from setup() or Vue cannot resolve them in-template.
        self.assertIn("getSenderInitials,", self.html)
        self.assertIn("getAvatarFill,", self.html)

    def test_initials_mirror_sender_name_sources(self):
        """The monogram must derive from getSenderName, not a private name chain,
        so it matches the visible label; only '?' for the Deleted Account terminal."""
        start = self.html.index("const getSenderInitials = (msg) =>")
        body = self.html[start : start + 700]
        # Derives from the SAME source as the visible name label.
        self.assertIn("getSenderName(msg)", body)
        # '?' only when getSenderName itself has nothing real.
        self.assertIn("name === 'Deleted Account'", body)
        self.assertIn("return '?'", body)
        # Must NOT reintroduce the getChatName 'DA' fallback.
        self.assertNotIn("getChatName", body)

    def test_avatar_fill_and_name_colour_are_theme_tokens(self):
        # The index picks one of seven per-theme tokens; no hue is computed in JS.
        start = self.html.index("const getAvatarFill = (msg) =>")
        body = self.html[start : start + 300]
        self.assertIn("`var(--tg-avatar-${getSenderColor(msg)})`", body)
        start = self.html.index("const getSenderNameColor = (msg) =>")
        body = self.html[start : start + 300]
        self.assertIn("`rgb(var(--tg-peer-${getSenderColor(msg)}))`", body)
        self.assertNotIn("hsl(", self.html[self.html.index("const getPeerIndex") : start])

    def test_peer_index_is_the_bare_telegram_id_modulo_seven(self):
        start = self.html.index("const getPeerIndex = (id) => {")
        end = self.html.index("\n                }\n", start) + len("\n                }\n")
        script = (
            self.html[start:end]
            + """
const assert = require('node:assert/strict');
assert.equal(getPeerIndex(7), 0);
assert.equal(getPeerIndex(15), 1);
// A basic group -<id> and a channel -100<id> take the colour of the bare id.
assert.equal(getPeerIndex(-15), 1);
assert.equal(getPeerIndex(-1001234567890), 1234567890 % 7);
assert.equal(getPeerIndex('4000000008'), 4000000008 % 7);
for (const bad of [null, undefined, 'x', NaN]) assert.equal(getPeerIndex(bad), 0);
"""
        )
        result = subprocess.run([NODE, "-e", script], capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)


def _tint(value: str) -> tuple[tuple[int, int, int], float]:
    """An `rgb(r g b / a)` or `rgba(r, g, b, a)` token as a colour and its alpha."""
    match = re.fullmatch(r"rgba?\(\s*(\d+)[ ,]+(\d+)[ ,]+(\d+)\s*[/,]\s*([\d.]+)\s*\)", value.strip())
    assert match is not None, value
    r, g, b, a = match.groups()
    return (int(r), int(g), int(b)), float(a)


def _over(colour: tuple[int, int, int], alpha: float, under: tuple[int, int, int]) -> tuple[int, int, int]:
    """colour at alpha composited over an opaque colour."""
    return tuple(round(c * alpha + u * (1 - alpha)) for c, u in zip(colour, under, strict=True))


class TestPeerColourContrast(unittest.TestCase):
    """Every palette's text pairs stay readable (WCAG AA, 4.5:1) where they are drawn.

    Bubbles are opaque in every palette, so they are measured on their fill, with
    the tints drawn on them composited on top. Text drawn over the pane sits on
    the service pill, which is measured over the pane colour and over every
    stop of the palette's wallpaper gradient.
    """

    @classmethod
    def setUpClass(cls):
        html = INDEX_HTML.read_text(encoding="utf-8")
        cls.palettes = _palettes(html)

    def _bubble(self, tokens: dict[str, str], side: str) -> tuple[int, int, int]:
        return _triplet(tokens["--tg-other" if side == "in" else "--tg-own"])

    def _fills(self, tokens: dict[str, str], side: str) -> list[tuple[int, int, int]]:
        """Every colour the side's bubble paints: its flat fill and, for a gradient
        outgoing bubble (iOS Night), each stop of the gradient laid over it."""
        fills = [self._bubble(tokens, side)]
        if side == "out":
            fills += [_hex(stop) for stop in re.findall(r"#[0-9A-Fa-f]{6}", tokens["--tg-own-image"])]
        return fills

    def _tinted(self, tokens: dict[str, str], token: str, under: tuple[int, int, int]) -> tuple[int, int, int]:
        colour, alpha = _tint(tokens[token])
        return _over(colour, alpha, under)

    def _check(self, theme: str, label: str, fg: tuple[int, int, int], bg: tuple[int, int, int], minimum: float = 4.5):
        with self.subTest(theme=theme, pair=label):
            self.assertGreaterEqual(round(_contrast(fg, bg), 2), minimum, f"{theme}: {label}")

    def test_every_palette_is_checked(self):
        self.assertIn("telegram", self.palettes)
        self.assertIn("slate", self.palettes)
        self.assertGreaterEqual(len(self.palettes), 11)

    def test_initials_clear_both_gradient_stops(self):
        # The initials sit in the centre of the circle, and a top-to-bottom gradient
        # spans the whole disc, so both stops and the midpoint carry the letters.
        for name, tokens in self.palettes.items():
            fg = _triplet(tokens["--tg-avatar-fg"])
            for index in range(7):
                stops = [_hex(stop) for stop in re.findall(r"#[0-9A-Fa-f]{6}", tokens[f"--tg-avatar-{index}"])]
                self.assertEqual(len(stops), 2, f"{name} avatar-{index}")
                middle = tuple(round((a + b) / 2) for a, b in zip(*stops, strict=True))
                for label, stop in (("first stop", stops[0]), ("second stop", stops[1]), ("midpoint", middle)):
                    self._check(name, f"avatar-{index} {label}", fg, stop)

    def test_the_avatar_check_can_fail(self):
        # Positive control: a bright Telegram stop under white initials fails.
        self.assertLess(_contrast((255, 255, 255), _hex("#6DBE4E")), 4.5)

    def test_peer_colours_are_told_apart(self):
        # Red (0) and pink (6) are the closest pair on the wheel; at the same
        # lightness they must still sit 30 degrees or more apart.
        import colorsys

        for name, tokens in self.palettes.items():
            if len({tokens[f"--tg-peer-{index}"] for index in range(7)}) == 1:
                continue  # one ink for every name, by design (Minimal, Graphite)
            hues = []
            for index in (0, 6):
                r, g, b = _triplet(tokens[f"--tg-peer-{index}"])
                hues.append(colorsys.rgb_to_hls(r / 255, g / 255, b / 255)[0] * 360)
            gap = abs(hues[0] - hues[1])
            with self.subTest(theme=name):
                self.assertGreaterEqual(min(gap, 360 - gap), 30, name)

    def test_names_read_on_the_incoming_bubble(self):
        for name, tokens in self.palettes.items():
            bubble = self._bubble(tokens, "in")
            for index in range(7):
                self._check(name, f"peer-{index}", _triplet(tokens[f"--tg-peer-{index}"]), bubble)

    def test_bubble_text_pairs_read_on_both_sides(self):
        for name, tokens in self.palettes.items():
            pairs = [(each, fill) for each in ("in", "out") for fill in self._fills(tokens, each)]
            for side, bubble in pairs:
                quote_bg = self._tinted(tokens, f"--tg-quote-bg-{side}", bubble)
                quote = _triplet(tokens[f"--tg-quote-{side}"])
                meta = _triplet(tokens[f"--tg-meta-{side}"])
                self._check(name, f"text-{side} on bubble", _triplet(tokens[f"--tg-text-{side}"]), bubble)
                # Links, mentions and the reply label.
                self._check(name, f"quote-{side} on bubble", quote, bubble)
                self._check(name, f"quote-{side} on quote-bg", quote, quote_bg)
                self._check(name, f"forward-{side} on quote-bg", _triplet(tokens[f"--tg-forward-{side}"]), quote_bg)
                # The forward header is two plain lines on the bubble itself.
                self._check(name, f"forward-{side} on bubble", _triplet(tokens[f"--tg-forward-{side}"]), bubble)
                # The time, the deleted text and the archive status lines
                # (not downloaded, no speech detected), on the bubble and in a quote box.
                self._check(name, f"meta-{side} on bubble", meta, bubble)
                self._check(name, f"meta-{side} on quote-bg", meta, quote_bg)
                preview_bg = self._tinted(tokens, f"--tg-preview-bg-{side}", bubble)
                self._check(name, f"quote-{side} on preview-bg", quote, preview_bg)
                # The reply snippet and a transcript are the side's text on its quote box.
                self._check(name, f"text-{side} on quote-bg", _triplet(tokens[f"--tg-text-{side}"]), quote_bg)
                # The play disc is the quote colour with the bubble's fill as its glyph,
                # and the focus ring inside a bubble is the quote colour: both are the
                # quote-on-bubble pair above, so the disc and the ring clear 4.5:1 too.
                # The account chip inside a bubble is an outline in the quote colour.
                self._check(name, f"chip-{side}", quote, bubble)
                # The "deleted" marker in the meta row.
                self._check(name, f"danger-fg-{side} on bubble", _triplet(tokens["--tg-danger-fg"]), bubble)

    def test_the_account_label_reads_on_its_own_backing(self):
        """A message an archived account sent, in a group several accounts hold,
        names its account beside the time as the account's chip: the tag colour
        on the tag at 10% over the chat list's surface. The chip brings that
        backing with it, so the pair holds 4.5:1 whatever outgoing fill, gradient
        stop or deleted wash lies under the bubble."""
        for name, tokens in self.palettes.items():
            sidebar = _triplet(tokens["--tg-sidebar"])
            for index in range(7):
                tag = _triplet(tokens[f"--tg-tag-{index}"])
                self._check(name, f"account label {index} on its backing", tag, _over(tag, 0.10, sidebar))

    def test_the_raw_chip_colour_would_fail_on_ios_night(self):
        """Positive control: the chip colour drawn straight on iOS Night's blue
        bubble cannot hold 4.5:1, which is why the label carries its own backing."""
        tokens = self.palettes["iosnight"]
        worst = min(
            _contrast(_triplet(tokens[f"--tg-tag-{index}"]), fill)
            for index in range(7)
            for fill in self._fills(tokens, "out")
        )
        self.assertLess(worst, 4.5)

    def test_the_label_rule_is_the_chip_with_an_opaque_backing(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        rule = html[html.index("        .meta-signature {") :]
        rule = rule[: rule.index("}")]
        self.assertIn("color: rgb(var(--tag, var(--tg-tag-5)));", rule)
        # The tag at 10%, as on the chat list's chip, over the opaque sidebar
        # surface: without the second layer the bubble would show through and
        # the pair above would not be the one drawn.
        self.assertIn(
            "linear-gradient(rgb(var(--tag, var(--tg-tag-5)) / 0.10), rgb(var(--tag, var(--tg-tag-5)) / 0.10)),", rule
        )
        self.assertIn("rgb(var(--tg-sidebar));", rule)
        self.assertIn("font-weight: 600;", rule)
        # No palette mixes the colour any more.
        self.assertNotIn("--tg-tag-out-mix", html)
        # Over a picture the label is part of the time pill: its colour, no backing.
        media = html[html.index(".message-bubble.bubble-media-only .meta-signature {") :]
        media = media[: media.index("}")]
        self.assertIn("color: inherit;", media)
        self.assertIn("background: none;", media)

    def test_a_deleted_bubble_stays_readable(self):
        """The deleted wash keeps every text pair drawn straight on the bubble at
        4.5:1: the text, the time, links and the poll's figures, and the
        "deleted" mark in the side's calm deleted colour. The tinted boxes inside a deleted bubble are drawn over
        the plain fill (see test_deleted_boxes_skip_the_wash), so their pairs are
        the ones test_bubble_text_pairs_read_on_both_sides measures."""
        for name, tokens in self.palettes.items():
            wash, wash_alpha = _tint(tokens["--tg-deleted-wash"])
            for side in ("in", "out"):
                for fill in self._fills(tokens, side):
                    washed = _over(wash, wash_alpha, fill)
                    for token in (
                        f"--tg-text-{side}",
                        f"--tg-meta-{side}",
                        f"--tg-quote-{side}",
                        f"--tg-deleted-fg-{side}",
                    ):
                        self._check(name, f"{token} on the deleted {side} bubble", _triplet(tokens[token]), washed)
                    # The reaction count is the side's text colour on the reaction tint.
                    reaction = self._tinted(tokens, f"--tg-reaction-bg-{side}", fill)
                    self._check(
                        name, f"text-{side} on the reaction tint", _triplet(tokens[f"--tg-text-{side}"]), reaction
                    )

    def test_the_folded_line_and_the_header_read_on_the_wash(self):
        """A folded deleted message is a line in the bubble's fill under the same
        wash: its sender name in the peer colour, the trash and "Deleted photo" in
        the side's deleted colour, the time and the dots in the time colour, and
        "Show" in the link colour. Opened, the header ("Deleted · 21:59", Hide,
        Show in chat) uses the same pairs on the washed bubble."""
        for name, tokens in self.palettes.items():
            wash, wash_alpha = _tint(tokens["--tg-deleted-wash"])
            for side in ("in", "out"):
                for fill in self._fills(tokens, side):
                    washed = _over(wash, wash_alpha, fill)
                    pairs = [
                        ("deleted label", f"--tg-deleted-fg-{side}"),
                        ("time and dots", f"--tg-meta-{side}"),
                        ("Show, Hide and Show in chat", f"--tg-quote-{side}"),
                    ]
                    if side == "in":
                        pairs += [(f"name peer-{index}", f"--tg-peer-{index}") for index in range(7)]
                    for label, token in pairs:
                        self._check(name, f"{label} on the washed {side} line", _triplet(tokens[token]), washed)

    def test_the_deleted_only_controls_read(self):
        """The chat menu's count, and the "Deleted only" line under the header: the
        pressed chip in on-accent on the accent (and its hover), the count muted."""
        for name, tokens in self.palettes.items():
            muted = _triplet(tokens["--tg-muted"])
            sidebar = _triplet(tokens["--tg-sidebar"])
            hovered = _over(_triplet(tokens["--tg-accent"]), 0.08, sidebar)
            self._check(name, "menu count on the menu", muted, sidebar)
            self._check(name, "menu count on a hovered item", muted, hovered)
            on_accent = _triplet(tokens["--tg-on-accent"])
            self._check(name, "chip on the accent", on_accent, _triplet(tokens["--tg-accent-strong"]))
            self._check(name, "chip on the hovered accent", on_accent, _triplet(tokens["--tg-accent-hover"]))
            self._check(name, "count on the header", muted, _triplet(tokens["--tg-header"]))
            # The chip's focus ring sits outside it, on the header.
            self._check(
                name, "chip focus on the header", _triplet(tokens["--tg-focus"]), _triplet(tokens["--tg-header"]), 3.0
            )

    def test_the_brick_wash_at_the_new_strength_would_break_the_time(self):
        # Positive control: the first wash colour, brick red, raised to 11% puts
        # Telegram Day's time under 4.5:1; the brighter red at 11% keeps it.
        tokens = self.palettes["telegram"]
        fill = _triplet(tokens["--tg-other"])
        meta = _triplet(tokens["--tg-meta-in"])
        self.assertLess(_contrast(meta, _over((163, 58, 47), 0.11, fill)), 4.5)
        wash, wash_alpha = _tint(tokens["--tg-deleted-wash"])
        self.assertEqual((wash, wash_alpha), ((255, 80, 72), 0.11))
        self.assertGreaterEqual(_contrast(meta, _over(wash, wash_alpha, fill)), 4.5)

    def test_the_wash_would_break_a_boxed_pair(self):
        # Positive control: Telegram Day's incoming quote colour on its quote tint
        # passes on the plain fill and fails once the deleted wash sits under it,
        # which is why the boxes are drawn over the plain fill.
        tokens = self.palettes["telegram"]
        fill = _triplet(tokens["--tg-other"])
        quote = _triplet(tokens["--tg-quote-in"])
        self.assertGreaterEqual(_contrast(quote, self._tinted(tokens, "--tg-quote-bg-in", fill)), 4.5)
        wash, wash_alpha = _tint(tokens["--tg-deleted-wash"])
        washed = _over(wash, wash_alpha, fill)
        self.assertLess(_contrast(quote, self._tinted(tokens, "--tg-quote-bg-in", washed)), 4.5)

    def test_the_switch_reads_on_the_panel(self):
        """A switch is a non-text control: 3:1 against the panel it sits on. Off
        is a ring and a thumb in n400, on is the track in --tg-switch-on."""
        for name, tokens in self.palettes.items():
            panel = _triplet(tokens["--tg-sidebar"])
            self._check(name, "switch off ring on the panel", _triplet(tokens["--tg-n400"]), panel, 3.0)
            self._check(name, "switch on track on the panel", _triplet(tokens["--tg-switch-on"]), panel, 3.0)
            # A ticked box or radio (the What changed filter, the admin
            # checklists) uses the same colour, and its white check sits on it.
            self._check(name, "check mark on a ticked box", panel, _triplet(tokens["--tg-switch-on"]), 3.0)

    def test_ticked_boxes_and_radios_use_the_switch_colour(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        for selector in (
            '[aria-checked="true"] > .tg-check {',
            '[aria-checked="true"] > .tg-radio {',
            ".admin-checkbox {",
        ):
            rule = html[html.index(selector) :]
            rule = rule[: rule.index("}")]
            assert "--tg-switch-on" in rule, selector
            assert "--tg-accent-strong" not in rule, selector

    def test_the_edit_history_marks_stay_readable(self):
        """The edit history is a timeline on the panel colour: each text on a card,
        the field grey for an earlier version and the accent's light tint for the
        current one. Added words keep the ink on the green tint; removed words take
        the darker neutral (n300) on the faint red tint, on both cards and on the
        panel (the key under the header). The time of each version is the ink on
        the panel, the "Edit 1 · 2 min later" beside it the muted colour."""
        for name, tokens in self.palettes.items():
            panel = _triplet(tokens["--tg-sidebar"])
            ink = _triplet(tokens["--tg-ink"])
            removed_fg = _triplet(tokens["--tg-n300"])
            self._check(name, "version time on the panel", ink, panel)
            self._check(name, "version label on the panel", _triplet(tokens["--tg-muted"]), panel)
            self._check(name, "removed sample in the key", removed_fg, self._tinted(tokens, "--tg-diff-del-bg", panel))
            for card_name, token in (("earlier card", "--tg-field"), ("current card", "--tg-accent-dim")):
                card = _triplet(tokens[token])
                self._check(name, f"text on the {card_name}", ink, card)
                added = self._tinted(tokens, "--tg-diff-ins-bg", card)
                removed = self._tinted(tokens, "--tg-diff-del-bg", card)
                self._check(name, f"added words on the {card_name}", ink, added)
                self._check(name, f"removed words on the {card_name}", removed_fg, removed)
                # The underline under added words is a non-text mark: 3:1 on the card.
                line = _triplet(tokens["--tg-diff-ins-line"])
                self._check(name, f"added underline on the {card_name}", line, card, 3.0)

    def test_the_removed_word_colour_is_the_one_that_reads_everywhere(self):
        # Positive control: the time colour the bubbles used, and the n400 of the
        # first mockup, both fall under 4.5:1 for a removed word on some theme's
        # tinted card; n300 is the neutral that clears every theme.
        def worst(token: str) -> float:
            ratios = []
            for tokens in self.palettes.values():
                for card in ("--tg-field", "--tg-accent-dim"):
                    tinted = self._tinted(tokens, "--tg-diff-del-bg", _triplet(tokens[card]))
                    ratios.append(_contrast(_triplet(tokens[token]), tinted))
            return min(ratios)

        self.assertLess(worst("--tg-muted"), 4.5)
        self.assertLess(worst("--tg-n400"), 4.5)
        self.assertGreaterEqual(worst("--tg-n300"), 4.5)
        html = INDEX_HTML.read_text(encoding="utf-8")
        for selector in (".version-bubble .diff-del {", ".version-key .diff-del {", ".edit-peek .diff-del {"):
            rule = html[html.index("}\n        " + selector) + 1 :]
            rule = rule[: rule.index("}")]
            assert "color: rgb(var(--tg-n300));" in rule, selector

    def test_the_peek_reads_on_the_panel_colour(self):
        """The peek over the pencil is a popup on the panel colour: its first line
        ("Edited at 08:57, 2 earlier versions kept") and the earlier text in the
        ink, "Before the last edit · edited 08:54" muted, the removed words in n300
        on the red tint, and "See all 3 versions" in the link colour."""
        for name, tokens in self.palettes.items():
            panel = _triplet(tokens["--tg-sidebar"])
            self._check(name, "peek head and text", _triplet(tokens["--tg-ink"]), panel)
            self._check(name, "peek label", _triplet(tokens["--tg-muted"]), panel)
            self._check(
                name,
                "peek removed words",
                _triplet(tokens["--tg-n300"]),
                self._tinted(tokens, "--tg-diff-del-bg", panel),
            )
            self._check(name, "See all versions", _triplet(tokens["--tg-accent-soft"]), panel)

    def test_the_edit_mark_and_the_edited_head_read_on_the_bubble(self):
        """The pencil and its count sit in the meta row in the time colour; in the
        "Edited only" list the head of each bubble says "Edited · 08:57" in the
        time colour and "Show in chat" in the link colour, on the plain bubble."""
        for name, tokens in self.palettes.items():
            for side in ("in", "out"):
                for fill in self._fills(tokens, side):
                    self._check(
                        name, f"pencil and count on the {side} bubble", _triplet(tokens[f"--tg-meta-{side}"]), fill
                    )
                    self._check(
                        name, f"Show in chat on the {side} bubble", _triplet(tokens[f"--tg-quote-{side}"]), fill
                    )

    def test_added_words_carry_a_mark_beside_the_colour(self):
        """Added words are underlined and removed ones struck through, so the
        edit history reads without telling the tints apart (WCAG 1.4.1). The key
        under the header names both marks."""
        html = INDEX_HTML.read_text(encoding="utf-8")
        for selector in (".version-bubble .diff-ins {", ".version-key .diff-ins {"):
            rule = html[html.index(selector) :]
            rule = rule[: rule.index("}")]
            assert "text-decoration: underline;" in rule, selector
            assert "rgb(var(--tg-diff-ins-line))" in rule, selector
        for selector in ("}\n        .version-bubble .diff-del {", "}\n        .version-key .diff-del {"):
            rule = html[html.index(selector) + 1 :]
            rule = rule[: rule.index("}")]
            assert "text-decoration: line-through;" in rule, selector
        assert "{{ t('Underlined') }}</span> {{ t('was added') }}" in html
        assert ">Green</span> was added" not in html

    def test_a_missing_file_reason_reads_in_a_deleted_bubble(self):
        """A placeholder in a deleted bubble is drawn over the plain fill, like the
        other boxes, so its reason line (the time colour on the quote tint) is
        the pair measured on a live bubble. The amber reason of a file missing
        from the disk reads on the same tint."""
        html = INDEX_HTML.read_text(encoding="utf-8")
        rule = html[html.index(".message-bubble.is-deleted .media-placeholder,") :]
        rule = rule[: rule.index("}")]
        assert "linear-gradient(var(--tg-quote-bg), var(--tg-quote-bg)), rgb(var(--tg-bubble-fill))" in rule
        for name, tokens in self.palettes.items():
            for side in ("in", "out"):
                fill = self._bubble(tokens, side)
                tint = self._tinted(tokens, f"--tg-quote-bg-{side}", fill)
                self._check(name, f"meta-{side} on the placeholder", _triplet(tokens[f"--tg-meta-{side}"]), tint)
                if side == "in":
                    self._check(name, "warning on the in placeholder", _triplet(tokens["--tg-warning"]), tint)
                # The amber disc against the tint, and its glyph on it.
                disc = _triplet(tokens["--tg-warning"])
                self._check(name, f"amber disc on the {side} placeholder", disc, tint, 3.0)
                self._check(name, "glyph on the amber disc", _triplet(tokens["--tg-warning-bg"]), disc, 3.0)

    def test_the_floating_pill_reads_over_any_content(self):
        """The floating date passes over photos and bubbles: its text is measured
        over black and over white, not only over the wallpaper."""
        for name, tokens in self.palettes.items():
            fg = _triplet(re.fullmatch(r"rgb\(([\d ]+)\)", tokens["--tg-service-fg"]).group(1))
            for under in ((0, 0, 0), (255, 255, 255)):
                pill = self._tinted(tokens, "--tg-float-pill-bg", under)
                self._check(name, f"floating pill text over {under}", fg, pill)

    def test_a_focus_ring_on_the_pane_is_seen(self):
        """Focus rings drawn on the pane (Retry, the sender avatars) take --tg-focus-pane,
        a non-text indicator at 3:1 against the pane and every wallpaper stop."""
        for name, tokens in self.palettes.items():
            focus = _triplet(tokens["--tg-focus-pane"])
            unders = [_triplet(tokens["--tg-bg"])]
            unders += [_hex(stop) for stop in re.findall(r"#[0-9A-Fa-f]{6}", tokens["--tg-wall-gradient"])]
            for under in unders:
                self._check(name, f"pane focus over {under}", focus, under, 3.0)

    def test_the_panel_controls_and_banners(self):
        for name, tokens in self.palettes.items():
            # The migration banner and the transcription nudge: text, icon and
            # Dismiss in accent-faint on accent-dim, a tint of the panel.
            dim = _triplet(tokens["--tg-accent-dim"])
            self._check(name, "accent-faint on the banner", _triplet(tokens["--tg-accent-faint"]), dim)
            self._check(name, "focus on the banner", _triplet(tokens["--tg-focus"]), dim, 3.0)
            # The What changed cards sit on n950; their kind pills.
            card = _triplet(tokens["--tg-n950"])
            self._check(name, "card text n200 on n950", _triplet(tokens["--tg-n200"]), card)
            danger_pill = _over(_triplet(tokens["--tg-danger"]), 0.15, card)
            self._check(name, "deleted pill on the card", _triplet(tokens["--tg-danger-fg"]), danger_pill)
            # The theme picker: the rows' dim text on the popover and on a hovered
            # row, and the "Match system" hint on the selected row (n700 at 70%).
            popover = _triplet(tokens["--tg-n800"])
            n300 = _triplet(tokens["--tg-n300"])
            selected = _over(_triplet(tokens["--tg-n700"]), 0.7, popover)
            self._check(name, "n300 on the popover", n300, popover)
            self._check(name, "n300 on a hovered row", n300, _triplet(tokens["--tg-n700"]))
            self._check(name, "n300 on the selected row", n300, selected)
            # The "Match system" hint is n400, a step quieter than the label.
            n400 = _triplet(tokens["--tg-n400"])
            self._check(name, "hint n400 on the selected row", n400, selected)
            self._check(name, "hint n400 on a hovered row", n400, _triplet(tokens["--tg-n700"]))
            # Chat header controls, the search field's icon and the archived-chats
            # folder avatar: non-text marks at 3:1.
            self._check(
                name, "bar icon on the header", _triplet(tokens["--tg-bar-icon"]), _triplet(tokens["--tg-header"]), 3.0
            )
            self._check(
                name, "search icon on the field", _triplet(tokens["--tg-n400"]), _triplet(tokens["--tg-field"]), 3.0
            )
            self._check(
                name,
                "folder icon on the archive avatar",
                _triplet(tokens["--tg-sidebar"]),
                _triplet(tokens["--tg-archive-avatar"]),
                3.0,
            )
            # The sign-in method switch: the chosen label on its raised thumb.
            self._check(
                name, "ink on the segment thumb", _triplet(tokens["--tg-ink"]), _triplet(tokens["--tg-seg-thumb"])
            )

    def test_sidebar_and_selection_pairs(self):
        for name, tokens in self.palettes.items():
            muted = _triplet(tokens["--tg-muted"])
            # n950 is the well that boxes on a panel sit in (versions, file cards).
            for surface in ("--tg-sidebar", "--tg-header", "--tg-field", "--tg-n950"):
                self._check(name, f"muted on {surface}", muted, _triplet(tokens[surface]))
            active = _triplet(tokens["--tg-active"])
            self._check(name, "active-text on active", _triplet(tokens["--tg-active-text"]), active)
            self._check(name, "active-muted on active", _triplet(tokens["--tg-active-muted"]), active)
            on_accent = _triplet(tokens["--tg-on-accent"])
            self._check(name, "on-accent on accent-strong", on_accent, _triplet(tokens["--tg-accent-strong"]))
            self._check(name, "on-accent on accent-hover", on_accent, _triplet(tokens["--tg-accent-hover"]))
            # Account tags: the colour on its own 10% fill, over the panel and
            # over a hovered row.
            for index in range(7):
                tag = _triplet(tokens[f"--tg-tag-{index}"])
                for surface in ("--tg-sidebar", "--tg-hover"):
                    self._check(name, f"tag {index} on {surface}", tag, _over(tag, 0.10, _triplet(tokens[surface])))
            # The deleted mark outside a bubble: search hits, the info panel.
            for surface in ("--tg-sidebar", "--tg-hover"):
                self._check(
                    name, f"deleted-fg on {surface}", _triplet(tokens["--tg-deleted-fg"]), _triplet(tokens[surface])
                )
            chip_active_bg = self._tinted(tokens, "--tg-account-chip-active-bg", active)
            self._check(name, "account chip on the selected row", _triplet(tokens["--tg-active-text"]), chip_active_bg)
            # A hovered chat row lifts its second line to text-dim and its accent to accent-bright.
            hover = _triplet(tokens["--tg-hover"])
            self._check(name, "text-dim on hover", _triplet(tokens["--tg-text-dim"]), hover)
            self._check(name, "accent-bright on hover", _triplet(tokens["--tg-accent-bright"]), hover)
            # An input's outline is its only edge: 3:1 against the field and what surrounds it.
            field_border = _triplet(tokens["--tg-field-border"])
            for surface in ("--tg-field", "--tg-sidebar", "--tg-header"):
                self._check(name, f"field-border on {surface}", field_border, _triplet(tokens[surface]), 3.0)
            # A focus ring is a non-text indicator: 3:1 on the panels. On the
            # selected row it takes active-text (see the rule checked below),
            # measured above at 4.5:1.
            focus = _triplet(tokens["--tg-focus"])
            self._check(name, "focus on sidebar", focus, _triplet(tokens["--tg-sidebar"]), 3.0)
            self._check(name, "focus on header", focus, _triplet(tokens["--tg-header"]), 3.0)
            # Link-coloured text on the panels (the info panel's links).
            for surface in ("--tg-sidebar", "--tg-header"):
                self._check(
                    name, f"accent-soft on {surface}", _triplet(tokens["--tg-accent-soft"]), _triplet(tokens[surface])
                )
            # The admin chips: outlined on the n700 well, name in n300, account in n400.
            well = _triplet(tokens["--tg-n700"])
            self._check(name, "n300 chip text on n700", _triplet(tokens["--tg-n300"]), well)
            self._check(name, "n400 chip text on n700", _triplet(tokens["--tg-n400"]), well)
            # The login error's box and the pane's error pill.
            danger_chip = _over(_triplet(tokens["--tg-danger"]), 0.15, _triplet(tokens["--tg-sidebar"]))
            self._check(name, "danger-fg on its tinted box", _triplet(tokens["--tg-danger-fg"]), danger_chip)
            self._check(
                name,
                "warning-fg on warning-bg",
                _triplet(tokens["--tg-warning-fg"]),
                _triplet(tokens["--tg-warning-bg"]),
            )

    def test_the_archive_surfaces_read(self):
        """The surfaces only an archive has: a media placeholder's two lines on
        the side's quote tint, a file's extension on its disc, the shown-once
        token panel, and the tags and deleted mark on the selected row."""
        for name, tokens in self.palettes.items():
            for side in ("in", "out"):
                for fill in self._fills(tokens, side):
                    tint = self._tinted(tokens, f"--tg-quote-bg-{side}", fill)
                    self._check(
                        name, f"placeholder type on the {side} tint", _triplet(tokens[f"--tg-text-{side}"]), tint
                    )
                    self._check(
                        name, f"placeholder reason on the {side} tint", _triplet(tokens[f"--tg-meta-{side}"]), tint
                    )
            self._check(
                name,
                "file extension on its disc",
                _triplet(tokens["--tg-accent-soft"]),
                _triplet(tokens["--tg-accent-dim"]),
            )
            self._check(
                name,
                "success-fg on success-bg",
                _triplet(tokens["--tg-success-fg"]),
                _triplet(tokens["--tg-success-bg"]),
            )

    def test_the_selected_row_ring_is_its_text_colour(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        self.assertIn(".chat-row.is-active {\n            --tg-focus: var(--tg-active-text);", html)

    def test_pills_read_over_the_wallpaper(self):
        # Dates, service messages and the pane notes. The pane is --tg-bg under
        # the palette's gradient, so the pill is measured over both.
        for name, tokens in self.palettes.items():
            fg = _triplet(re.fullmatch(r"rgb\(([\d ]+)\)", tokens["--tg-service-fg"]).group(1))
            unders = [_triplet(tokens["--tg-bg"])]
            unders += [_hex(stop) for stop in re.findall(r"#[0-9A-Fa-f]{6}", tokens["--tg-wall-gradient"])]
            for under in unders:
                pill = self._tinted(tokens, "--tg-service-bg", under)
                self._check(name, f"pill text over {under}", fg, pill)

    def test_the_check_can_fail(self):
        # Positive control: the Night palette's old secondary text fails on its sidebar.
        self.assertLess(_contrast((108, 120, 131), (23, 33, 43)), 4.5)


class TestMigrationBannerTemplate(unittest.TestCase):
    """US-203 (#228): the display-only migration banner."""

    @classmethod
    def setUpClass(cls):
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def test_banner_computed_reads_migrate_pointers(self):
        self.assertIn("const migrationBanner = computed(() =>", self.html)
        start = self.html.index("const migrationBanner = computed(() =>")
        body = self.html[start : start + 900]
        self.assertIn("raw.migrate_to_id != null", body)
        self.assertIn("raw.migrate_from_id != null", body)
        self.assertIn("This group continues as a supergroup →", body)
        self.assertIn("← Migrated from ", body)

    def test_banner_is_rendered_and_exported(self):
        # Rendered only when the pointer data exists (degrades to no banner).
        self.assertIn('v-if="migrationBanner && !showPinnedOnly"', self.html)
        self.assertIn("{{ migrationBanner.text }}", self.html)
        self.assertIn("migrationBanner,", self.html)  # exported from setup()


class TestGroupAvatarRenderTemplate(unittest.TestCase):
    """US-210/US-211: the avatar slot renders photo-or-initials in group chats."""

    @classmethod
    def setUpClass(cls):
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def test_avatar_gutter_is_group_and_non_own_only(self):
        self.assertIn('v-if="isGroup && !isOwnMessage(msg)"', self.html)

    def test_imported_supergroups_are_treated_as_groups(self):
        start = self.html.index("const isGroup = computed(() =>")
        body = self.html[start : start + 400]
        self.assertIn("'supergroup'", body)

    def test_photo_falls_back_to_initials_on_error(self):
        # Mirror the chat.avatar_url @error pattern: null the url so the
        # initials template renders instead.
        self.assertIn('v-if="msg.sender_avatar_url"', self.html)
        self.assertIn('@error="msg.sender_avatar_url = null"', self.html)
        self.assertIn("{{ getSenderInitials(msg) }}", self.html)

    def test_sender_avatar_img_is_lazy(self):
        # The sender-avatar <img> must be lazy like every other <img> so a group
        # page doesn't eagerly fetch every member avatar.
        start = self.html.index('v-if="msg.sender_avatar_url"')
        img = self.html[start : start + 300]
        self.assertIn('loading="lazy"', img)

    def test_deferred_download_is_documented(self):
        # A visible note that proactive member-avatar download is deferred.
        self.assertIn("slice 2b", self.html)


PHOTO_1 = 1111


PHOTO_2 = 2222


_PRELUDE_FETCH = (
    "const fetch = async (url, init) => { requests.push([url, init && init.method]); "
    "return { ok: fetchOk, status: fetchOk ? 200 : 500 }; };"
)


def _avatar_script(body: str) -> str:
    assert _PRELUDE_FETCH in PRELUDE, "the info panel harness changed its fetch stub"
    prelude = PRELUDE.replace(
        _PRELUDE_FETCH,
        "let fetchBody = [];\n"
        "const fetch = async (url, init) => { requests.push([url, init && init.method]); "
        "return { ok: fetchOk, status: fetchOk ? 200 : 500, json: async () => fetchBody }; };",
    )
    html = INDEX_HTML.read_text(encoding="utf-8")
    # The lightbox lives outside the panel block; openPreviousAvatar reaches it by name.
    lightbox = (
        "const lightboxList = ref([]); const lightboxIndex = ref(0); const lightboxMedia = ref(null); const lightboxTotal = ref(0);\n"
        "const handleLightboxKeydown = () => {};\n"
        "const showLightbox = () => { lightboxOpen.value = true; };"
    )
    run = "(async () => {\n" + body + "\n})().catch(e => { console.error(e); process.exit(1); });"
    return "\n".join([prelude, _panel_block(html, {"file": False, "path": False}), lightbox, run])


def _row(photo_id, available=True, ref="c1"):
    return {
        "photo_id": photo_id,
        "seen_at": "2026-01-02T03:04:05",
        "url": None if photo_id is None else f"/media/avatar/{ref}?photo_id={photo_id}",
        "available": available,
    }


class TestPreviousPhotosRow:
    def test_markup_is_in_the_info_panel(self):
        html = INDEX_HTML.read_text(encoding="utf-8")
        panel = html[html.index('<aside v-if="showInfoPanel && selectedChat" id="info-panel"') :]
        panel = panel[: panel.index("</aside>")]
        assert 'v-if="previousAvatars.length"' in panel
        assert "{{ t('Earlier photos') }}" in panel
        assert '@click="openPreviousAvatar(index)"' in panel
        assert ':src="entry.url"' in panel

    def test_the_avatar_lightbox_offers_no_download_link(self):
        """The media route's ?download=1 does not exist on the avatar route."""
        html = INDEX_HTML.read_text(encoding="utf-8")
        assert '<a v-if="lightboxMedia && !noDownload && !lightboxMedia.isAvatar"' in html

    def test_entries_exclude_the_current_photo_missing_files_and_repeats(self):
        rows = [_row(PHOTO_1), _row(PHOTO_2), _row(9999, available=False), _row(PHOTO_1), _row(3333), _row(PHOTO_2)]
        _run_node(
            _avatar_script(f"""
assert.deepEqual(previousAvatarEntries({json.dumps(rows)}).map(r => r.photo_id), [2222, 3333]);
assert.deepEqual(previousAvatarEntries([{json.dumps(_row(PHOTO_1))}]), [], 'only the current photo: no row');
assert.deepEqual(previousAvatarEntries([]), []);
assert.deepEqual(
    previousAvatarEntries({json.dumps([_row(None), _row(PHOTO_1)])}).map(r => r.photo_id), [1111],
    'after a removal every photo still on disk is an earlier one');
""")
        )

    def test_opening_the_panel_loads_the_history_and_a_click_opens_the_lightbox(self):
        rows = [_row(PHOTO_1), _row(PHOTO_2)]
        _run_node(
            _avatar_script(f"""
const avatarWatch = watchers.find(w => String(w.source).includes('showInfoPanel'));
fetchBody = {json.dumps(rows)};
showInfoPanel.value = true;
avatarWatch.fn(avatarWatch.source());
await new Promise(r => setTimeout(r, 0));
assert.deepEqual(requests.at(-1), ['/api/chats/c1/avatars', undefined]);
assert.deepEqual(previousAvatars.value.map(r => r.photo_id), [2222]);

openPreviousAvatar(0);
assert.equal(lightboxOpen.value, true);
assert.equal(lightboxMedia.value.media.url, '/media/avatar/c1?photo_id=2222');
assert.equal(lightboxMedia.value.isAvatar, true);

// A response for a chat the viewer has since left is dropped.
fetchBody = {json.dumps([_row(PHOTO_2), _row(PHOTO_1)])};
avatarWatch.fn('c1');
selectedChat.value = {{ ref: 'c2', type: 'group' }};
await new Promise(r => setTimeout(r, 0));
assert.deepEqual(previousAvatars.value, [], 'the stale answer never decorates the next chat');
""")
        )
