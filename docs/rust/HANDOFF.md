# Handoff

> 2026-12-09：生产 viewer 已切 `telegram-archive-rust:9.13.0-rust7`，backup 保持 `9.13.0-rust6`；
> 后续待办（B1–B10）见 [`BACKLOG.md`](BACKLOG.md)。数据路径仍为
> `/data2/telegram-archive-data` → 容器 `/data`，未改动。

## Where the port stands

- Upstream `main` merged (`99e9f21`) before the port started.
- `rust-anything` 5.2.0 installed (npm global) and set up for Codex and OpenCode.
- The hot-path unit `rust/message-utils-rs` passes `gate`: 209/209 cases, 69
  fresh and 100 perturbed held-out inputs, 3.9x faster than Python.
- The whole-app Rust binary passes 28 recorded CLI cases via
  `rust-anything app replay`; all of them are digest-recorded, so `[..]` lines
  are normalizers, not wildcard escapes. 26 of the 28 need the gitignored
  fixtures under `tmp/`; a clean checkout runs only the two help cases.
- `bash rust/scripts/cli-parity.sh`: 27/27 behaviour cases (bad dates, refused
  arguments, missing credentials, merge guards, check-media repair, import and
  export windows) match Python in exit code, stdout and stderr.
- The viewer API matches Python on SQLite and PostgreSQL: 38/38 route checks,
  search matrix 0 differences, changes-feed cursors accepted in both
  directions.
- A Rust-created PostgreSQL database is structurally identical to a
  Python-created one (columns, indexes, constraints, seeded `accounts` row),
  and `merge` output/rows match.
- JSON export of 100,010 messages is structurally identical to Python apart
  from the export date; one-chat JSON export is byte-identical.
- HTML chat export is byte-identical on 6 fixtures (entry order and content),
  including media, posters, versions, reactions and date windows.
- Telegram Desktop import (JSON and per-chat HTML) writes the same rows and
  prints the same log lines.
- `rust/scripts/original-data-acceptance.sh` proves the Rust build works on the
  untouched 64 MB Python archive: 37 checks, identical outputs, and the DB and
  media hashes are unchanged before and after (38/38 viewer parity included).
- An unstamped but current archive (the common `create_all()` shape) is
  accepted; an archive stamped with an older revision is refused with a named
  fix rather than being written through an outdated schema.
- An existing Telethon `.session` is converted read-only to a grammers JSON
  session, so cutover does not require a fresh login.
- The project's own pytest HTTP suite can run against the Rust viewer through
  `tests_rust/rust_shim.py`: 5 high-value files pass 149/149 with 69
  in-process-only skips on SQLite and PostgreSQL. The exercise found and fixed
  a cross-account `/api/changes` deduplication gap, a share-token grant bug
  (403/404 on the token's own chat) and a PostgreSQL 500 on empty grants.
- Realtime updates are wired end to end (new message, edit, delete, pin,
  reaction, transcript): PostgreSQL `LISTEN telegram_updates` plus the SQLite
  `/internal/push` path, proven with two viewers receiving one frame.
- `node tests_browser/smoke.mjs` passes 10/10 in a real Chromium against the
  Rust viewer (login, chat list, search, messages, media, export, clean
  console).
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --lib` and `cargo build --release` all pass.

## Live deployment (192.168.31.28)

- Images: `telegram-archive-rust:9.13.0-rust3` for both services. The repo's
  `Dockerfile.rust` is Debian-based (`debian:bookworm-slim` runtime); the image
  currently deployed on the NAS was built on the original Python viewer base
  only to inherit its exact `i18n-lean` web assets and ffmpeg. A stock
  `Dockerfile.rust` build copies `telegram_archive/web` into the runtime stage
  (`TA_ASSETS_DIR`) instead of inheriting the base image's copy.
- Compose stack: `/data/dockge/stacks/telegram-archive/compose.yaml`;
  rollback copy `compose.yaml.pre-rust`, DB snapshot
  `backups/telegram_backup.pre-rust.db`, old images still present.
- Viewer: `:8010`, parity 38/38 against the Python viewer before the swap (one
  fixture once reported 39 checks because it carried an extra media file; the
  canonical fixture set is 38/38).
- Backup: Rust `schedule`; the Telethon session was imported read-only; the
  host requires `SOCKS5` (direct Telegram is unreachable) and that path works.
- Media backfill: `sync_status.last_message_id` was deliberately rewound from
  118,827 to 22,617 so the 2022–2025 range is re-walked with media enabled
  (the earlier text-only catch-up had skipped media rows; not a code issue).
  The sweep resumes `*.part` files, refreshes expired references, and the new
  pending-media drain retries failed rows after every backup.
- Rollback:
  `cp compose.yaml.pre-rust compose.yaml && docker compose up -d`, then restore
  the DB snapshot if needed.

## Next session

1. Run `bash rust/scripts/live-telegram-acceptance.sh backup` with real
   credentials and `CONFIRM_LIVE=yes`; it compares one Rust and one Python
   backup on copies and checks Python can read the Rust-written archive.
2. Run a backup beside the Python archiver and compare chat/message/media rows.
3. Exercise the scheduler for one cron window and check heartbeat/status metadata.
4. Test transcription against a local server and push against a browser.
5. Run `rust-anything obligations . --check`; it is open and blocks `app lift`
   until the families are attested or waived.

## Known gaps

- Grammers sessions are JSON; the Telethon SQLite session is imported on first
  use, but the live MTProto handshake with the imported key is untested here.
- Thumbnail bytes differ from Pillow (encoder), so parity compares status,
  content type and decoded dimensions; full-size media bytes match.
- Telegram proxy needs the grammers `proxy` feature (not enabled in this build);
  it fails clearly rather than bypassing the proxy.
- Support is scoped to the last Python release: stamped-below-044 archives are
  refused, and the cutover runs the final Python `migrate` first (no native
  migration port planned). Unstamped archives with the 044-era objects are
  accepted.
- `app lift` waits on the obligations ledger, which needs human decisions.
