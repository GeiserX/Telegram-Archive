# SPDX-License-Identifier: GPL-3.0-or-later
"""Prove the viewer-answer checks can fail: planted ref, value, fixture, byte and source drift."""

import copy
import hashlib
import json
import os
import sqlite3
import stat
from contextlib import closing
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from urllib.parse import urlencode

import httpx
import pytest

from rust.parity.upgrade import answers

REF_A = "A" * 21 + "a"
REF_B = "b" * 22
REF_C = "C-_" * 7 + "c"


@dataclass(frozen=True)
class Window:
    start: datetime
    end: datetime

    def contains(self, value):
        return self.start <= value <= self.end


@dataclass(frozen=True)
class Target:
    backend: str
    root: Path
    dbname: str | None = None
    cluster: object = None

    @property
    def backups(self):
        return self.root / "backups"

    @property
    def sqlite_file(self):
        return self.backups / "telegram_backup.db"


def ok(body, status=200):
    return {"status": status, "body": body, "headers": {"content-type": ["application/json"]}}


def blob(data, status=200):
    body = {"sha256": hashlib.sha256(data).hexdigest(), "size": len(data)}
    return {"status": status, "body": body, "headers": {"content-type": ["text/plain"]}}


def seed_answers(ref=REF_A, *, native=False):
    """What a correct viewer answers on an upgraded seed.py archive."""
    chat = answers.chat_url(ref)
    row = {"id": 7, "account_id": 1, "ref": ref, "type": "private", "title": "Sample"}
    media = {"id": "1_document", "url": answers.media_url(ref, "1_document"), "type": "document"}
    messages = [
        {"id": 2, "text": "Sample orchard 2", "media": None, "created_at": "2024-01-02T12:00:00"},
        {"id": 1, "text": "Sample orchard 1", "media": media, "created_at": "2024-01-02T12:00:00"},
    ]
    if native:
        for message in messages:
            message["created_at"] += "Z"
    hits = [{"id": mid, "chat": {"ref": ref}} for mid in (2, 1)]
    data = b"sample archive\n"
    return {
        answers.LOGIN: ok({"success": True}),
        answers.DISCOVERY: ok(
            {
                "chats": [row, {"id": -42, "account_id": 1, "ref": "g" * 22}],
                "total": 2,
                "limit": 1000,
                "offset": 0,
                "has_more": False,
            }
        ),
        answers.chat_url("g" * 22) + "/messages?limit=500": ok(
            [{"id": 1, "text": "Mañana 雨", "media": None, "reactions": [{"emoji": "🎉", "count": 3}]}]
        ),
        "/api/accounts": ok([{"id": 1, "created_at": "2026-12-12 10:00:01"}]),
        chat: ok(row),
        chat + "/messages?limit=500": ok(messages),
        chat + "/messages?" + urlencode({"search": "orchard", "limit": 500}): ok(messages),
        chat + "/messages/search-count?" + urlencode({"q": "orchard"}): ok({"count": 2}),
        "/api/search/messages?" + urlencode({"q": "orchard", "limit": 100}): ok({"indexed": True, "results": hits}),
        "/api/search/messages?" + urlencode({"q": answers.MISS}): ok({"indexed": True, "results": []}),
        answers.media_url(ref, "1_document"): blob(data),
        answers.media_url(ref, "1_document") + "?download=1": blob(data),
        answers.media_url(ref, "2_document"): ok({"detail": "File not found"}, 404),
    }


def checks(found):
    return {item["check"] for item in found}


# ---------------------------------------------------------------------------
# Refs and normalization
# ---------------------------------------------------------------------------


def test_refs_bind_to_account_and_chat_and_reject_bad_values():
    refs, errors = answers.bind([(REF_A, (1, 7)), (REF_B, (2, 7))])
    assert refs == {REF_A: "<ref:1:7>", REF_B: "<ref:2:7>"} and errors == []
    assert answers.bind([("short", (1, 7))])[1] == ["malformed ref for chat (1, 7)"]
    assert answers.bind([(None, (1, 7))])[1]
    assert answers.bind([(REF_A, (1, 7)), (REF_A, (1, 8))])[1]
    assert answers.bind([(REF_A, (1, 7)), (REF_B, (1, 7))])[1]
    assert answers.chats_of(ok({"chats": [{"ref": REF_A, "account_id": 1, "id": 7}]})) == [(REF_A, (1, 7))]
    assert answers.chats_of(ok({"detail": "x"}, 500)) == []
    assert answers.chats_of(None) == []


