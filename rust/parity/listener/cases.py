# SPDX-License-Identifier: GPL-3.0-or-later
"""Each step is one envelope, one flush and one durable checkpoint."""

import hashlib
import json
from dataclasses import dataclass, field

from rust.parity.backup.__main__ import DEFAULT_FIXTURE, encode

SEED = DEFAULT_FIXTURE.with_name("shared_document.json")
FIXTURE = json.loads(SEED.read_bytes())
COPY = FIXTURE["history"][1] | {"kind": "new"}
FRESH = COPY | {"document": {"id": 67890, "name": "fresh.bin", "hex": "0001ff04"}}
NEW = {"kind": "new", "date": "2025-08-01T11:00:00Z", "text": "Draft", "id": 3}
EDIT = NEW | {"kind": "edit", "edit_date": "2025-08-01T11:02:00Z"}
DELETE = {"kind": "delete", "id": 4}
PIN = {"kind": "pin", "id": 3, "pinned": True}
# An anonymous admin in a supergroup has no from_id (#862). The seed holds the
# private chat only, so every group row comes from the listener.
GROUP_PEER = 808
GROUP_CHAT = -1_000_000_000_000 - GROUP_PEER
ENVELOPES = {"anonymous": {"peer": GROUP_PEER, "dialog": {"kind": "supergroup", "title": "Commons"}}}
NOTICE = {"kind": "new", "date": "2025-08-01T12:00:00Z", "text": "Notice", "anonymous": True}


def react(count, **extra):
    return {"kind": "reaction", "id": 3, "reactions": [["👍", count]] if count else [], **extra}


@dataclass(frozen=True)
class Step:
    name: str
    updates: list[dict]
    stats: dict
    history: tuple[int, ...] = ()
    traffic: list = field(default_factory=list)


CASES = {
    "reactions": [
        Step(
            "burst",
            [NEW | {"reactions": [["👍", 1]]}, react(2), react(4), react(0, min=True), react(9, id=99), PIN],
            {"new_messages_saved": 1, "reactions_received": 4, "reactions_applied": 1, "pins": 1},
            (4,),
        ),
        Step(
            "edit-only",
            [EDIT | {"reactions": [["👍", 2]]}, PIN | {"pinned": False}],
            {"edits_skipped": 1, "reactions_received": 1, "reactions_applied": 1, "pins": 1},
            (4, 2),
        ),
        Step("unchanged", [react(2), react(0, min=True)], {"reactions_received": 1}, (4, 2)),
        Step("clear", [react(0)], {"reactions_received": 1, "reactions_applied": 1}, (4, 2, 0)),
        Step("revive", [react(1)], {"reactions_received": 1, "reactions_applied": 1}, (4, 2, 0, 1)),
    ],
    "edits": [
        Step(
            "insert",
            [NEW, EDIT | {"id": 4, "text": "Backfill"}],
            {"new_messages_saved": 1, "edits_stored_as_new": 1},
        ),
        Step(
            "change",
            [EDIT | {"text": "Revised ✓"}, EDIT | {"text": "Late", "edit_date": "2025-08-01T11:01:00Z"}, DELETE],
            {"edits_applied": 1, "edits_skipped": 1, "deletions_applied": 1},
        ),
        Step("redeliver", [DELETE], {"deletions_applied": 1}),
    ],
    "reuse": [
        Step("shared-link", [COPY], {"new_messages_saved": 1}),
        Step("duplicate", [COPY], {"new_messages_saved": 1}),
    ],
    "download": [
        Step("fresh", [FRESH], {"new_messages_saved": 1}, traffic=[["download", 2, 67890, 4]]),
    ],
    "anonymous": [
        Step("signed", [NOTICE | {"id": 5, "post_author": "Moderator"}], {"new_messages_saved": 1}),
        Step("own-unsigned", [NOTICE | {"id": 6, "text": "Own notice", "out": True}], {"new_messages_saved": 1}),
    ],
}


def post_author(raw):
    """The signature in a stored raw_data, as text or as a decoded value."""
    data = json.loads(raw) if isinstance(raw, str) else raw
    return data.get("post_author") if isinstance(data, dict) else None


def require(label, actual, expected):
    # Keep CLI controls active even under python -O, and preserve JSON types.
    if encode(actual) != encode(expected):
        raise AssertionError(f"{label}: expected {expected!r}, got {actual!r}")


