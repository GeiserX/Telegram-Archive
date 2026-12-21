# SPDX-License-Identifier: GPL-3.0-or-later
"""The v10 timestamp and boolean mapping. Synthetic payloads only; no service needed."""

import copy
import re
import unittest
from pathlib import Path

from .v10_shapes import (
    BOOLEAN,
    FRAMES,
    ID_STRING,
    LOCAL_TIME,
    ROUTES,
    UTC_TIME,
    ShapeError,
    expected_v10,
    expected_v10_frame,
    manifest,
)

ROOT = Path(__file__).resolve().parents[3]
DOC = ROOT / "docs/rust-rewrite/API-10.md"
VIEWER = ROOT / "telegram_archive/web/main.py"
CHAT = "/api/chats/{chat_ref}"


def message(**extra):
    row = {
        "id": 7,
        "date": "2026-01-02T03:04:05",
        "edit_date": None,
        "edit_hide": None,
        "created_at": "2026-01-02T03:04:06.250000",
        "is_outgoing": 1,
        "is_pinned": 0,
        "is_deleted": 0,
        "deleted_at": None,
        "sender_account_deleted_at": None,
        "version_count": 1,
        "raw_data": {"geo_live": {"at": "2026-01-02T03:04:05"}, "poll": {"closed": 0}},
        "media": {"id": "7_voice", "downloaded": True, "transcripts": [], "transcript": None},
        "reactions": [{"emoji": "x", "count": 1, "user_ids": []}],
        "removed_reactions": [],
        "reaction_history": [],
        "reaction_history_omitted": 0,
        "snapshots": {},
    }
    row.update(extra)
    return row


class TimestampTests(unittest.TestCase):
    def check(self, value, expected, *, backup_tz="UTC", route=("GET", CHAT + "/stats")):
        body = expected_v10(*route, {"first_message_date": value}, backup_tz=backup_tz)
        self.assertEqual(body["first_message_date"], expected)

    def test_naive_is_utc_and_gains_z(self):
        self.check("2026-01-02T03:04:05", "2026-01-02T03:04:05Z")

    def test_microseconds_keep_six_digits(self):
        self.check("2026-01-02T03:04:05.000250", "2026-01-02T03:04:05.000250Z")

    def test_zero_fraction_is_dropped_as_isoformat_drops_it(self):
        self.check("2026-01-02T03:04:05.000000", "2026-01-02T03:04:05Z")

    def test_short_fraction_is_padded_and_long_fraction_cut(self):
        self.check("2026-01-02T03:04:05.5", "2026-01-02T03:04:05.500000Z")
        self.check("2026-01-02T03:04:05.123456999", "2026-01-02T03:04:05.123456Z")

    def test_utc_offset_and_z_become_z(self):
        self.check("2026-01-02T03:04:05.503118+00:00", "2026-01-02T03:04:05.503118Z")
        self.check("2026-01-02T03:04:05Z", "2026-01-02T03:04:05Z")

    def test_other_offset_is_converted_to_the_same_instant(self):
        self.check("2026-01-02T01:30:00+02:00", "2026-01-01T23:30:00Z")
        self.check("2026-01-01T23:30:00-01:15", "2026-01-02T00:45:00Z")

    def test_space_separator_is_accepted(self):
        self.check("2026-01-02 03:04:05", "2026-01-02T03:04:05Z")

    def test_null_stays_null(self):
        self.check(None, None)

    def test_unexpected_values_raise_with_their_path(self):
        for bad in ("yesterday", "2026-01-02", "2026-13-02T03:04:05", 1735689600, True):
            with self.subTest(bad=bad), self.assertRaisesRegex(ShapeError, r"\$\.first_message_date"):
                self.check(bad, None)

    def test_listener_start_is_read_in_the_backup_zone(self):
        payload = {
            "listeners": [
                {
                    "account_id": 1,
                    "active": True,
                    "active_since": "2026-07-01T12:00:00",
                    "last_update_at": "2026-07-01T10:00:30.000100+00:00",
                    "deletions_blocked": 0,
                    "last_rate_limit_at": None,
                }
            ]
        }
        madrid = expected_v10("GET", "/api/status", payload, backup_tz="Europe/Madrid")
        self.assertEqual(madrid["listeners"][0]["active_since"], "2026-07-01T10:00:00Z")
        self.assertEqual(madrid["listeners"][0]["last_update_at"], "2026-07-01T10:00:30.000100Z")
        self.assertEqual(madrid["listeners"][0]["deletions_blocked"], 0)
        utc = expected_v10("GET", "/api/status", payload)
        self.assertEqual(utc["listeners"][0]["active_since"], "2026-07-01T12:00:00Z")

    def test_local_value_with_offset_ignores_the_backup_zone(self):
        body = expected_v10(
            "GET", "/api/stats", {"listener_active_since": "2026-07-01T12:00:00Z"}, backup_tz="Asia/Tokyo"
        )
        self.assertEqual(body["listener_active_since"], "2026-07-01T12:00:00Z")

    def test_output_is_a_fixed_point(self):
        once = expected_v10("GET", CHAT + "/messages", [message(edit_date="2026-01-02T03:04:06+00:00")])
        self.assertEqual(expected_v10("GET", CHAT + "/messages", once), once)


