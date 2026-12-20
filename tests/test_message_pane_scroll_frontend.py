"""The pane's bottom snaps follow the newest message, never a reader who scrolled up."""

from __future__ import annotations

import unittest

from test_frontend_bootstrap import INDEX_HTML, NODE, _run_setup_program

# flex-col-reverse: scrollTop 0 is the newest message, negative is scrolled up.
_PRELUDE = """
const pane = { scrollTop: 0, scrollHeight: 4000, clientHeight: 600 }
const messagesContainer = { value: pane }
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
const requestAnimationFrame = (fn) => setTimeout(fn, 16)
"""

_DECLARATIONS = (
    "const STICK_TO_BOTTOM_PX = ",
    "const isNearMessageBottom = (container) =>",
    "const scrollToBottom = (immediate = false) =>",
)


@unittest.skipUnless(NODE, "node is required to execute the scroll helpers")
class TestTheBottomSnapsLeaveAReaderInPlace(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def _run(self, drive: str) -> dict:
        epilogue = (
            "(async () => {\n" + drive + "\nconsole.log(JSON.stringify({ top: pane.scrollTop }))\n"
            "})().catch((e) => { console.error(e); process.exit(1) })"
        )
        return _run_setup_program(self.html, _DECLARATIONS, _PRELUDE, epilogue)

    def test_a_reader_who_scrolls_up_keeps_their_place(self) -> None:
        # The reader scrolls up between the first snap and the later ones.
        out = self._run("scrollToBottom()\nawait sleep(50)\npane.scrollTop = -1500\nawait sleep(400)")
        self.assertEqual(out, {"top": -1500})

    def test_media_that_grows_near_the_bottom_is_still_followed(self) -> None:
        # A row's media loads and nudges the pane; the later snaps bring it back.
        out = self._run("scrollToBottom()\nawait sleep(50)\npane.scrollTop = -120\nawait sleep(400)")
        self.assertEqual(out, {"top": 0})

    def test_an_explicit_snap_still_reaches_the_bottom_from_far_up(self) -> None:
        out = self._run("pane.scrollTop = -3000\nscrollToBottom()\nawait sleep(400)")
        self.assertEqual(out, {"top": 0})


if __name__ == "__main__":
    unittest.main()
