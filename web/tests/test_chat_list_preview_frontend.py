"""The words of the last-message line under each chat in the sidebar."""

import json
import unittest

from page import INDEX_HTML
from test_frontend_bootstrap import _run_setup_program

HTML = INDEX_HTML.read_text(encoding="utf-8")


_DECLARATIONS = (
    "const SERVICE_PREDICATES = {",
    "const SERVICE_TITLE_PREDICATES = {",
    "const SERVICE_UNKNOWN_SUBJECT = {",
    "const serviceRawData = (msg) =>",
    "const serviceActionType = (msg) =>",
    "const serviceActorIsSender = (msg) =>",
    "const serviceMessagePredicate = (msg) =>",
    "const serviceMessageView = (msg) =>",
    "const CHAT_PREVIEW_WORDS = {",
    "const chatPreviewText = (preview) =>",
)


def _words(previews: list) -> list:
    return _run_setup_program(
        HTML,
        _DECLARATIONS,
        "const getSenderName = () => { throw new Error('a preview has no sender to look up') }\n"
        "const t = (key, params) => key.replace(/\\{(\\w+)\\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match)\n",
        f"console.log(JSON.stringify({json.dumps(previews)}.map(chatPreviewText)))",
    )


class TestViewerWords(unittest.TestCase):
    def test_text_shows_as_sent(self) -> None:
        self.assertEqual(_words([{"kind": "text", "text": "See you at seven"}]), ["See you at seven"])

    def test_a_caption_wins_over_the_media_word(self) -> None:
        self.assertEqual(_words([{"kind": "photo", "text": "Top of the pass"}]), ["Top of the pass"])

    def test_media_with_no_text_is_named_by_a_word(self) -> None:
        kinds = ["photo", "video", "voice", "video_note", "document", "sticker", "geo", "contact", "venue"]
        self.assertEqual(
            _words([{"kind": kind, "text": None} for kind in kinds]),
            ["Photo", "Video", "Voice message", "Video message", "File", "Sticker", "Location", "Contact", "Location"],
        )

    def test_a_poll_shows_its_question_after_the_chart_mark(self) -> None:
        self.assertEqual(
            _words([{"kind": "poll", "text": "Which trail next?"}, {"kind": "poll", "text": None}]),
            ["\U0001f4ca Which trail next?", "Poll"],
        )

    def test_a_service_row_without_a_sentence_is_worded_from_its_action(self) -> None:
        self.assertEqual(
            _words(
                [
                    {"kind": "service", "text": None, "action": "chat_edit_photo"},
                    {"kind": "service", "text": None, "action": "chat_edit_title", "action_title": "Trail Crew"},
                    {"kind": "service", "text": None, "action": "something_new"},
                    {"kind": "service", "text": "Esme left the group"},
                ]
            ),
            [
                "Someone changed the group photo",
                'Someone changed the group name to "Trail Crew"',
                "Service message",
                "Esme left the group",
            ],
        )

    def test_an_unknown_or_hostile_kind_never_reads_the_prototype(self) -> None:
        self.assertEqual(
            _words([{"kind": "constructor", "text": None}, {"kind": "message", "text": None}, None]),
            ["Message", "Message", ""],
        )