class IdStringTests(unittest.TestCase):
    """#1010: a 64-bit Telegram photo id goes out as a string of digits."""

    def test_avatar_photo_id_becomes_a_string(self):
        body = expected_v10(
            "GET",
            "/api/chats",
            {
                "chats": [
                    {"id": 123456789, "avatar_photo_id": 5123456789012345678},
                    {"id": 123456790, "avatar_photo_id": None},
                    {"id": 123456791},
                ],
                "has_more": False,
            },
        )
        self.assertEqual(body["chats"][0], {"id": 123456789, "avatar_photo_id": "5123456789012345678"})
        self.assertEqual(body["chats"][1]["avatar_photo_id"], None)
        self.assertNotIn("avatar_photo_id", body["chats"][2])
        one = expected_v10("GET", CHAT, {"avatar_photo_id": -5123456789012345678})
        self.assertEqual(one, {"avatar_photo_id": "-5123456789012345678"})
        self.assertEqual(expected_v10("GET", CHAT, one), one)

    def test_other_values_raise(self):
        for bad in ("12a", 1.5, True, []):
            with self.subTest(bad=bad), self.assertRaisesRegex(ShapeError, r"\$\.avatar_photo_id"):
                expected_v10("GET", CHAT, {"avatar_photo_id": bad})


class BooleanTests(unittest.TestCase):
    def test_zero_and_one_become_booleans(self):
        body = expected_v10("POST", "/api/admin/tokens", {"id": 5, "no_download": 1, "expires_at": None})
        self.assertIs(body["no_download"], True)
        self.assertEqual(body["id"], 5)
        body = expected_v10("POST", "/api/admin/viewers", {"is_active": 1, "no_download": 0})
        self.assertEqual(body, {"is_active": True, "no_download": False})

    def test_booleans_and_nulls_pass(self):
        body = expected_v10("GET", "/api/auth/check", {"authenticated": True, "no_download": None})
        self.assertEqual(body, {"authenticated": True, "no_download": None})

    def test_other_values_raise(self):
        for bad in (2, -1, "1", "true", 1.0, []):
            with self.subTest(bad=bad), self.assertRaisesRegex(ShapeError, r"\$\.is_revoked"):
                expected_v10("PUT", "/api/admin/tokens/{token_id}", {"is_revoked": bad})

    def test_edit_hide_keeps_its_three_states(self):
        rows = [message(edit_hide=1), message(edit_hide=0), message(edit_hide=None)]
        body = expected_v10("GET", CHAT + "/pinned", rows)
        self.assertEqual([row["edit_hide"] for row in body], [1, 0, None])
        self.assertIs(type(body[0]["edit_hide"]), int)
        self.assertIs(type(body[1]["edit_hide"]), int)