def test_normalize_binds_only_known_refs_and_masks_only_migration_time():
    window = Window(datetime(2026, 12, 12, 10), datetime(2026, 12, 12, 10, 0, 3))
    value = {
        "ref": REF_A,
        "url": f"/media/{REF_A}/1_document",
        "unknown": REF_B,
        "longer": REF_A + "x",
        "list": [REF_A, 5, None, True],
        "inside": "2026-12-12 10:00:01",
        "iso": "2026-12-12T10:00:02.5+00:00",
        "zulu": "2026-12-12T10:00:02Z",
        "outside": "2026-12-12 10:00:09",
        "fixture": "2024-01-02T12:00:00",
        "prose": "at 2026-12-12 10:00:01 it ran",
    }
    got = answers.normalize(value, {REF_A: "<ref:1:7>"}, (window,))
    assert got["ref"] == "<ref:1:7>" and got["url"] == "/media/<ref:1:7>/1_document"
    assert got["unknown"] == REF_B and got["longer"] == REF_A + "x"
    assert got["list"] == ["<ref:1:7>", 5, None, True]
    assert got["inside"] == "<migration-time 9999-99-99 99:99:99>"
    assert got["iso"] == "<migration-time 9999-99-99T99:99:99.9+99:99>"
    assert got["zulu"].startswith("<migration-time")
    for key in ("outside", "fixture", "prose"):
        assert got[key] == value[key]
    # Same instant, another storage shape: still different after masking.
    assert answers.normalize("2026-12-12T10:00:01", {}, (window,)) != got["inside"]
    assert answers.normalize(value["inside"], {}, ()) == value["inside"]


# ---------------------------------------------------------------------------
# Expected fixture outcomes: positive control and planted failures
# ---------------------------------------------------------------------------


def test_correct_seed_answers_pass():
    assert answers.verify(answers.SEED, seed_answers()) == []


def test_correct_builtin_answers_pass():
    ref = REF_C
    chat = answers.chat_url(ref)
    key = f"{answers.BIG_ID}_document"
    rows = [
        {"id": 1001, "account_id": 1, "ref": ref},
        {"id": -2002, "account_id": 1, "ref": REF_B},
    ]
    messages = [
        {"id": 1, "text": "orchard plain"},
        {"id": 3, "text": "deleted later"},
        {"id": answers.BIG_ID, "text": "big identifier", "media": {"id": key}},
    ]
    data = b"synthetic photo one\n"
    found = {
        answers.LOGIN: ok({}),
        answers.DISCOVERY: ok({"chats": rows, "total": 2, "has_more": False}),
        chat: ok(rows[0]),
        chat + "/messages?limit=500": ok(messages),
        chat + "/messages?" + urlencode({"search": "orchard", "limit": 500}): ok(messages[:1]),
        chat + "/messages/search-count?" + urlencode({"q": "orchard"}): ok({"count": 1}),
        "/api/search/messages?" + urlencode({"q": "orchard", "limit": 100}): ok(
            {"indexed": True, "results": [{"id": 1, "chat": {"ref": ref}}]}
        ),
        "/api/search/messages?" + urlencode({"q": answers.MISS}): ok({"indexed": True, "results": []}),
        answers.media_url(ref, key): blob(data),
        answers.media_url(ref, key) + "?download=1": blob(data),
        answers.media_url(ref, "3_photo"): ok({}, 404),
    }
    assert answers.verify(answers.BUILTIN, found) == []


