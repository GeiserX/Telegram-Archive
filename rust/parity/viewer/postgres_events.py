# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare committed NOTIFY events on two disposable copies of the archive."""

import argparse
import json
import secrets
import shutil
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

from . import __main__ as driver
from . import postgres
from .scenarios import SOCKET, Case, scenarios
from .v10_shapes import expected_v10_frame
from .wire import Peer


def sql(root, name, statement, payload=None):
    psql = shutil.which("psql")
    if not psql:
        raise RuntimeError("PostgreSQL delivery checks require psql on PATH")
    options = [] if payload is None else ["-v", "event=" + json.dumps(payload, ensure_ascii=False)]
    return subprocess.run(
        [psql, "-XqAt", "-h", root, "-U", "fixture", "-d", name, "-v", "ON_ERROR_STOP=1", *options],
        input=statement,
        env=driver.environment(root) | {"PGCLIENTENCODING": "UTF8"},
        text=True,
        check=True,
        stdout=subprocess.PIPE,
        timeout=15,
    ).stdout.strip()


def exercise(stack, root, create, name, command, password, key):
    directory = root / "postgresql"
    url = create(name, "archive")
    port = driver.start(
        stack, command, directory / name, directory / "archive", password, key, False, {"DATABASE_URL": url}
    )
    peer = Peer(f"http://{driver.HOST}:{port}", key)
    stack.callback(peer.close)
    peer.step(next(s for s in scenarios(password) if s.name == "browse").steps[0])
    peer.step(Case("WS", SOCKET, 101))
    # Database notifications are ephemeral. Wait for LISTEN to commit before writing.
    ready = """SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database()
               AND state='idle' AND query ILIKE '%LISTEN%telegram_updates%')"""
    deadline = time.monotonic() + 20
    while sql(root, name, ready) != "t":
        if time.monotonic() > deadline:
            raise AssertionError(f"{name} never subscribed to PostgreSQL notifications")
        time.sleep(0.2)

    def publish(data, commit=True):
        event = {"type": "new_message", "account_id": 1, "chat_id": 7, "data": {"message": data}}
        end = "COMMIT" if commit else "ROLLBACK"
        sql(
            root,
            name,
            f"""
            BEGIN;
            INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
              SELECT 1,7,(msg->>'id')::int,CURRENT_TIMESTAMP,msg->>'text',0,0
              FROM (SELECT :'event'::json->'data'->'message' AS msg) AS incoming;
            SELECT pg_notify('telegram_updates', :'event');
            {end};
        """,
            event,
        )

    publish({"id": 10, "text": "aborted"}, commit=False)
    frames = []
    for message in ({"id": 11, "text": "Les arbres d'été 🌳"}, {"id": 12, "text": "second"}):
        # Pin both the 9.x event and the 10.0 wire types on a real NOTIFY.
        message.update(date="2026-01-02T03:04:05.500000", is_outgoing=0, is_pinned=1, edit_hide=None)
        publish(message)
        frame = peer.receive("new_message")
        expected = {"type": "new_message", "chat_ref": "sample-room", "message": message}
        if name == "candidate":
            expected = expected_v10_frame(expected)
        # Python's ordinary equality considers 1 and True equivalent.
        if json.dumps(frame, sort_keys=True) != json.dumps(expected, sort_keys=True):
            raise AssertionError(f"{name} emitted an unexpected notification: {frame!r}")
        frames.append(frame)
    # An imported message is visible in history but has no live notification.
    sql(
        root,
        name,
        """
        INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
        VALUES (1,7,13,CURRENT_TIMESTAMP,'quiet',0,0);
    """,
    )
    # Allow more than two cycles of the standalone viewer's two-second poll.
    try:
        extra = peer.socket.recv(timeout=5)
    except TimeoutError:
        pass
    else:
        raise AssertionError(f"{name} announced a quiet or duplicate row: {extra!r}")
    # PostgreSQL preserves delivery order even for a single burst of edits.
    sql(
        root,
        name,
        """
        BEGIN;
        SELECT pg_notify('telegram_updates',json_build_object(
              'type','edit','chat_id',7,'account_id',1,
              'data',json_build_object('message_id',12,'new_text',i::text))::text)
        FROM generate_series(1,50) AS i;
        COMMIT;
    """,
    )
    for index in range(1, 51):
        frame = peer.receive("edit")
        if (frame["chat_ref"], frame["message_id"], frame["new_text"]) != ("sample-room", 12, str(index)):
            raise AssertionError(f"{name} edit {index} out of order: {frame!r}")
        frames.append(frame)
    try:
        extra = peer.socket.recv(timeout=1)
    except TimeoutError:
        return frames
    raise AssertionError(f"{name} emitted a duplicate notification: {extra!r}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    candidate = [str(parser.parse_args().binary.resolve(strict=True))]
    password, key = secrets.token_hex(24), secrets.token_bytes(32)
    with tempfile.TemporaryDirectory(dir="/tmp") as directory, ExitStack() as stack:
        root = Path(directory)
        create = stack.enter_context(postgres.cluster(root, driver.environment(root)))
        (root / "postgresql").mkdir()
        driver.prepare(root / "postgresql", False, create)
        reference = exercise(stack, root, create, "reference", driver.PYTHON, password, key)
        actual = exercise(stack, root, create, "candidate", candidate, password, key)
        if [expected_v10_frame(frame) for frame in reference] != actual:
            raise AssertionError("PostgreSQL delivery differs from Python")
        print(
            "PostgreSQL delivery matched for two committed messages, one rollback, one quiet row and 50 ordered edits"
        )


if __name__ == "__main__":
    main()
