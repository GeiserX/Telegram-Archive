# SPDX-License-Identifier: GPL-3.0-or-later
"""SQLite viewer checks with independent expected outcomes, including for the reference.

Run from the repository root with the differential harness dependencies:
    python -m rust.parity.viewer.workflow_checks --binary /absolute/path/to/viewer
    python -m rust.parity.viewer.workflow_checks --reference
"""

import argparse
import secrets
import sqlite3
import tempfile
import unittest
from contextlib import ExitStack, closing
from pathlib import Path
from urllib.parse import urlencode

from . import __main__ as driver
from .scenarios import CHAT, SOCKET, Case, get, post, scenarios
from .wire import Peer

MESSAGES = CHAT + "/messages"


class ViewerWorkflows(unittest.TestCase):
    command = driver.PYTHON

    @classmethod
    def setUpClass(cls):
        temporary = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temporary.cleanup)
        cls.root = Path(temporary.name)
        driver.prepare(cls.root, True, None)

    def viewer(self, fixture="archive", timezone="America/New_York"):
        work = self.root / self._testMethodName
        stack = self.enterContext(ExitStack())
        password, key = secrets.token_hex(24), secrets.token_bytes(32)
        port = driver.start(
            stack, self.command, work, self.root / fixture, password, key, False, {"VIEWER_TIMEZONE": timezone}
        )
        self.peer = Peer(f"http://{driver.HOST}:{port}", key)
        stack.callback(self.peer.close)
        browse = next(s for s in scenarios(password) if s.name == "browse")
        self.peer.step(browse.steps[0])
        self.db = self.enterContext(closing(sqlite3.connect(work / "data/archive.db")))

    def read(self, path, **params):
        return self.peer.step(get(path + "?" + urlencode(params)))["body"]

    def insert(self, topic, rows):
        with self.db:
            self.db.executemany(
                """INSERT INTO messages(account_id,chat_id,id,date,created_at,reply_to_top_id,is_pinned,is_outgoing)
                   VALUES(1,7,?,?,?,?,0,0)""",
                [(i, stamp, stamp, topic) for i, stamp in rows],
            )

    def test_load_older_moves_past_tied_rows(self):
        self.viewer("legacy")
        for topic, fraction in [(3, ".000000"), (4, "")]:
            with self.subTest(fraction=fraction):
                base = topic * 100
                self.insert(topic, [(base + i, "2024-03-10 05:00:00" + fraction) for i in range(51)])
                page = self.read(MESSAGES, topic_id=topic, limit=50)
                self.assertEqual([r["id"] for r in page], list(range(base + 50, base, -1)))
                older = self.read(
                    MESSAGES, topic_id=topic, limit=50, before_date=page[-1]["date"], before_id=page[-1]["id"]
                )
                self.assertEqual([r["id"] for r in older], [base])

    def test_midnight_on_a_short_local_day(self):
        self.viewer("legacy")
        for topic, fraction in [(3, ".000000"), (4, "")]:
            base = topic * 100
            self.insert(topic, [(base, "2024-03-10 05:00:00" + fraction), (base + 1, "2024-03-11 04:00:01" + fraction)])
            args = {"timezone": "America/New_York", "topic_id": topic}
            with self.subTest(fraction=fraction, endpoint="dates"):
                month = self.read(MESSAGES + "/dates", month="2024-03", **args)
                self.assertEqual(month["dates"], ["2024-03-10", "2024-03-11"])
            with self.subTest(fraction=fraction, endpoint="by-date"):
                target = self.read(MESSAGES + "/by-date", date="2024-03-10", **args)
                self.assertEqual(target["id"], base)

    def test_stats_zone_round_trips_to_calendar(self):
        self.viewer(timezone="utc")
        zone = self.read("/api/stats")["timezone"]
        with self.subTest(zone=zone, endpoint="dates"):
            dates = self.read(MESSAGES + "/dates", month="2024-01", timezone=zone)
            self.assertEqual(dates["dates"], ["2024-01-02"])
        with self.subTest(zone=zone, endpoint="by-date"):
            row = self.read(MESSAGES + "/by-date", date="2024-01-02", timezone=zone)
            self.assertIn(row["id"], (1, 2))

    def test_legacy_changes_walk_terminates(self):
        self.viewer("legacy")
        page = self.read("/api/changes", limit=1)
        for expected in ["deleted", "edited"]:
            self.assertEqual([r["kind"] for r in page["changes"]], [expected])
            self.assertEqual(page["next_cursor"], "<last>")
            page = self.peer.step(get("/api/changes?limit=1&cursor={cursor}"))["body"]
        self.assertEqual([r["kind"] for r in page["changes"]], [])
        self.assertIsNone(page["next_cursor"])

    def test_audio_queue_both_directions(self):
        self.viewer()
        self.insert(3, [(i, f"2024-01-02 12:00:0{i}.000000") for i in (3, 4, 5)])
        with self.db:
            self.db.executemany(
                """INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,file_path)
                   VALUES(1,7,?,?,'voice',1,'7/sample.ogg')""",
                [(i, f"import_{i}") for i in (3, 4, 5)],
            )
        first = self.read(CHAT + "/media", types="voice", limit=2)
        self.assertTrue(first["has_more"])
        self.assertEqual([r["id"] for r in first["items"]], ["5_voice", "4_voice"])
        for param, expected in [("before_id", ["3_voice", "1_voice"]), ("after_id", ["5_voice"])]:
            page = self.read(CHAT + "/media", types="voice", limit=2, **{param: first["items"][-1]["id"]})
            self.assertEqual([r["id"] for r in page["items"]], expected)
            self.assertFalse(page["has_more"])

    def assert_quiet_after_pin(self, message_id=1):
        # Exercise a quiet write and a real notification on the same socket.
        # Both viewers must suppress quiet updates, even past two poll ticks.
        with self.db:
            self.db.execute(
                "UPDATE messages SET is_pinned=1-is_pinned WHERE account_id=1 AND chat_id=7 AND id=?",
                (message_id,),
            )
        data = {"message_ids": [message_id], "pinned": True}
        body = {"type": "pin", "account_id": 1, "chat_id": 7, "data": data}
        marker = self.peer.step(post("/internal/push", body=body))["event"]
        self.assertEqual(marker, {"type": "pin", "chat_ref": "sample-room", **data})
        with self.assertRaises(TimeoutError):
            extra = self.peer.socket.recv(timeout=5)
            self.fail(f"unexpected frame after pin: {extra!r}")

    def test_committed_edit_is_delivered_once(self):
        self.viewer()
        self.peer.step(Case("WS", SOCKET, 101))
        with self.db:
            self.db.execute(
                """INSERT INTO message_versions(account_id,chat_id,message_id,date,captured_at,text,change_hash)
                   SELECT account_id,chat_id,id,date,'2024-01-03 12:00:00.000000',text,'second'
                   FROM messages WHERE account_id=1 AND chat_id=7 AND id=1"""
            )
            self.db.execute(
                """UPDATE messages SET text='after',edit_date='2024-01-03 12:00:00.000000',edit_hide=0
                   WHERE account_id=1 AND chat_id=7 AND id=1"""
            )
        data = {"message_id": 1, "new_text": "after", "edit_date": "2024-01-03T12:00:00", "edit_hide": 0}
        body = {"type": "edit", "account_id": 1, "chat_id": 7, "data": data}
        first = self.peer.step(post("/internal/push", body=body))["event"]
        self.assertEqual(first["message_id"], 1)
        self.assert_quiet_after_pin()

    def test_hidden_reaction_update_is_not_an_edit(self):
        self.viewer()
        self.insert(3, [(3, "2024-01-02 12:01:00.000000")])
        self.peer.step(Case("WS", SOCKET, 101))
        with self.db:
            self.db.execute(
                """UPDATE messages SET edit_hide=1,edit_date='2024-01-04 12:00:00.000000'
                   WHERE account_id=1 AND chat_id=7 AND id=3"""
            )
        self.assert_quiet_after_pin(3)

    def test_download_completion_is_not_an_edit(self):
        self.viewer()
        self.peer.step(Case("WS", SOCKET, 101))
        with self.db:
            self.db.execute(
                """UPDATE media SET downloaded=1,file_path='7/picture.png'
                   WHERE account_id=1 AND chat_id=7 AND id='sample-file'"""
            )
        self.assert_quiet_after_pin()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--binary", type=Path)
    mode.add_argument("--reference", action="store_true")
    options = parser.parse_args()
    if options.binary:
        ViewerWorkflows.command = [str(options.binary.resolve(strict=True))]
    unittest.main(argv=[__file__], verbosity=2)
