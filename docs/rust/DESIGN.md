# Rust port — shared design

The Python package under `telegram_archive/` is the behavioral reference. The Rust
implementation lives in `rust/src/`. Both use the same SQLite/PostgreSQL schema
and serve the same `telegram_archive/web/templates/index.html` and static assets.

## Ground rules

- Behavior first: same routes, request/response JSON shapes, status codes, CLI
  commands, environment variables, database schema and on-disk layout.
- No `unsafe`. Return `Err` where Python raises; do not `unwrap` in request or
  capture paths.
- All SQL is portable: write `?` placeholders and bind with `db::Bind`. PostgreSQL
  rewrites them to `$1`, `$2`; SQLite uses the same string.
- One `Database` value (`crate::db::Database`) per process. `fetch_all`,
  `fetch_one`, `execute`, `scalar_i64` and `scalar_f64` return JSON rows; dates
  are normalized to Python's `YYYY-MM-DDTHH:MM:SS[.ffffff]`.
- SQLite dates are TEXT; PostgreSQL dates are native `TIMESTAMP`. `row_to_json_*`
  normalizes both. Use `Bind::Date(NaiveDateTime)` for time columns.
- JSON replies use `serde_json::json!`; keys that the Vue frontend reads must keep
  their Python names (`chat_ref`, `is_deleted`, `has_more`, `matched_in`, ...).
- The frontend already exists. Do not rewrite HTML/JS; serve it with the
  placeholder substitutions in `web::public::index`.

## Modules and interfaces

| Module | Responsibility |
| --- | --- |
| `config` | Environment parsing. `Config::from_env()` fills every knob used below. |
| `db` | Connection, schema creation, portable SQL, `Bind`, JSON row helpers. |
| `util` | dates, hashes, chat refs, ids, paths, env helpers, tracing. |
| `cli` | clap parser + dispatch (same commands and flags as Python). |
| `telegram` | grammers client, auth, backup, listener, maintenance commands. |
| `web` | axum router, state, auth extractors, API handlers. |
| `import`/`export` | Telegram Desktop import, JSON/HTML chat export, merge. |
| `media`/`transcribe` | media verification, thumbnails, provider HTTP clients. |
| `scheduler` | cron loop calling the backup and maintenance jobs. |

`web::AppState` (in `web/state.rs`) owns `Arc<Config>`, `Database`, the in-memory
session cache, login/transcript rate limiters, the websocket broadcast channel,
a `reqwest::Client`, and push settings. `AuthUser`, `MasterUser` and `MaybeUser`
are axum extractors in `web/auth.rs`; use `ChatContext` and `ChatScope` for
entitlement.

`web/mod.rs` declares every route and calls these handlers. Handler modules:

- `web/public.rs`: index, service worker, health, accounts, chats, messages,
  search, tags, changes, folders, topics, stats, status, versions, avatars,
  notification settings, chat stats, by-date/dates, export.
- `web/media_routes.rs`: media/thumbnail/avatar/custom-emoji bytes, open-file,
  transcript reads and transcript asks.
- `web/admin.rs`: viewers, tokens, admin chats/audit/settings, end-all sessions.
- `web/push.rs`: push config/subscribe/unsubscribe.
- `web/ws.rs`: `/ws/updates`.
- `web/realtime.rs`: `/internal/push` and websocket broadcast helpers.
- `web/oidc.rs`: optional SSO.

`telegram/auth.rs::run(cfg, qr)`, `telegram/backup.rs::run(cfg)` and the other
commands return `crate::error::Result<()>`. They must use the same environment
and database semantics as the Python code.

## Reference facts

- Viewer JSON shapes: run the Python viewer against the fixture archive under
  `tmp/ta-data/backups` and compare (`tmp/seed_archive.py` creates it).
- Password and share-token hashes: PBKDF2-SHA256, 600,000 rounds. Password salts
  are raw strings; token salts are hex bytes.
- Session cookie: `viewer_auth`, `HttpOnly`, `SameSite=Lax`, max age
  `AUTH_SESSION_DAYS * 86400`.
- Chat refs: URL-safe 16 random bytes, no padding.
- Media URL key: `{message_id}_{type}`; earlier media: `{message_id}_v{n}`.
- Runs of the original are recorded under `rust/app-cases/` and unit cases under
  `rust/message-utils-rs/cases.jsonl`.
