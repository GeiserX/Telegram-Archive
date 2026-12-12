"""Write Telethon sessions for the Rust import test.

fixtures DIR
    Write synthetic sessions with the installed Telethon (random keys, no
    network) plus a JSON file of what the import must produce. Run it with
    several Telethon releases to cover their schema versions, then run
    `TA_TELETHON_FIXTURES=DIR cargo test -p ta-telegram sessions_written_by_telethon`.
"""

import json
import os
import sqlite3
import sys
from datetime import UTC, datetime

# Fixtures need no encryption. Old releases probe the system libssl through
# ctypes, which macOS aborts, so skip that probe.
sys.modules.setdefault("telethon.crypto.libssl", type(sys)("libssl"))
sys.modules["telethon.crypto.libssl"].__dict__.setdefault("encrypt_ige", None)
sys.modules["telethon.crypto.libssl"].__dict__.setdefault("decrypt_ige", None)

import telethon  # noqa: E402
from telethon.crypto import AuthKey  # noqa: E402
from telethon.sessions import SQLiteSession  # noqa: E402
from telethon.tl import types  # noqa: E402

TEST_DC = (2, "149.154.167.40", 443)


def signed(value):
    return value - (1 << 64) if value >= 1 << 63 else value


def write_fixture(directory, name, dc_id, address, port, with_state):
    path = os.path.join(directory, name + ".session")
    session = SQLiteSession(path)
    session.set_dc(dc_id, address, port)
    key = AuthKey(os.urandom(256))
    session.auth_key = key
    pts = channels = 0
    if with_state:
        pts = 1000 + dc_id
        now = datetime.now(tz=UTC)
        # The same shapes TelegramClient._save_states_and_entities writes.
        session.process_entities(
            types.contacts.ResolvedPeer(
                None,
                [types.InputPeerUser(0, 4242)],
                [types.InputPeerChannel(777, 5555), types.InputPeerChannel(888, 6666)],
            )
        )
        session.set_update_state(0, types.updates.State(pts, 7, now, 9, unread_count=0))
        for channel, channel_pts in ((777, 90), (888, 91)):
            session.set_update_state(channel, types.updates.State(channel_pts, 0, now, 0, unread_count=0))
        channels = 2
    session.save()
    session.close()
    with sqlite3.connect(path) as db:
        schema = db.execute("select version from version").fetchone()[0]
    expect = {
        "dc_id": dc_id,
        "auth_key_id": signed(key.key_id),
        "pts": pts,
        "channels": channels,
        "schema": schema,
    }
    with open(os.path.join(directory, name + ".json"), "w") as out:
        json.dump(expect, out)
    return schema


def fixtures(directory):
    os.makedirs(directory, exist_ok=True)
    tag = "telethon-" + telethon.__version__.replace(".", "_")
    routes = [
        (1, "149.154.175.53", 443),
        (2, "149.154.167.51", 443),
        (3, "149.154.175.100", 443),
        (4, "149.154.167.91", 443),
        (5, "91.108.56.130", 443),
        (2, "2001:67c:4e8:f002::a", 443),
        TEST_DC,
    ]
    schemas = set()
    for index, (dc_id, address, port) in enumerate(routes):
        for with_state in (False, True):
            name = f"{tag}-{index}-{'state' if with_state else 'plain'}"
            schemas.add(write_fixture(directory, name, dc_id, address, port, with_state))
    print(f"Telethon {telethon.__version__}: {2 * len(routes)} sessions, schema {sorted(schemas)}")


def main(argv):
    if argv[:1] == ["fixtures"] and len(argv) == 2:
        fixtures(argv[1])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
