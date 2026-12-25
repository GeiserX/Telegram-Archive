"""A round video draws as a circle in the bubble, the gallery and the lightbox."""

import re

import pytest
from page import INDEX_HTML


class TestViewerRendersRoundVideos:
    @pytest.fixture(scope="class")
    def html(self) -> str:
        return INDEX_HTML.read_text(encoding="utf-8")

    def test_the_sound_toggle_is_reachable_without_a_mouse(self, html: str) -> None:
        """A bare <video> with no native controls has no focus target and no key
        handler, so the toggle was mouse-only."""
        block = html[html.index('class="round-video gif-video cursor-pointer"') :][:700]
        assert 'tabindex="0"' in block
        assert ':aria-label="t(roundVideoHint)"' in block
        assert "@keydown.enter.prevent" in block
        assert "@keydown.space.prevent" in block

    def test_the_bubble_has_a_branch_for_video_note(self, html):
        assert "msg.media?.type === 'video_note'" in html
        assert 'class="round-video gif-video cursor-pointer"' in html

    def test_the_branch_precedes_the_generic_file_fallback(self, html):
        """v-else-if order decides everything here: a branch after the generic
        `<a v-else>` row would never be reached."""
        branch = html.index("msg.media?.type === 'video_note'")
        fallback = html.index("<!-- Other documents / files -->")
        assert branch < fallback

    def test_it_opts_into_the_existing_autoplay_observer(self, html):
        """`gif-video` is the selector setupGifObserver watches, so visibility
        playback needs no new code — and if that class is dropped, this fails."""
        assert "gif-video" in html[html.index("msg.media?.type === 'video_note'") :][:1400]
        assert "document.querySelectorAll('.gif-video')" in html

    def test_the_circle_outranks_the_bubble_video_rule(self, html):
        """`.message-bubble video` is (0,1,1) and would stretch the circle to the
        bubble's width. The round rule must be scoped to the bubble too, at
        (0,2,1) — measured in a real browser as 240x240 against 520x150 for a
        plain video in the same bubble."""
        assert ".message-bubble .round-video {" in html
        assert ".round-video {" not in html.replace(".message-bubble .round-video {", "")

    def test_both_axes_ride_one_custom_property(self, html):
        """Capping only the width leaves height:auto in play and the circle
        becomes an ellipse on narrow screens."""
        block = html[html.index(".message-bubble .round-video {") :][:420]
        assert "--round-video-size: min(240px, 60vw);" in block
        assert "width: var(--round-video-size);" in block
        assert "height: var(--round-video-size);" in block
        assert "border-radius: 50%;" in block

    def test_the_gallery_badge_counts_what_the_gallery_fetches(self, html):
        """These two lists must agree or the tab badge disagrees with its own
        grid. #424 added video_note to the filter and not to the count."""
        types = re.search(r"photos: '([^']+)'", html).group(1).split(",")
        counts = re.search(r"photos: \((.*?)\),", html).group(1)
        for t in types:
            assert f"data.{t}" in counts, f"{t} is fetched but never counted"

    def test_a_round_video_is_not_a_dead_gallery_tile(self, html):
        """openMediaItem had no branch for it, so the tile was a silent no-op.
        Since #988 it opens the media viewer like any clip: the Photos & Videos
        tab counts it, so the viewer's "of N" must be able to reach it."""
        block = html[html.index("const openMediaItem = (item) =>") :][:900]
        assert "item.type === 'video_note'" in block
        assert "jumpToMessage(item)" not in block
        gallery = html[html.index("const galleryLightboxList = () =>") :][:600]
        assert "m.type === 'video_note'" in gallery

    def test_a_round_video_reaches_the_lightbox_only_from_the_gallery(self, html):
        """The overlay is `<img v-if>` / `<video v-else-if>` with NO `v-else`, so
        a type routed into it without an arm in the predicate produces a black
        modal with chrome and no media. The gallery routes round videos in
        (#988), so the predicate plays them. The chat's own navigation list
        still leaves them out: in the message list they play in place."""
        predicate = html[html.index("const isLightboxVideo = (msg) => {") :][:300]
        assert "msg.media?.type === 'video_note'" in predicate
        nav = html[html.index("const mediaMessages = computed(") :][:500]
        assert "video_note" not in nav

    def test_a_broken_round_video_says_so(self, html):
        """Without a failure arm a 404 renders a blank circle, which reads as
        data loss rather than a broken link. The rescan can cause exactly that
        for a tab left open across it."""
        # The shared placeholder takes a flagged row's place, in the circle's
        # shape, and says the file is missing from the disk.
        body = html[html.index("const mediaPlaceholder = (msg) => {") :]
        body = body[: body.index("\n                }\n")]
        assert "const missing = !!media.file_path && mediaUnavailable(msg)" in body
        which = html[html.index("const mediaMissingReason = (msg) => {") :]
        # A row marked for a new download reads "not downloaded yet" instead (test_truncated_media).
        assert "if (media.file_path && msg.mediaLoadFailed && media.downloaded !== false) return 'missing'" in which
        assert "missing: 'missing from the archive disk'" in html
        assert "if (media.type === 'video_note') {" in body
        assert "shape: 'round'" in body
        assert '@error="handleMediaError($event, msg)"' in html[html.index("msg.media?.type === 'video_note'") :][:3000]

    def test_the_reply_quote_has_a_human_label(self, html):
        """Without an entry the raw column value 'video_note' is shown to users."""
        labels = html[html.index("const replyMediaLabels = {") :][:400]
        assert "video_note: 'Video message'," in labels
