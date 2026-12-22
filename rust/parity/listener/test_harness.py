# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise production Python handlers and plant changes outside both implementations."""

import json
import sys
from datetime import datetime
from pathlib import Path

import pytest

from rust.parity.listener import __main__ as harness
from rust.parity.listener.cases import CASES, controls, encode


@pytest.mark.parametrize("case", CASES)
def test_listener_controls(tmp_path, case):
    checkpoints = list(harness.replay(case, harness.PYTHON, tmp_path.resolve() / "archive"))
    assert [name for name, _, _ in checkpoints] == [
        "seed",
        *(step.name for step in CASES[case]),
    ]
    assert not [(name, error) for name, _, error in checkpoints if error]
    step = CASES[case][0]
    _, snapshot, _ = checkpoints[1]
    report = json.loads(snapshot[-1])[1]
    # Equality between two empty results must not pass either positive control.
    table = {"reactions": "reaction_history", "edits": "messages"}.get(case, "media")
    missing = [line for line in snapshot if json.loads(line)[:2] != ["row", table]]
    with pytest.raises(AssertionError, match=table):
        controls(case, step, missing, report)
    if case == "reuse":
        with pytest.raises(AssertionError, match="requests"):
            controls(case, step, snapshot, report | {"traffic": [["download", 2, 12345, 3]]})


def test_clock_binding_is_per_cell_and_keeps_event_dates_literal():
    def record(mid, time):
        return encode(
            [
                "row",
                "messages",
                {"id": mid, "date": time, "created_at": time, "deleted_at": None},
            ]
        )

    first = datetime(2025, 1, 1)
    second = datetime(2025, 1, 2)
    third = datetime(2025, 1, 3)
    stamp = "2025-01-01 12:00:00.123456"
    snapshot = [record(3, stamp)]
    bindings = {}
    initial = harness.bind_clocks(snapshot, bindings, "burst", first, second)
    row = json.loads(initial[0])[2]
    assert row["created_at"] == {"clock": "burst"}
    assert row["date"] == stamp
    assert harness.bind_clocks(snapshot, bindings, "clear", second, third) == initial
    copied = [record(4, stamp)]
    assert harness.bind_clocks(copied, bindings, "clear", second, third) == copied
    changed = [record(3, "2025-01-01 12:00:00.123457")]
    assert harness.bind_clocks(changed, bindings, "clear", second, third) != initial


def test_external_candidate_drift_reaches_cli(tmp_path, capsys, monkeypatch):
    candidate = tmp_path / "candidate"
    candidate.write_text(f"""#!{sys.executable}
import runpy, sqlite3, sys
from pathlib import Path
sys.dont_write_bytecode = True
sys.path[:0] = {sys.path!r}
root = Path(sys.argv[1])
runpy.run_module("rust.parity.listener.reference", run_name="__main__")
with sqlite3.connect(root / "archive.sqlite") as db:
    db.execute("UPDATE messages SET raw_data = 'planted' WHERE id=2")
    path = Path(db.execute("SELECT file_path FROM media WHERE message_id=2").fetchone()[0])
    path.write_bytes(b"xyz")
    path.unlink()
    path.symlink_to("../missing")
""")
    candidate.chmod(0o700)
    # Only corrupt the final delivery, so no later event can repair the link.
    monkeypatch.setitem(CASES, "reuse", CASES["reuse"][:1])
    monkeypatch.setattr(sys, "argv", ["listener", "--case", "reuse", "--candidate", str(candidate)])
    assert harness.main() == 1
    diff = capsys.readouterr().out
    assert '+["row", "messages"' in diff and "planted" in diff
    assert '+["sha256", "backup/media/_shared/' in diff
    assert '+["symlink", "backup/media/7/' in diff and "../missing" in diff


def test_unstable_reference_prevents_candidate_launch(monkeypatch):
    calls = []

    def unstable(case, command, root, socket=None):
        calls.append(command)
        yield "seed", [encode(len(calls))], None

    monkeypatch.setattr(harness, "replay", unstable)
    with pytest.raises(AssertionError, match="unstable Python results"):
        harness.compare("reuse", ["never"])
    assert calls == [harness.PYTHON, harness.PYTHON]


def test_unchanged_observation_is_required_only_for_its_own_message_and_process():
    start, end = datetime(2025, 1, 1), datetime(2025, 1, 2)
    report = encode(["report", {}])
    expected = harness.candidate_rows("reactions", "unchanged", [report])

    def observed(value, key=harness.WATERMARK, name="unchanged"):
        row = encode(["row", "metadata", {"key": key, "value": value}])
        return harness.bind_clocks([row], {}, name, start, end) + [report]

    stamp = "1735689600000001"
    assert observed(stamp) == expected
    assert observed(stamp + ".101") == expected
    assert observed(stamp + ".000") != expected
    assert harness.candidate_rows("reactions", "unchanged", expected) == expected
    assert [report] != expected
    assert observed("1735689599999999") != expected
    assert observed("1735776000000001") != expected
    assert observed(int(stamp)) != expected
    assert observed(stamp, "reaction_observed_us:2:7:3") != expected
    assert observed(stamp, name="clear") != harness.candidate_rows("reactions", "clear", [report])


