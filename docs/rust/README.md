# Telegram Archive — Rust port

This directory is the Rust implementation of Telegram Archive. It uses the
same SQLite/PostgreSQL schema, environment variables, CLI commands and HTTP
routes as the Python package in `../telegram_archive`, and serves the existing
Vue viewer in `../telegram_archive/web`.

## Build

```bash
cd rust
cargo build --release
./target/release/telegram-archive --help
```

The binary needs the viewer assets. In development it finds them at
`../telegram_archive/web`; in a container set `TA_ASSETS_DIR=/app/telegram_archive/web`.

## Run

```bash
BACKUP_PATH=/data/backups ./target/release/telegram-archive migrate
BACKUP_PATH=/data/backups ./target/release/telegram-archive schedule
BACKUP_PATH=/data/backups ./target/release/telegram-archive viewer --port 8000
```

Authentication with Telegram:

```bash
BACKUP_PATH=/data/backups ./target/release/telegram-archive auth
```

The Rust client uses grammers, not Telethon, but an existing Telethon
`<name>.session` is imported read-only into a grammers `<name>.json` session on
first use, so no re-login is needed. The Telethon file is never modified.

## Verification

```bash
cd rust
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib

cd ..
rust-anything gate rust/message-utils-rs
# 28/28 requires the gitignored fixtures tmp/align-data, tmp/import-py and
# tmp/http-replay. A clean checkout runs only the two fixture-free help cases.
rust-anything app replay . --build rust/target/release/telegram-archive
bash rust/scripts/cli-parity.sh
bash rust/scripts/db-http-parity.sh
bash rust/scripts/pg-parity.sh
python3 rust/scripts/export-parity.py
```

Current results:

- `rust-anything gate rust/message-utils-rs`: 209/209 cases, 69 fresh and 100
  perturbed held-out inputs, 3.9x faster.
- `rust-anything app replay`: 28/28 CLI cases, all digest-recorded. This needs
  the gitignored `tmp/` fixtures; a clean checkout runs only the two help cases.
- `rust/scripts/cli-parity.sh`: 27/27 CLI behaviour cases.
- `rust/scripts/db-http-parity.sh` and `rust/scripts/pg-parity.sh`: 38/38
  viewer checks on SQLite and PostgreSQL, search matrix 0 differences,
  changes-feed cursors accepted both ways, PostgreSQL schema 0 diff.
- `rust/scripts/export-parity.py`: 6/6 HTML export ZIPs byte-identical.
- `rust/scripts/original-data-acceptance.sh`: 37 checks on an untouched 64 MB
  Python archive, hashes unchanged, 38/38 viewer parity.
- `tests_rust/rust_shim.py` runs the project's own pytest HTTP tests against the
  Rust viewer: 5 files, 149 passed / 69 in-process-only skips on SQLite and
  PostgreSQL.
- `node tests_browser/smoke.mjs`: 10/10 in real Chromium.
- `bash rust/scripts/realtime-pg-test.sh`: two PostgreSQL viewers receive one
  `pg_notify` frame; the SQLite `/internal/push` path also broadcasts.
- `bash rust/scripts/live-telegram-acceptance.sh`: session-import and
  `backup --dry-run` validated; the live run needs credentials.
- JSON export of 100,010 messages matches Python apart from `export_date`;
  one-chat JSON export is byte-identical.

See `MAP.md` for per-unit state, `HANDOFF.md` for the next steps, and
`DECISIONS.md` for the design decisions. The Python package stays in place as
the behavioral reference until the whole-app replay and cutover are approved.