def plant(change):
    found = seed_answers()
    chat = answers.chat_url(REF_A)
    listing = chat + "/messages?limit=500"
    search = "/api/search/messages?" + urlencode({"q": "orchard", "limit": 100})
    match change:
        case "no-chats":
            found[answers.DISCOVERY] = ok({"chats": [], "total": 0, "has_more": False})
        case "bad-ref":
            found[answers.DISCOVERY]["body"]["chats"][0]["ref"] = "sample-room"
        case "extra-chat":
            found[answers.DISCOVERY]["body"]["chats"].append({"id": 8, "account_id": 1, "ref": REF_B})
            found[answers.DISCOVERY]["body"]["total"] = 3
        case "group-media":
            found[answers.chat_url("g" * 22) + "/messages?limit=500"]["body"][0]["media"] = {"id": "1_document"}
        case "group-count":
            found[answers.chat_url("g" * 22) + "/messages?limit=500"]["body"][0]["reactions"][0]["count"] = 1
        case "private-count":
            found[listing]["body"][1]["reactions"] = [{"emoji": "🎉", "count": 3}]
        case "chat-moved":
            found[answers.DISCOVERY]["body"]["chats"][0]["account_id"] = 2
        case "message-missing":
            found[listing]["body"].pop()
        case "message-text":
            found[listing]["body"][0]["text"] = "Sample orchard"
        case "message-extra":
            found[listing]["body"].append({"id": 3, "text": "x"})
        case "media-detached":
            found[listing]["body"][1]["media"] = None
        case "empty-messages":
            found[listing] = ok([])
        case "chat-search":
            found[chat + "/messages?" + urlencode({"search": "orchard", "limit": 500})] = ok([])
        case "count":
            found[chat + "/messages/search-count?" + urlencode({"q": "orchard"})] = ok({"count": 0})
        case "not-indexed":
            found[search]["body"]["indexed"] = False
        case "search-short":
            found[search]["body"]["results"].pop()
        case "search-other-chat":
            found[search]["body"]["results"][0]["chat"]["ref"] = REF_B
        case "miss-hits":
            found["/api/search/messages?" + urlencode({"q": answers.MISS})]["body"]["results"] = [{"id": 1}]
        case "byte-flip":
            found[answers.media_url(REF_A, "1_document")] = blob(b"sample archivE\n")
        case "download-missing":
            found[answers.media_url(REF_A, "1_document") + "?download=1"] = ok({"detail": "x"}, 404)
        case "absent-served":
            found[answers.media_url(REF_A, "2_document")] = blob(b"")
        case "login":
            found[answers.LOGIN]["status"] = 401
        case "nothing":
            found = {}
    return found


@pytest.mark.parametrize(
    ("change", "check"),
    [
        ("no-chats", "chat-list"),
        ("bad-ref", "chat-ref"),
        ("extra-chat", "chat-count"),
        ("group-media", "group-media"),
        ("group-count", "group-reactions"),
        ("private-count", "private-reactions"),
        ("chat-moved", "fixture-chat"),
        ("message-missing", "message"),
        ("message-text", "message-text"),
        ("message-extra", "message-set"),
        ("media-detached", "message-media"),
        ("empty-messages", "message"),
        ("chat-search", "chat-search"),
        ("count", "chat-search-count"),
        ("not-indexed", "search"),
        ("search-short", "search"),
        ("search-other-chat", "search"),
        ("miss-hits", "search-miss"),
        ("byte-flip", "attachment"),
        ("download-missing", "attachment"),
        ("absent-served", "attachment-absent"),
        ("login", "login"),
        ("nothing", "chat-list"),
    ],
)
def test_planted_fixture_drift_is_reported(change, check):
    assert check in checks(answers.verify(answers.SEED, plant(change)))


def test_problems_never_carry_message_text():
    found = answers.verify(answers.SEED, plant("message-text"))
    assert "orchard" not in json.dumps(found)


# ---------------------------------------------------------------------------
# Python copy against Rust copy
# ---------------------------------------------------------------------------


def sets_for(python, rust, viewer="python"):
    plan = [url for url in python if url != answers.LOGIN]
    rust_plan = [url for url in rust if url != answers.LOGIN]
    return {("python", viewer): (plan, python), ("rust", viewer): (rust_plan, rust)}


