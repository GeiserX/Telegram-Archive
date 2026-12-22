<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Offline listener replay

Run from the repository root with Python 3.14, the project backup and test
dependencies, SQLite 3.37+ and a filesystem with relative symlink support.
Cargo discovers the example automatically. No configuration, account, session
or service is needed.

```sh
python -m pytest -q rust/parity/listener
cargo build --locked --manifest-path rust/Cargo.toml -p ta-listener --example listener-replay
candidate="${CARGO_TARGET_DIR:-rust/target}/debug/examples/listener-replay"
python -m rust.parity.listener --candidate "$candidate" --case reactions --case reuse
python -m rust.parity.listener --candidate "$candidate" --backend both
```

SQLite is the default. For `--backend postgres` or `--backend both`, put
`initdb` and `pg_ctl` on PATH and install the PostgreSQL test dependencies.
Each replay uses a fresh cluster on a private Unix socket without TCP.
The Python seed and every update within that replay share one database.

Omit `--candidate` for the Python controls alone. Each case must agree on two
independent Python runs before the external candidate starts. A failed control,
nonzero exit, invalid output, timeout or difference fails the command. The
driver prints unified differences by checkpoint. Use only a trusted local
executable. The driver supplies a minimal environment and temporary HOME.
The Python reference disables dotenv and blocks network connects. The driver
does not sandbox an external executable.

## What runs

The first step of the backup harness's synthetic `shared_document.json` seeds
each archive independently through the Python backup. This gives both listeners
the same migrated archive tables, history cursor, file, and relative chat link.
Only the seed runs a sweep. Every subsequent step launches a fresh process with
the archive root as its only argument and one JSON envelope on stdin. The
envelope contains `owner`, `peer` and ordered `updates` from `cases.py`.

Python dispatches Telethon events to handlers installed by
`TelegramListener.attach`, then drains the reaction buffer. Rust constructs
grammers updates and a peer table and calls `ta_listener::Listener::apply` once.
The synthetic clients serve document bytes and record requests. Neither driver
starts transport or delivery. Each writes a JSON object containing listener
counters and ordered requests on stdout and closes its database before exit.

- `reactions` checks the new-message snapshot, a burst, ignored partial and
  orphan observations, a reaction-only edit, duplicate, removal and return.
  The count history must be 4, 2, 0, 1. Pin and unpin go through raw events.
- `edits` checks quiet backfill, a real text change, a stale edit, a peerless
  soft deletion and its redelivery. The previous text and first tombstone survive.
- `reuse` delivers a second message referencing the sweep's document, then
  delivers it again after restart. Both media rows must name the same relative
  link and intact shared blob, with no listener download or cursor advance.
  On redelivery, 9.15.1 counts one successful insert call. Rust counts zero
  new saves because the message already exists. All other counters must match.
- `anonymous` delivers two messages from an anonymous admin in a supergroup,
  which have no `from_id`. The envelope names the group in `dialog`. As in
  9.15.1, both are stored with the group as sender, under its title, including
  the account's own anonymous message. The `post_author` signature is kept.
- `names` delivers group messages whose update names the sender only by id. As
  in 9.15.1, the account's own client is asked once for that sender, for a new
  message and for an edit of a message the archive lacks, and the name and the
  user row are stored. A refused request leaves the name empty. An update that
  carries the user makes no request. Python runs Telethon's own `get_sender`.
  9.15.1 asks again for every such message. In Rust, the rows that wait share one
  request, and the next message asks again. Each envelope here holds one message.
- `people` delivers service messages about a person: added, joined by link, left
  and removed. As in 9.15.1, the line names the first person of the message, and
  reads "Someone" when Telegram refuses the request. 9.15.1 asks twice for a
  person who is also the sender, and the reference counts that as one request.
  The stored rows and the chat row must equal 9.15.1's, with no exception.
- `download` delivers an uncached document. It must request the four synthetic
  bytes exactly once and publish the expected content hash, shard and link.

## Comparison contract

The parent reads committed state after each exit. It uses the backup comparator
for all ordinary archive tables, including column names, duplicates, stored JSON
text and empty tables, and for directories, filenames, literal symlink targets
and SHA-256 digests. SQLite files and FTS internals are represented by application
rows. The comparator binds the archive root in file paths and validates opaque
chat references across restarts. It compares request order and JSON types.

The listener reads the system clock internally. Only the observation columns
listed in `CLOCKS` can bind to a checkpoint, and only for UTC values in that
child's runtime interval. Bindings include the table, row identity, column and
exact stored value. A later rewrite changes the checkpoint or leaves a literal
difference. Event dates, edit dates, version dates and seed timestamps stay
literal. There is no JSON reserialization of stored text, timestamp padding,
file repair or follow-up sweep.

This covers private dialogs and supergroup senders on SQLite and PostgreSQL. It does not exercise login,
network delivery, receiver acknowledgement or the Python debounce timer.

### Unchanged reaction counts

Both listeners record the receipt time of a confirmed, unchanged count.
The comparison requires the metadata key `reaction_observed_us:1:7:3` and a
timestamp inside the process lifetime at that checkpoint. With the older
Python reference the harness adds that expectation to the native output.
A changed count must retire the key unless a native timestamp carries
sub-microsecond precision. In that case the harness checks the nonzero
fraction and requires an exact match to the same message's history timestamp
at database precision. All history rows remain part of the comparison.