class ScopeTests(unittest.TestCase):
    def test_message_changes_only_named_fields(self):
        row = message(
            removed_reactions=[{"emoji": "x", "count": 1, "count_before": 2, "removed_at": "2026-01-03T00:00:00"}],
            reaction_history=[{"emoji": "x", "count": 0, "previous_count": 1, "observed_at": "2026-01-03T00:00:00"}],
            snapshots={"poll": {"payload": {"closed": 1}, "observed_at": "2026-01-03T00:00:00", "count": 1}},
        )
        row["media"]["transcripts"] = [{"id": 1, "status": "done", "requested_at": "2026-01-03T00:00:00"}]
        before = copy.deepcopy(row)
        out = expected_v10("GET", CHAT + "/messages", [row])[0]
        self.assertEqual(row, before, "the input is never changed")
        expected = copy.deepcopy(before)
        expected.update(
            date="2026-01-02T03:04:05Z", created_at="2026-01-02T03:04:06.250000Z", is_outgoing=True, is_pinned=False
        )
        expected["is_deleted"] = False
        expected["removed_reactions"][0]["removed_at"] = "2026-01-03T00:00:00Z"
        expected["reaction_history"][0]["observed_at"] = "2026-01-03T00:00:00Z"
        expected["snapshots"]["poll"]["observed_at"] = "2026-01-03T00:00:00Z"
        expected["media"]["transcripts"][0]["requested_at"] = "2026-01-03T00:00:00Z"
        self.assertEqual(out, expected)
        # Stored Telegram data, counts and ids keep their 9.x types.
        self.assertEqual(out["raw_data"], before["raw_data"])
        self.assertEqual(out["version_count"], 1)
        self.assertEqual(out["reaction_history"][0]["count"], 0)

    def test_absent_fields_stay_absent(self):
        self.assertEqual(expected_v10("GET", CHAT + "/messages", [{"id": 1}]), [{"id": 1}])
        self.assertEqual(expected_v10("GET", "/api/auth/check", {"authenticated": False}), {"authenticated": False})

    def test_routes_without_fields_and_non_json_pass_unchanged(self):
        counts = {"count": 1, "date": "2026-01-02T03:04:05"}
        self.assertEqual(expected_v10("GET", CHAT + "/messages/search-count", counts), counts)
        self.assertEqual(
            expected_v10("GET", "/api/folders", {"folders": [{"sort_order": 0}]}), {"folders": [{"sort_order": 0}]}
        )
        export = {"messages": [{"date": "2026-01-02T03:04:05", "is_deleted": True, "edit_hide": 1}]}
        self.assertEqual(expected_v10("GET", CHAT + "/export", export), export)
        digest = b"\x00" * 32
        self.assertIs(expected_v10("GET", "/media/{chat_ref}/{media_key}", digest), digest)

    def test_concrete_paths_and_query_strings_resolve(self):
        rows = [message()]
        by_template = expected_v10("GET", CHAT + "/messages", rows)
        self.assertEqual(expected_v10("GET", "/api/chats/sample-room/messages?limit=1", rows), by_template)
        version = [{"date": "2026-01-02T03:04:05", "captured_at": "2026-01-02T03:04:06", "media_only": True}]
        self.assertEqual(
            expected_v10("GET", "/api/chats/sample-room/messages/7/versions", version)[0]["captured_at"],
            "2026-01-02T03:04:06Z",
        )
        self.assertEqual(expected_v10("get", "/api/chats/sample-room", {"is_forum": 1}), {"is_forum": True})

    def test_wrong_method_is_not_mapped(self):
        self.assertEqual(expected_v10("DELETE", "/api/admin/tokens", {"no_download": 1}), {"no_download": 1})

    def test_error_bodies_pass_unchanged(self):
        detail = {"detail": [{"loc": ["query", "limit"], "input": "0"}]}
        self.assertEqual(expected_v10("GET", CHAT + "/messages", detail, status=422), detail)
        self.assertEqual(expected_v10("GET", "/api/admin/tokens", {"detail": "x"}, status=403), {"detail": "x"})

    def test_a_shape_v10_has_no_rule_for_raises(self):
        with self.assertRaisesRegex(ShapeError, r"expected list"):
            expected_v10("GET", CHAT + "/messages", {"detail": "not a list"})
        with self.assertRaisesRegex(ShapeError, r"\$\[0\]\.media: expected an object"):
            expected_v10("GET", CHAT + "/messages", [message(media="7_photo")])

    def test_custom_emoji_values_are_checked_per_id(self):
        body = {"8": {"kind": "image", "alt": "x", "text_color": False, "ready": True}}
        self.assertEqual(expected_v10("GET", "/api/custom-emoji", body), body)
        with self.assertRaisesRegex(ShapeError, r"\$\.8\.ready"):
            expected_v10("GET", "/api/custom-emoji", {"8": {"ready": "yes"}})

    def test_documented_status_example(self):
        status = {
            "backup": {"last_run": "2026-09-28T03:00:12Z", "in_progress": False},
            "stats_calculated_at": "2026-09-28T00:00:05",
            "listeners": [
                {
                    "account_id": 1,
                    "active": True,
                    "active_since": "2026-09-27T18:04:40",
                    "last_update_at": "2026-09-28T09:41:12.503118+00:00",
                    "deletions_blocked": 0,
                    "last_rate_limit_at": None,
                }
            ],
            "media": {"downloaded": 1200, "pending": 3, "exhausted": 0, "skipped": 45},
            "database": {"backend": "postgresql", "size_bytes": 734003200},
        }
        out = expected_v10("GET", "/api/status", status)
        self.assertEqual(out["backup"]["last_run"], "2026-09-28T03:00:12Z")
        self.assertEqual(out["stats_calculated_at"], "2026-09-28T00:00:05Z")
        self.assertEqual(out["listeners"][0]["active_since"], "2026-09-27T18:04:40Z")
        self.assertEqual(out["listeners"][0]["last_update_at"], "2026-09-28T09:41:12.503118Z")
        self.assertEqual(out["media"], status["media"])
        self.assertEqual(out["database"], status["database"])

    def test_changes_next_before_follows_the_rows(self):
        body = {
            "changes": [{"kind": "deleted", "date": "2026-01-02T03:04:05", "cursor": "<cursor-0>"}],
            "next_cursor": "<last>",
            "next_before": "2026-01-02T03:04:05",
        }
        out = expected_v10("GET", "/api/changes", body)
        self.assertEqual(out["next_before"], out["changes"][0]["date"])
        self.assertEqual(out["next_cursor"], "<last>")