def test_copies_with_different_refs_agree():
    python, rust = seed_answers(REF_A), seed_answers(REF_B)
    assert answers.across("python", sets_for(python, rust), {}) == []


def test_ref_bound_to_another_chat_is_reported():
    python, rust = seed_answers(REF_A), seed_answers(REF_B)
    rust[answers.DISCOVERY]["body"]["chats"][0]["id"] = 8
    found = answers.across("python", sets_for(python, rust), {})
    assert any(item["url"] == answers.DISCOVERY for item in found)
    assert any(item["detail"] == "different questions" for item in found)


@pytest.mark.parametrize(
    "mutate",
    [
        lambda a: a[answers.media_url(REF_B, "1_document")].update(blob(b"other")),
        lambda a: a[answers.chat_url(REF_B) + "/messages?limit=500"]["body"][0].update(id="2"),
        lambda a: a[answers.chat_url(REF_B) + "/messages?limit=500"]["body"][0].update(
            created_at="2024-01-02 12:00:00"
        ),
        lambda a: a[answers.DISCOVERY]["headers"].update({"x-extra": ["1"]}),
    ],
)
def test_planted_value_difference_between_copies_is_reported(mutate):
    python, rust = seed_answers(REF_A), seed_answers(REF_B)
    mutate(rust)
    assert answers.across("python", sets_for(python, rust), {})


def test_migration_time_is_masked_only_inside_its_own_copy_window():
    python, rust = seed_answers(REF_A), seed_answers(REF_B)
    rust["/api/accounts"]["body"][0]["created_at"] = "2026-12-12 11:00:01"
    windows = {
        "python": (Window(datetime(2026, 12, 12, 10), datetime(2026, 12, 12, 10, 0, 2)),),
        "rust": (Window(datetime(2026, 12, 12, 11), datetime(2026, 12, 12, 11, 0, 2)),),
    }
    assert answers.across("python", sets_for(python, rust), windows) == []
    swapped = {"python": windows["rust"], "rust": windows["python"]}
    assert answers.across("python", sets_for(python, rust), swapped)


# ---------------------------------------------------------------------------
# Wire capture
# ---------------------------------------------------------------------------


def capture(response, url="/api/health"):
    from unittest.mock import patch

    with patch.object(httpx.Client, "request", return_value=response):
        peer = answers.Peer("http://127.0.0.1", b"sample")
        try:
            return answers.fetch(peer, url)
        finally:
            peer.close()


def test_fetch_keeps_json_and_hashes_bytes_without_status_expectation():
    got = capture(httpx.Response(404, json={"detail": "File not found"}))
    assert got["status"] == 404 and got["body"] == {"detail": "File not found"}
    got = capture(httpx.Response(200, content=b"sample archive\n", headers={"content-type": "text/plain"}))
    assert got["body"] == {"sha256": hashlib.sha256(b"sample archive\n").hexdigest(), "size": 15}
    assert "date" not in got["headers"]
    broken = capture(httpx.Response(200, content=b"{", headers={"content-type": "application/json"}))
    assert broken["body"]["size"] == 1


def test_media_urls_cover_listing_messages_fixture_and_absent_key():
    found = seed_answers()
    chat = answers.chat_url(REF_A)
    found[chat + "/media?limit=200"] = ok({"items": [{"id": "1_document", "media_url": "/media/x/1_document?v=1"}]})
    urls, dropped = answers.media_urls(found, [(REF_A, (1, 7))], answers.SEED)
    assert dropped == 0
    assert answers.media_url(REF_A, "1_document") in urls
    assert answers.media_url(REF_A, "1_document") + "?download=1" in urls
    assert answers.media_url(REF_A, "2_document") in urls
    assert "/media/x/1_document?v=1" in urls
    many = {chat + "/media?limit=200": ok({"items": [{"id": f"{i}_photo"} for i in range(answers.MEDIA_CAP + 5)]})}
    urls, dropped = answers.media_urls(many, [(REF_A, (1, 7))], None)
    assert len(urls) == answers.MEDIA_CAP and dropped == 5


