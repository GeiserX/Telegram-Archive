# Telegram Archive

Automated Telegram backup with a web viewer: incremental message and media
archiving to SQLite or PostgreSQL, edit/deletion tracking, a real-time listener,
search, and one-chat HTML export. The runtime is a single Rust binary; the web
viewer is a Vue frontend served from `web/`.

This repository is **Rust-only**. The Python implementation that preceded it
was removed from the working tree after the Rust port reached feature and
behaviour parity. Its final source is preserved in git:

```text
tag: python-final-9.13.0
```

That tag is a behavioural reference and rollback history only; no Python
runtime, package, test suite, Alembic migration or CI job is part of this
repository anymore.

## Layout

```text
Cargo.toml / Cargo.lock   Rust crate (package telegram-archive, 9.13.0)
src/                     Rust implementation
tests/                   Rust integration tests and recorded replay evidence
web/                     viewer templates and static assets (no Python)
tests/browser/           Playwright browser smoke tests
scripts/                 operational shell/SQL helpers
docs/rust/               Rust notes, operations, migrations and history
docs/                    original product documentation (Markdown only)
Dockerfile               self-contained Rust image
docker-compose.yml       backup + viewer services
```

## Build

```bash
cargo build --release
./target/release/telegram-archive --help
```

The binary needs the viewer assets. In development it finds them at `web/`;
in a container `TA_ASSETS_DIR=/app/web`.

## Run

```bash
BACKUP_PATH=/data/backups ./target/release/telegram-archive migrate
BACKUP_PATH=/data/backups ./target/release/telegram-archive auth
BACKUP_PATH=/data/backups ./target/release/telegram-archive schedule
BACKUP_PATH=/data/backups ./target/release/telegram-archive viewer --port 8000
```

Authentication with Telegram:

```bash
BACKUP_PATH=/data/backups ./target/release/telegram-archive auth
```

The client uses grammers, not Telethon, but an existing Telethon
`<name>.session` is imported read-only into a grammers `<name>.json` session on
first use, so no re-login is needed. The Telethon file is never modified.

## Docker

```bash
docker build -t telegram-archive:9.13.0-rust-only-local .
docker compose up -d
```

The backup service runs `schedule`; the viewer service runs `viewer`. Both mount
`./data` at `/data` and read the same database. See `docs/rust/OPERATIONS.md` for
the full deployment notes.

## Database schema

The schema is frozen at Alembic revision **044**. SQLite and PostgreSQL snapshots
live in `src/db/sql/`; the Rust binary creates a new database and stamps `044`,
and refuses an archive stamped below it. Existing archives keep working
unchanged. The Python migration chain was removed with the Python runtime, so
future schema changes need a Rust-owned migration; see
`docs/rust/MIGRATIONS.md`.

## Verification

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib
cargo build --release --bin telegram-archive
```

Recorded replay evidence:

- `tests/app-cases/`: 28 CLI cases (full replay needs the uncommitted `tmp/`
  fixtures; a clean checkout can replay the two help cases via
  `scripts/replay-cli.sh --case help-flag`).
- `tests/http-cases/`: 37 HTTP cases from the Python viewer, replayed against
  Rust with `scripts/http-replay.sh` when the fixture is present.
- `tests/browser/smoke.mjs`: real-Chromium smoke test (10/10 at cutover).

Python parity results (CLI 28/28, HTTP 37/37, cli-parity 27/27, SQLite/PostgreSQL
parity, export 6/6, browser 10/10) are historical evidence recorded before the
Python tree was removed. The parity scripts that need Python are archived under
`docs/rust/historical/` and are kept non-executable.

## Documentation

- `docs/rust/README.md` — port overview (historical note)
- `docs/rust/OPERATIONS.md` — deployment and operations
- `docs/rust/MIGRATIONS.md` — schema/upgrade policy
- `docs/rust/HANDOFF.md` — cutover state and next steps
- `docs/rust/DECISIONS.md`, `docs/rust/MAP.md` — design decisions and unit map
- `docs/` — original product documentation (Markdown)

The port was accelerated with `rust-anything`; its rules and migration notes are
in `docs/rust/RULES.md` and `docs/rust/MIGRATIONS.md`.
