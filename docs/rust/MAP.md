# Whole-app port map

Goal: a standalone Rust Telegram Archive serving the same CLI, HTTP API,
database and viewer as the Python implementation, with the Python package kept
as reference until the cutover.

## State

| Unit | State | Proof |
| --- | --- | --- |
| `telegram_archive/message_utils.py` (media filename helpers) | done | `rust-anything gate rust/message-utils-rs`: 209/209 cases, 69 fresh + 100 perturbed held-out, 3.9x faster |
| Core crate (`rust/src`: config, db, util, cli, status) | done | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --lib`, `cargo build --release` |
| CLI app cases | done | `rust-anything app replay .`: 28/28 (release binary), every case digest-recorded; requires the gitignored `tmp/` fixtures, since a clean checkout runs only the 2 fixture-free help cases |
| CLI behaviour matrix | done | `bash rust/scripts/cli-parity.sh`: 27/27 (errors, credentials, check-media repair, import/merge guards, export windows) |
| Web viewer API | done | `bash rust/scripts/db-http-parity.sh`: 38/38 route checks, search matrix 0 diffs, changes cursor accepted both ways |
| PostgreSQL | done | `bash rust/scripts/pg-parity.sh`: schema columns/indexes/constraints/`accounts` seed 0 diff, merge 0 diff, viewer 38/38, search 0 diff |
| JSON export | done | Rust and Python exports identical apart from `export_date`; `--from/--to/--changed-since` windows byte-identical |
| HTML chat export | done | `python3 rust/scripts/export-parity.py`: 6/6 ZIPs byte-identical (entry order + content), no timestamp tolerance needed |
| Telegram Desktop import | done | JSON sample rows identical; HTML export import identical rows and log lines |
| Live deployment | running | 192.168.31.28: Rust viewer on `:8010`, Rust scheduler every 6 h, Telethon session imported, SOCKS5 proxy; DB at head 044, media backfill in progress |
| Original-data acceptance | done | `bash rust/scripts/original-data-acceptance.sh
bash rust/scripts/realtime-pg-test.sh
node tests_browser/smoke.mjs`: 37 checks on the 64 MB Python archive, DB/media hashes unchanged, 38/38 viewer parity |
| Schema-version guard | done | Stamped != 044 refused on SQLite and PostgreSQL; unstamped current archives (e.g. `create_all()` + entrypoint stamping) accepted by a 044-era object probe |
| Telethon session reuse | done (handshake untested) | `telegram/session` conversion reads `<name>.session` read-only and writes `<name>.json`; original never modified; unit tests cover round-trip, idempotence and short keys |
| Upstream pytest over HTTP | done for 5 high-value files | `tests_rust/rust_shim.py`: 149 passed / 69 skips (in-process-only cases) on SQLite+PostgreSQL; found and fixed real gaps in changes dedup, share-token grants, and PostgreSQL empty grants |
| Env-var parity | done for P0/P1 | Audit `tmp/agent-env-audit/REPORT.md`: flood knobs, document-MIME extensions, multi-account phone/session names, deletion default, gap/schedule/transcription defaults, `FILL_GAPS`, `HEARTBEAT_FILE`, secure-cookie auto-detection, folder include filters (explicit peers), per-checkpoint sweep resume; remaining unimplemented features warn at startup |
| Flood control | done | `MAX_FLOOD_RETRIES`, `MAX_FLOOD_WAIT_SECONDS`, `BACKOFF_MIN/MAX_SECONDS`, `FLOOD_WAIT_LOG_THRESHOLD`; Python's backoff+jitter formula, progress-reset iterators, transient-error retry with reconnect |
| Media transfer | done | Sequential `iter_download` with deterministic `.part` resume, `MEDIA_FLOOD_SLEEP_THRESHOLD` absorb, per-chunk `DOWNLOAD_TIMEOUT_SECONDS`, `MEDIA_MAX_DOWNLOAD_ATTEMPTS`, file-reference refresh with the channel `PeerRef`, pending-media drain after each backup |
| Realtime updates | done | Producers for new message/edit/delete/pin/reaction/transcript; PostgreSQL `LISTEN telegram_updates` consumer plus the SQLite `/internal/push` path; two-viewer proof `rust/scripts/realtime-pg-test.sh` |
| Browser smoke | done | `node tests_browser/smoke.mjs`: 10/10 on the align fixture (login, chat, search, media, export, zero unexpected console/network errors); real pagination 50→99 on the 64 MB fixture |
| Live Telegram acceptance | harness ready | `rust/scripts/live-telegram-acceptance.sh`: session-import 13 checks OK, `backup --dry-run` 17 checks OK; the real run needs credentials |
| Telegram capture (`auth`, `backup`, `listener`) | implemented, untested | Needs live API credentials |
| Scheduler | implemented | Needs live credentials to exercise Telegram paths; cron/heartbeat paths run |
| Transcription / push / OIDC | implemented | Provider calls need a server; push needs a browser |
| Round-video reclassification | implemented | Uses `messages.Search` + `InputMessagesFilterRoundVideo`; no-credential path matches Python |

## Verification commands

```bash
cd rust
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --lib
cargo build --release

cd ..
rust-anything gate rust/message-utils-rs
# 28/28 needs the gitignored fixtures tmp/align-data, tmp/import-py and
# tmp/http-replay. On a clean checkout only the two fixture-free help cases
# (help-no-args, help-flag) can run.
rust-anything app replay . --build rust/target/release/telegram-archive
bash rust/scripts/cli-parity.sh
bash rust/scripts/db-http-parity.sh
bash rust/scripts/pg-parity.sh
python3 rust/scripts/export-parity.py
bash rust/scripts/original-data-acceptance.sh
bash rust/scripts/realtime-pg-test.sh
node tests_browser/smoke.mjs
PYTHONPATH=$PWD/tests_rust:$PWD TA_RUST_HTTP=1 TA_RUST_TRANSLATE_OVERRIDES=1 \
  ./tmp/ta-venv/bin/python -m pytest -p rust_shim \
  tests/test_changes_feed_paging.py tests/test_changes_chat_filter.py -q
# Viewer HTTP replay; needs the gitignored tmp/http-replay fixtures.
rust-anything app replay tmp/http-replay --build rust/scripts/replay-viewer.sh
```

## Remaining gaps

- Live Telegram paths (`auth`, `backup`, the listener, the scheduler's backup
  job) are implemented but cannot be exercised without API credentials; the
  acceptance harness for that run is `rust/scripts/live-telegram-acceptance.sh`.
  An existing Telethon `.session` is imported read-only into a grammers JSON
  session, so no re-login is required in practice; only the network handshake
  with that key is unverified.
- The viewer's thumbnail encoder is Rust `image`/WebP, not Pillow, so thumbnail
  bytes differ by construction; the parity scripts compare status, content type
  and decoded dimensions instead. Full-size media bytes match.
- `rust-anything obligations . --check` still lists ledger items that need a
  human `attest`/`waive` decision before `app lift`; this is a process step, not
  a behaviour difference.
- Telegram proxy support needs grammers' `proxy` feature (not enabled in this
  build); it fails clearly instead of bypassing the proxy.
- Only the last Python release is supported: an archive stamped below `044`
  is refused with an actionable message, and the cutover runs the final Python
  `migrate` first. Unstamped archives whose schema carries the 044-era objects
  are accepted. A native port of `031..044` is documented but not planned.