# ---------------------------------------------------------------------------
# Clones and the source fingerprint
# ---------------------------------------------------------------------------


def archive(tmp_path):
    target = Target("sqlite", tmp_path / "copy")
    (target.backups / "media/7").mkdir(parents=True)
    (target.backups / "media/7/orchard.txt").write_bytes(b"sample archive\n")
    (target.backups / "media/link.txt").symlink_to("7/orchard.txt")
    (target.backups / "media/gone.txt").symlink_to("missing/none.txt")
    with closing(sqlite3.connect(target.sqlite_file)) as db:
        db.execute("CREATE TABLE t (x)")
        db.execute("INSERT INTO t VALUES (1)")
        db.commit()
    return target


def test_clone_keeps_links_and_never_touches_the_copy(tmp_path):
    target = archive(tmp_path)
    before = answers.fingerprint(target)
    settings = answers.clone(target, tmp_path / "clone", None)
    database = Path(settings["DATABASE_PATH"])
    assert database == tmp_path / "clone/telegram_backup.db"
    assert os.readlink(tmp_path / "clone/media/gone.txt") == "missing/none.txt"
    assert answers.tree(tmp_path / "clone") == before["files"]
    with closing(sqlite3.connect(database)) as db:
        db.execute("INSERT INTO t VALUES (2)")
        db.commit()
    (tmp_path / "clone/media/7/orchard.txt").write_bytes(b"changed")
    assert answers.fingerprint(target) == before


@pytest.mark.parametrize(
    "change",
    [
        lambda t: t.sqlite_file.write_bytes(t.sqlite_file.read_bytes() + b"\0"),
        lambda t: (t.backups / "media/7/orchard.txt").write_bytes(b"sample archivE\n"),
        lambda t: (t.backups / "telegram_backup.db-wal").write_bytes(b"x"),
        lambda t: (t.backups / "media/link.txt").unlink() or (t.backups / "media/link.txt").symlink_to("x"),
        lambda t: (p := t.backups / "media/7/orchard.txt").chmod(
            0o640 if stat.S_IMODE(p.stat().st_mode) == 0o600 else 0o600
        ),
    ],
)
def test_fingerprint_sees_every_write_to_the_copy(tmp_path, change):
    target = archive(tmp_path)
    before = answers.fingerprint(target)
    change(target)
    assert answers.fingerprint(target) != before


def test_database_names_are_safe_and_distinct():
    names = {
        answers.database_name("upgrade_cmp", stage, side, viewer)
        for stage in ("migrated", "reopened")
        for side in answers.SIDES
        for viewer in answers.VIEWERS
    }
    assert len(names) == 8
    with pytest.raises(ValueError):
        answers.database_name("x" * 60, "migrated", "python", "native")


# ---------------------------------------------------------------------------
# One stage end to end, with stand-in viewers
# ---------------------------------------------------------------------------


class Stub(answers.Viewers):
    """Serve canned answers instead of starting processes; optionally plant one change."""

    def __init__(self, plant=None):
        super().__init__(Path("/nonexistent/viewer"), Path("/nonexistent/repo"))
        self.plant = plant
        self.calls = []

    def collect(self, stage, side, viewer, target, home, plan, fixture, secret):
        self.calls.append((side, viewer, plan is None))
        ref = REF_A if side == "python" else REF_B
        found = seed_answers(ref, native=viewer == "native")
        if self.plant:
            found = self.plant(side, viewer, target, copy.deepcopy(found)) or found
        return (plan or [url for url in found if url != answers.LOGIN]), found, 0


def stage(tmp_path, stub):
    copies = {side: archive(tmp_path / side) for side in answers.SIDES}
    return stub.check("migrated", copies, {}, tmp_path / "viewer", "seed")


def kinds(found):
    return {item["kind"] for item in found}