class FrameTests(unittest.TestCase):
    def test_new_message_frame_uses_the_message_fields(self):
        frame = {
            "type": "new_message",
            "chat_ref": "sample-room",
            "message": {
                "id": 1,
                "date": "2026-01-02T03:04:05+00:00",
                "edit_hide": None,
                "is_outgoing": 0,
                "text_may_be_truncated": False,
                "media": {"id": "1_photo", "downloaded": True, "no_download": True},
            },
        }
        out = expected_v10_frame(frame)
        self.assertEqual(out["message"]["date"], "2026-01-02T03:04:05Z")
        self.assertIs(out["message"]["is_outgoing"], False)
        self.assertEqual(expected_v10("WS", "/ws/updates", frame), out)

    def test_edit_delete_and_pin_frames(self):
        edit = {
            "type": "edit",
            "chat_ref": "r",
            "message_id": 1,
            "new_text": "a",
            "edit_date": "2026-01-02T03:04:05+00:00",
            "edit_hide": 1,
        }
        self.assertEqual(expected_v10_frame(edit) | {}, edit | {"edit_date": "2026-01-02T03:04:05Z", "edit_hide": True})
        delete = {
            "type": "delete",
            "chat_ref": "r",
            "message_id": 1,
            "deletion_mode": "soft",
            "deleted_at": "2026-01-02T03:04:05",
        }
        self.assertEqual(expected_v10_frame(delete)["deleted_at"], "2026-01-02T03:04:05Z")
        pin = {"type": "pin", "chat_ref": "r", "message_ids": [1], "pinned": 1}
        self.assertIs(expected_v10_frame(pin)["pinned"], True)

    def test_harness_realtime_frames_are_unchanged(self):
        # The frames the realtime scenario pushes carry no timestamp and only true booleans.
        frames = [
            {"type": "new_message", "chat_ref": "sample-room", "message": {"id": 1, "text": "sample"}},
            {
                "type": "edit",
                "chat_ref": "sample-room",
                "message_id": 1,
                "new_text": "after",
                "edit_date": None,
                "edit_hide": None,
            },
            {"type": "pin", "chat_ref": "sample-room", "message_ids": [1], "pinned": True},
            {"type": "reaction", "chat_ref": "sample-room", "message_id": 1, "reactions": []},
            {"type": "transcript", "chat_ref": "sample-room", "message_id": 1, "transcript_id": None, "status": "done"},
            {"type": "delete", "chat_ref": "sample-room", "message_id": 1, "deletion_mode": "hard", "deleted_at": None},
            {"type": "pong"},
            {"type": "subscribe_denied", "chat_ref": "missing", "reason": "subscription_limit"},
        ]
        for frame in frames:
            with self.subTest(kind=frame["type"]):
                self.assertEqual(expected_v10_frame(frame), frame)