def controls(case, step, snapshot, report, *, postgres=False):
    """Check independently of agreement, including successful downloads and their absence on replay."""
    tables = {}
    disk = []
    for entry in map(json.loads, snapshot):
        if entry[0] == "row":
            tables.setdefault(entry[1], []).append(entry[2])
        elif entry[0] in {"directory", "symlink", "sha256"}:
            disk.append(entry)

    def check(table, fields, expected):
        rows = [[row[key] for key in fields.split()] for row in tables.get(table, [])]
        require(table, sorted(rows, key=encode), sorted(expected, key=encode))

    if step is not None:
        require("requests", report["traffic"], step.traffic)
        require("counters", {k: v for k, v in report["stats"].items() if v != 0}, step.stats)
    check("sync_status", "account_id chat_id last_message_id message_count", [[1, 7, 1, 1]])
    check("accounts", "id telegram_user_id label", [[1, 101, "Replay"]])
    messages = [[1, 7, 1, "First copy", 0, 0, None]]
    versions = []
    if case == "reactions":
        messages.append([1, 7, 3, "Draft", int(step.name == "burst"), 0, None])
    elif case == "edits":
        changed = step.name != "insert"
        messages.append([1, 7, 3, "Revised ✓" if changed else "Draft", 0, 0, None])
        messages.append([1, 7, 4, "Backfill", 0, int(changed), {"clock": "change"} if changed else None])
        if changed:
            versions.append([1, 7, 3, "Draft", "listener", {"clock": "change"}])
    elif case in {"reuse", "download"}:
        messages.append([1, 7, 2, "Second copy", 0, 0, None])
    elif case == "anonymous":
        # As 9.15.1: the group is the sender, under its title, and the signature is kept.
        group = [[5, GROUP_CHAT, "Commons", 0, "Moderator"], [6, GROUP_CHAT, "Commons", 1, None]]
        group = group[: 1 + (step.name == "own-unsigned")]
        messages.extend([1, GROUP_CHAT, row[0], "Notice" if row[0] == 5 else "Own notice", 0, 0, None] for row in group)
        senders = [
            [row["id"], row["sender_id"], row["sender_name"], row["is_outgoing"], post_author(row["raw_data"])]
            for row in tables.get("messages", [])
            if row["chat_id"] == GROUP_CHAT
        ]
        require("group senders", sorted(senders, key=encode), sorted(group, key=encode))
    check("messages", "account_id chat_id id text is_pinned is_deleted deleted_at", messages)
    check("message_versions", "account_id chat_id message_id text source captured_at", versions)

    history = []
    reactions = []
    if step is not None and step.history:
        previous = None
        for index, count in enumerate(step.history, 1):
            observed = {"clock": ("burst", "edit-only", "clear", "revive")[index - 1]}
            history.append([index, 1, 7, 3, "👍", count, previous, "listener", observed])
            previous = count
        removed = {"clock": "clear"} if step.name == "clear" else None
        reactions.append([1, 1, 7, 3, "👍", None, step.history[-1] or step.history[-2], {"clock": "burst"}, removed])
    check("reactions", "id account_id chat_id message_id emoji user_id count created_at removed_at", reactions)
    check("reaction_history", "id account_id chat_id message_id emoji count previous_count source observed_at", history)

    media = []
    documents = [FIXTURE["history"][0]]
    if case in {"reuse", "download"}:
        documents.append(COPY if case == "reuse" else FRESH)
    for message in documents:
        mid = message["id"]
        doc = message["document"]
        data = bytes.fromhex(doc["hex"])
        digest = hashlib.sha256(data).hexdigest()
        name = f"{doc['id']}_{doc['name']}"
        path = f"backup/media/7/{name}"
        shared = f"_shared/{digest[:2]}/{name}"
        date = "2025-08-01 09:01:00.000000" if mid == 1 else {"clock": CASES[case][0].name}
        if postgres and mid == 1:
            date = {"timestamp": "2025-08-01T09:01:00.000000"}
        media.append(
            [1, 7, mid, f"7_{mid}_document", str(doc["id"]), name, {"under_root": path}, len(data), digest, 1, date]
        )
        for entry in (["symlink", path, f"../{shared}"], ["sha256", f"backup/media/{shared}", digest]):
            if entry not in disk:
                raise AssertionError(f"missing disk entry {entry!r}")
    check(
        "media",
        "account_id chat_id message_id id telegram_file_id file_name file_path "
        "file_size content_hash downloaded download_date",
        media,
    )