def test_viewers_compare_only_the_verified_baseline_clocks(tmp_path):
    key = ("1", "7", "2", "x")
    stamps = {"python": "2026-12-12T10:00:01.123456", "rust": "2026-12-12T11:00:01"}

    def plant(side, viewer, target, found):
        ref = REF_A if side == "python" else REF_B
        answer = found[answers.chat_url(ref) + "/messages?limit=500"]
        message = answer["body"][0]
        observed = stamps[side] + ("Z" if viewer == "native" else "")
        message["reaction_history"] = [{"source": "baseline", "emoji": "x", "count": 1, "observed_at": observed}]
        answer["headers"]["content-length"] = [str(answers.json_size(answer["body"]) + extra.get(side, 0))]
        return found

    extra = {}
    stub = Stub(plant)
    stub.baselines = {side: {key: stamp} for side, stamp in stamps.items()}
    assert stage(tmp_path / "valid", stub)[0] == []
    extra["rust"] = 1
    assert "viewer-copies-differ" in kinds(stage(tmp_path / "length", stub)[0])
    extra.clear()
    stamps["rust"] = "2026-12-12T11:00:02"
    assert kinds(stage(tmp_path / "changed", stub)[0]) == {"viewer-copies-differ"}


def test_copied_history_dates_inside_both_windows_still_differ():
    windows = {
        "python": (Window(datetime(2026, 12, 12, 10), datetime(2026, 12, 12, 10, 0, 2)),),
        "rust": (Window(datetime(2026, 12, 12, 11), datetime(2026, 12, 12, 11, 0, 2)),),
    }
    left = {"reaction_history": [{"source": "baseline", "observed_at": "2026-12-12T10:00:01"}]}
    right = {"reaction_history": [{"source": "baseline", "observed_at": "2026-12-12T11:00:01"}]}
    assert answers.first_diff(*answers.align_stamps(left, right, windows))


def test_clean_stage_passes_and_counts_its_answers(tmp_path):
    stub = Stub()
    findings, notes = stage(tmp_path, stub)
    assert findings == []
    assert stub.calls == [
        ("python", "python", True),
        ("python", "native", False),
        ("rust", "python", True),
        ("rust", "native", False),
    ]
    counted = next(note for note in notes if note["note"] == "viewer-answers")
    assert counted["fixture"] == "seed" and set(counted["answers"]) == {
        "python/python",
        "python/native",
        "rust/python",
        "rust/native",
    }
    assert min(counted["answers"].values()) >= 10


def native_only(side, viewer, target, found):
    if viewer == "native":
        found[answers.chat_url(REF_A if side == "python" else REF_B)]["body"]["title"] = "Other"
        return found
    return None


def test_native_difference_on_one_copy_is_reported(tmp_path):
    findings, _ = stage(tmp_path, Stub(native_only))
    differs = [item for item in findings if item["kind"] == "viewer-differs"]
    assert {item["side"] for item in differs} == {"python", "rust"}
    assert all(REF_A not in item["url"] and REF_B not in item["url"] for item in differs)


def test_rust_copy_difference_is_reported_for_both_viewers(tmp_path):
    def rust_copy(side, viewer, target, found):
        if side == "rust":
            found[answers.chat_url(REF_B) + "/messages?limit=500"]["body"][0]["text"] = "Sample orchard 9"
            return found
        return None

    findings, _ = stage(tmp_path, Stub(rust_copy))
    assert {item["viewer"] for item in findings if item["kind"] == "viewer-copies-differ"} == {"python", "native"}
    assert "viewer-expectation" in kinds(findings)


def test_write_to_the_copy_is_reported(tmp_path):
    def writer(side, viewer, target, found):
        if side == "rust" and viewer == "native":
            (target.backups / "media/7/orchard.txt").write_bytes(b"touched")
        return None

    findings, _ = stage(tmp_path, Stub(writer))
    assert [item["side"] for item in findings if item["kind"] == "viewer-wrote-source"] == ["rust"]


def test_failed_reference_is_a_finding_not_a_pass(tmp_path):
    def broken(side, viewer, target, found):
        if viewer == "python":
            raise RuntimeError("viewer exited during startup (1)")
        return None

    findings, notes = stage(tmp_path, Stub(broken))
    assert {"viewer-failed", "viewer-skipped"} <= kinds(findings)
    assert next(note for note in notes if note["note"] == "viewer-answers")["answers"] == {}


