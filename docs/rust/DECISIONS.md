# Decisions

## ADR-001: One Rust crate for the app, rust-anything crates for gated units

Status: accepted (2026-12-07)

Context: rust-anything bridges one unit at a time; a whole-app port needs a
single deployable binary.

Decision: keep the application crate at `rust/` (`telegram-archive`) and let
rust-anything create its unit crates under `rust/<unit>-rs/`. Gated unit code is
copied into the app or depended on only when the app needs it.

Consequences: the binary remains pure Rust. The unit crates keep their own
records and gate evidence.

## ADR-002: sqlx with native drivers for SQLite and PostgreSQL

Status: accepted (2026-12-07)

Context: sqlx::Any cannot decode PostgreSQL TIMESTAMP columns, and the archive
schema is full of them.

Decision: `SqlitePool` and `PgPool` in one `Database` value; portable SQL with
`?` placeholders rewritten to `$n` for PostgreSQL.

Consequences: one query text for both backends, native date decoding, and a
plain `Database::fetch_all` JSON interface for handlers.

## ADR-003: Keep the existing web frontend

Status: accepted (2026-12-07)

Context: `telegram_archive/web/templates/index.html` is a complete Vue app that
already consumes the API.

Decision: serve the same HTML and `/static` assets; implement the API in axum.

Consequences: byte-compatible API shapes matter; HTML/JS are not rewritten.

## ADR-004: grammers instead of Telethon

Status: accepted (2026-12-07)

Context: the Rust app cannot run Python/Telethon. grammers is the maintained
pure-Rust MTProto client.

Decision: grammers 0.12 with its SQLite session storage.

Consequences: existing Telethon session files are not reusable; operators log in
once with `telegram-archive auth`.

## ADR-005: Attest 6 families: export, command, flag, route, env, error-path
Status: accepted (2026-12-07)
Context: the ledger cannot prove these families complete (`export`: partial, 1832 listed, 7 not listed; `command`: partial, 19 listed, 20 not listed; `flag`: partial, 71 listed, 20 not listed; `route`: partial, 64 listed, 19 not listed; `env`: partial, 118 listed, 31 not listed; `error-path`: partial, 498 listed, 5 not listed)
Decision: attested by a person, because Derived/dynamic sites (computed names, driver-level query strings, argparse aiorunner) that the static scan cannot enumerate. The Rust port was verified against the Python original on the recorded CLI cases (28), the CLI behaviour matrix (27), the HTTP route suite (37 + 38 parity checks on SQLite and PostgreSQL), and the HTML/JSON export byte comparisons, so any such site reachable from those entry points is covered.
Consequences: `app lift` accepts the families as they are listed today; the attestation stops holding as soon as the ledger of any of them changes, and a new one is then needed

## ADR-006: Accept unstamped current archives, refuse stamped-old ones

Status: accepted (2026-12-08)

Context: many real archives were created by `create_all()`, carry 34 tables and
no `alembic_version` at all; the Python app serves them, while Python's own
`migrate` fails on them. A guard that demanded a stamp made the Rust build
unusable on exactly the real data that matters.

Decision: a stamped revision must be `044`; an unstamped archive is accepted
when a probe finds the 044-era objects (`sync_status.full_sync_*`,
`chats/users.account_deleted_at`, `messages.edit_hide`, `accounts`, the
account-id columns, `avatar_history`, `media_transcripts`, `media_versions`,
`reaction_history`, `message_snapshots`, `custom_emoji`). Missing objects are
named and the command exits 1.

Consequences: the Rust build never writes through an outdated schema, and it
does not demand a stamp Python itself does not require.

## ADR-007: Import the Telethon session instead of forcing a re-login

Status: accepted (2026-12-08)

Context: Telethon stores a permanent 256-byte MTProto auth key in SQLite;
grammers uses its own JSON session. Requiring a new login at cutover would
change the operator's Telegram session list.

Decision: read `<name>.session` read-only, map `dc_id/server_address/port/auth_key`
into the grammers session data, and write `<name>.json` atomically. The source
file is never modified; an existing JSON session always wins.

Consequences: cutover keeps the existing login. The only unverified step here is
the live handshake with the imported key (no credentials in this environment).