class ManifestTests(unittest.TestCase):
    def test_every_field_has_one_known_kind_and_no_duplicates(self):
        rows = manifest()
        self.assertEqual(len(rows), len(set(rows)))
        self.assertTrue({kind for *_, kind in rows} <= {UTC_TIME, LOCAL_TIME, BOOLEAN, ID_STRING})
        names = [(method, route, field) for method, route, field, _ in rows]
        self.assertEqual(len(names), len(set(names)), "a field is listed with two kinds")
        self.assertTrue(set(FRAMES) <= {"new_message", "edit", "delete", "pin", "reaction", "transcript"})

    def test_document_lists_exactly_the_manifest(self):
        if not DOC.exists():
            self.skipTest("docs/rust-rewrite/API-10.md is not in this checkout")
        table = re.compile(
            r"^\| `(GET|POST|PUT|DELETE|WS)` \| `([^`]+)` \| `([^`]+)` \| (utc-time|local-time|boolean|id-string) \|"
        )
        documented = {m.groups() for line in DOC.read_text().splitlines() if (m := table.match(line))}
        self.assertEqual(documented, set(manifest()))

    def test_every_route_exists_in_the_reference_viewer(self):
        if not VIEWER.exists():
            self.skipTest("the Python reference is not in this checkout")
        declared = set(re.findall(r'@app\.(get|post|put|delete)\("([^"]+)"', VIEWER.read_text()))
        declared = {(method.upper(), path) for method, path in declared}
        self.assertEqual(set(ROUTES) - declared, set())


class WireResponse(unittest.TestCase):
    def test_length_changes_only_by_the_encoded_difference(self):
        from .v10_shapes import expected_response

        before = {
            "status": 200,
            "headers": {"content-length": ["141"], "other": ["kept"]},
            "body": [{"date": "2026-03-01T01:02:03", "is_outgoing": 1, "edit_hide": 0, "id": 1}],
        }
        after = expected_response("GET", "/api/chats/sample/messages?limit=2", before)
        self.assertEqual(after["headers"], {"content-length": ["145"], "other": ["kept"]})
        self.assertEqual(before["headers"]["content-length"], ["141"])
        self.assertIs(after["body"][0]["is_outgoing"], True)
        self.assertEqual(after["body"][0]["edit_hide"], 0)
        self.assertIs(type(after["body"][0]["edit_hide"]), int)
        self.assertIs(type(after["body"][0]["id"]), int)
        self.assertEqual(expected_response("GET", "/other", before), before)


class OpenApiFolderContract(unittest.TestCase):
    """GET and HEAD /openapi.json expect the 9.x document plus only the generator's v10 folder contract."""

    def test_only_the_folder_contract_is_added_and_both_lengths_follow(self):
        from . import v10_shapes

        body = {
            "paths": {
                "/api/chats": {"get": {"parameters": [{"name": "folder_id"}, {"name": "viewer_auth"}]}},
                "/api/folders": {"get": {"responses": {"200": {"content": {"application/json": {"schema": {}}}}}}},
                "/api/other": {"get": {"description": "kept"}},
            }
        }
        size = v10_shapes._json_size(body)
        get = v10_shapes.expected_response(
            "GET", "/openapi.json", {"status": 200, "headers": {"content-length": [str(size)]}, "body": body}
        )
        paths = get["body"]["paths"]
        names = [p["name"] for p in paths["/api/chats"]["get"]["parameters"]]
        self.assertEqual(names, ["folder_id", "folder_account_id", "folder", "viewer_auth"])
        folders = paths["/api/folders"]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
        self.assertIn("ref", folders["properties"]["folders"]["items"]["required"])
        self.assertEqual(paths["/api/other"], body["paths"]["/api/other"])
        self.assertEqual(get["headers"]["content-length"], [str(v10_shapes._json_size(get["body"]))])
        self.assertEqual(
            body["paths"]["/api/chats"]["get"]["parameters"], [{"name": "folder_id"}, {"name": "viewer_auth"}]
        )
        head = v10_shapes.expected_response(
            "HEAD", "/openapi.json", {"status": 200, "headers": {"content-length": ["9"]}}
        )
        added = v10_shapes._json_size(get["body"]) - size
        self.assertEqual(head["headers"]["content-length"], [str(9 + v10_shapes._OPENAPI_BODY_DELTA + added)])


if __name__ == "__main__":
    unittest.main()