def test_failed_viewer_finding_omits_the_error_text(tmp_path):
    canary = "canary-failed-viewer-message-do-not-leak"

    def broken(side, viewer, target, found):
        if viewer == "python":
            raise RuntimeError(canary)
        return None

    findings, _ = stage(tmp_path, Stub(broken))
    failed = [item for item in findings if item["kind"] == "viewer-failed"]
    assert failed and all(item["detail"] == "RuntimeError" for item in failed)
    assert canary not in json.dumps(findings)


def test_answers_without_fixture_rows_fail(tmp_path):
    def empty(side, viewer, target, found):
        return {
            answers.LOGIN: found[answers.LOGIN],
            answers.DISCOVERY: ok({"chats": [], "total": 0, "has_more": False}),
        }

    findings, _ = stage(tmp_path, Stub(empty))
    assert "viewer-expectation" in kinds(findings)


def test_window_type_matches_compare():
    compare = pytest.importorskip("rust.parity.upgrade.compare")
    window = compare.Window(datetime(2026, 12, 12, 10, 0, 0, 500000), datetime(2026, 12, 12, 10, 0, 3))
    for text, inside in [
        ("2026-12-12 10:00:00", True),
        ("2026-12-12T10:00:04", True),
        ("2026-12-12 10:00:05", False),
        ("2026-12-12 09:59:59", False),
    ]:
        assert answers.migration_time(text, (window,)) is inside


def test_same_second_seed_and_timestamp_shaped_message_text():
    python, rust = seed_answers(REF_A), seed_answers(REF_B)
    windows = {
        "python": (Window(datetime(2026, 12, 12, 10), datetime(2026, 12, 12, 10, 0, 2)),),
        "rust": (Window(datetime(2026, 12, 12, 11), datetime(2026, 12, 12, 11, 0, 2)),),
    }
    assert answers.across("python", sets_for(python, rust), windows) == []
    left, right = "2026-12-12 10:00:01", "2026-12-12 11:00:01"
    assert answers.align_stamps(left, right, windows, "text") == (left, right)


def test_old_timestamp_from_native_viewer_fails(tmp_path):
    def unchanged(side, viewer, target, found):
        if viewer == "native":
            return seed_answers(REF_A if side == "python" else REF_B)
        return found

    findings, _ = stage(tmp_path, Stub(unchanged))
    assert {item["side"] for item in findings if item["kind"] == "viewer-differs"} == {"python", "rust"}


def test_a_viewer_that_never_gets_ready_is_stopped(tmp_path, monkeypatch):
    def never_ready(child, port):
        raise RuntimeError("viewer did not bind")

    monkeypatch.setattr(answers.driver, "ready", never_ready)
    started = []
    real = answers.subprocess.Popen

    def popen(*args, **kwargs):
        started.append(real(*args, **kwargs))
        return started[-1]

    monkeypatch.setattr(answers.subprocess, "Popen", popen)
    with pytest.raises(RuntimeError, match="did not bind"), answers.ExitStack() as stack:
        answers.launch(stack, ["sleep", "60"], tmp_path, tmp_path, tmp_path, {}, ("pw", b"k"))
    assert started and started[0].poll() is not None, "the viewer outlived its comparison"


def test_a_viewer_that_dies_after_it_is_ready_fails_the_comparison(tmp_path, monkeypatch):
    monkeypatch.setattr(answers.driver, "ready", lambda child, port: child.wait(timeout=30))
    with pytest.raises(RuntimeError, match="exited before teardown \\(3\\)"), answers.ExitStack() as stack:
        answers.launch(stack, ["sh", "-c", "exit 3"], tmp_path, tmp_path, tmp_path, {}, ("pw", b"k"))