def test_postgres_observation_clocks_stay_bound_to_their_first_delivery():
    start, end = datetime(2025, 1, 1), datetime(2025, 1, 2)
    stamp = {"timestamp": "2025-01-01T03:00:00.000000"}
    row = {
        "id": 3,
        "account_id": 1,
        "chat_id": 7,
        "date": stamp,
        "created_at": stamp,
        "deleted_at": None,
    }
    lines = [encode(["row", "messages", row])]
    bindings = {}
    expected = [encode(["row", "messages", {**row, "created_at": {"clock": "first"}}])]
    assert harness.bind_clocks(lines, bindings, "first", start, end) == expected
    assert harness.bind_clocks(lines, bindings, "later", end, end) == expected
    assert harness.bind_clocks(lines, {}, "later", end, end) == lines


def test_finer_receipt_must_belong_to_this_history_change():
    start, end = datetime(2025, 1, 1), datetime(2025, 1, 2)
    row = {
        "account_id": 1,
        "chat_id": 7,
        "message_id": 3,
        "id": 1,
        "observed_at": "2025-01-01 00:00:00.000001",
    }

    def compare(row, stamp):
        lines = [
            encode(["row", "reaction_history", row]),
            encode(["row", "metadata", {"key": harness.WATERMARK, "value": stamp}]),
        ]
        return harness.bind_clocks(lines, {}, "clear", start, end)

    stamp = "1735689600000001.900"
    assert len(compare(row, stamp)) == 1
    assert len(compare(row | {"message_id": 4}, stamp)) == 2
    assert len(compare(row, "1735689600000002.900")) == 2
    assert len(compare(row, "1735689600000001")) == 2


def test_only_a_well_formed_limiter_row_of_the_case_is_dropped():
    account = encode(["row", "accounts", {"id": 1, "telegram_user_id": harness.FIXTURE["owner"]}])
    other = encode(["row", "metadata", {"key": "owner_id", "value": "101"}])

    def limiter(value, key=f"listener:deletion:1:{harness.FIXTURE['peer']}"):
        return encode(["row", "metadata", {"key": key, "value": value}])

    good = json.dumps({"blocked_at": None, "charges": [[4, "2026-12-16T04:24:38.689559Z", False]]})
    kept = [account, other]
    assert harness.drop_limiter([account, limiter(good), other], {4}) == kept
    # A malformed row stays a difference.
    for bad in ["not json", json.dumps({"charges": []}), json.dumps({"blocked_at": None, "charges": [[4]]})]:
        snapshot = [account, limiter(bad), other]
        assert harness.drop_limiter(snapshot, {4}) == snapshot, bad
    # A time the native writer would not produce stays a difference too.
    for bad in [
        json.dumps({"blocked_at": "yesterday", "charges": [[4, "2026-12-16T04:24:38.689559Z", True]]}),
        json.dumps({"blocked_at": None, "charges": [[4, "2026-12-16 04:24:38", False]]}),
        json.dumps({"blocked_at": None, "charges": [[4, "2026-12-16T04:24:38.689Z", False]]}),
        json.dumps({"blocked_at": None, "charges": [[4, "2026-13-16T04:24:38.689559Z", False]]}),
    ]:
        snapshot = [account, limiter(bad), other]
        assert harness.drop_limiter(snapshot, {4}) == snapshot, bad
    blocked = json.dumps(
        {"blocked_at": "2026-12-16T04:24:38.689559Z", "charges": [[4, "2026-12-16T04:24:38.689559Z", True]]}
    )
    assert harness.drop_limiter([account, limiter(blocked), other], {4}) == kept
    # A charge for a message the case never deleted stays a difference.
    snapshot = [account, limiter(good), other]
    assert harness.drop_limiter(snapshot, {5}) == snapshot
    # A limiter row of another account or chat stays a difference.
    for key in ["listener:deletion:2:7", "listener:deletion:1:8", "listener:deletion:1:7:x"]:
        snapshot = [account, limiter(good, key), other]
        assert harness.drop_limiter(snapshot, {4}) == snapshot, key


def test_deleted_ids_accumulate_up_to_the_checkpoint():
    assert harness.deleted_ids("edits", "insert") == set()
    assert harness.deleted_ids("edits", "change") == {4}
    assert harness.deleted_ids("edits", "redeliver") == {4}
    assert harness.deleted_ids("reactions", "revive") == set()


def test_only_a_duplicate_delivery_changes_the_native_save_count():
    def report(saved):
        return encode(["report", {"stats": {"new_messages_saved": saved, "pins": 0}, "traffic": []}])

    reference = [encode(["row", "messages", {"id": 2}]), report(1)]
    expected = harness.candidate_rows("reuse", "duplicate", reference)
    assert expected == [reference[0], report(0)]
    assert reference[-1] == report(1)
    assert harness.candidate_rows("reuse", "shared-link", reference) == reference
    assert harness.candidate_rows("edits", "duplicate", reference) == reference


def test_upgrade_guide_explains_the_duplicate_counter_difference():
    guide = Path(__file__).resolve().parents[3] / "docs/operations/upgrading.md"
    lines = guide.read_text(encoding="utf-8").splitlines()
    assert any(
        "new-messages counter" in line and "redeliver" in line and "9.15.1" in line and "10.0" in line for line in lines
    ), "upgrade guide omits the duplicate delivery counter change"