def test_viewer_diff_findings_omit_response_values(tmp_path):
    canary_native = "canary-native-message-do-not-leak"
    canary_rust = "canary-rust-copy-do-not-leak"

    def plant(side, viewer, target, found):
        ref = REF_A if side == "python" else REF_B
        url = answers.chat_url(ref) + "/messages?limit=500"
        if viewer == "native" and side == "python":
            found[url]["body"][0]["text"] = canary_native
            return found
        if side == "rust":
            found[url]["body"][0]["text"] = canary_rust
            return found
        return None

    findings, _ = stage(tmp_path, Stub(plant))
    differs = [item for item in findings if item["kind"] == "viewer-differs"]
    copies = [item for item in findings if item["kind"] == "viewer-copies-differ"]
    assert differs and copies
    assert any("$.body[0].text" in item["detail"] and "different str values" in item["detail"] for item in differs)
    assert any("$.body[0].text" in item["detail"] and "different str values" in item["detail"] for item in copies)
    serialized = json.dumps(findings)
    assert canary_native not in serialized
    assert canary_rust not in serialized


def folders_answer(viewer, account, key="account_id"):
    """/api/folders as 9.14.2 (no account) and as v10 (each folder names its account)."""
    row = {"id": 3, "title": "Synthetic folder", "emoticon": None, "sort_order": 1, "chat_count": 2}
    if viewer == "native":
        row[key] = account
    body = {"folders": [row]}
    answer = ok(body)
    answer["headers"]["content-length"] = [
        str(len(json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode()))
    ]
    return answer


@pytest.mark.parametrize(
    ("key", "account", "differs"),
    [
        ("account_id", 1, False),  # F047: v10 names the folder's account, one /api/accounts lists
        ("account_id", 2, True),  # an account the answer set does not list
        ("account_id", True, True),  # a boolean is not an account id
        ("ref", REF_C, False),  # #882: an opaque, account-qualified folder ref
        ("ref", "short", True),  # not a ref
        ("label", "x", True),  # a key v10 does not add
    ],
)
def test_v10_folder_account_is_expected_only_for_a_listed_account(tmp_path, key, account, differs):
    def plant(side, viewer, target, found):
        found["/api/accounts"] = ok({"accounts": [{"id": 1, "label": "account 1"}]})
        found["/api/folders"] = folders_answer(viewer, account, key)
        return found

    findings, _ = stage(tmp_path, Stub(plant))
    urls = {item["url"] for item in findings if item["kind"] == "viewer-differs"}
    assert urls == ({"/api/folders"} if differs else set()), findings
    assert kinds(findings) <= {"viewer-differs"}


@pytest.mark.parametrize(
    ("account", "differs"),
    [
        (1, False),  # #996: v10 names the hit's account, one /api/accounts lists
        (2, True),  # an account the answer set does not list
        (True, True),  # a boolean is not an account id
        ("1", True),  # an account id is a number
    ],
)
def test_v10_search_hit_account_is_expected_only_for_a_listed_account(account, differs):
    url = "/api/search/messages?" + urlencode({"q": "error", "limit": 100})
    chat = {"ref": REF_C, "title": "Team chat", "type": "group", "avatar_url": None}
    hit = {"id": 1001, "date": "2026-01-02T03:04:05Z", "text": "build error on step 3", "chat": chat}
    python = ok({"query": "error", "results": [hit], "has_more": False})
    native = ok({"query": "error", "results": [copy.deepcopy(hit)], "has_more": False})
    native["body"]["results"][0]["chat"]["account_id"] = account
    expected = answers.expect_v10_added(url, python, native, {1})
    assert (answers.first_diff(expected["body"], native["body"]) is not None) == differs
    assert "account_id" not in python["body"]["results"][0]["chat"]


def test_v10_folder_account_differing_between_copies_is_reported(tmp_path):
    def plant(side, viewer, target, found):
        found["/api/accounts"] = ok({"accounts": [{"id": 1, "label": "account 1"}]})
        found["/api/folders"] = folders_answer(viewer, 1)
        if side == "rust" and viewer == "native":
            found["/api/accounts"]["body"]["accounts"].append({"id": 2, "label": "account 2"})
            found["/api/folders"]["body"]["folders"][0]["account_id"] = 2
        return found

    findings, _ = stage(tmp_path, Stub(plant))
    assert any(
        item["kind"] == "viewer-copies-differ" and item["viewer"] == "native" and item["url"] == "/api/folders"
        for item in findings
    ), findings
