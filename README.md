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

- Get started: [Run with Docker](https://geiserx.github.io/Telegram-Archive/getting-started/docker/), [Run on Unraid](https://geiserx.github.io/Telegram-Archive/getting-started/unraid/), [Log in to Telegram](https://geiserx.github.io/Telegram-Archive/getting-started/telegram-login/), [Your first backup](https://geiserx.github.io/Telegram-Archive/getting-started/first-backup/), [Install from PyPI](https://geiserx.github.io/Telegram-Archive/getting-started/pip/)
- Configuration: [Choosing chats](https://geiserx.github.io/Telegram-Archive/configuration/choosing-chats/), [Media downloads](https://geiserx.github.io/Telegram-Archive/configuration/media/), [Schedule and backup tuning](https://geiserx.github.io/Telegram-Archive/configuration/schedule/), [Multiple accounts](https://geiserx.github.io/Telegram-Archive/configuration/multiple-accounts/), [Real-time listener](https://geiserx.github.io/Telegram-Archive/configuration/listener/), [Event webhook](https://geiserx.github.io/Telegram-Archive/configuration/event-webhook/), [Voice transcription](https://geiserx.github.io/Telegram-Archive/configuration/transcription/), [SQLite and PostgreSQL](https://geiserx.github.io/Telegram-Archive/configuration/database/)
- Viewer: [Using the viewer](https://geiserx.github.io/Telegram-Archive/viewer/using-the-viewer/), [Logins, viewer accounts and share links](https://geiserx.github.io/Telegram-Archive/viewer/access/), [Themes and wallpaper](https://geiserx.github.io/Telegram-Archive/viewer/themes/), [Live updates and notifications](https://geiserx.github.io/Telegram-Archive/viewer/live-updates/), [Exposing the viewer safely](https://geiserx.github.io/Telegram-Archive/viewer/exposing/)
- Operations: [Upgrading](https://geiserx.github.io/Telegram-Archive/operations/upgrading/), [Backing up the archive](https://geiserx.github.io/Telegram-Archive/operations/backup-and-restore/), [Import and maintenance tasks](https://geiserx.github.io/Telegram-Archive/operations/maintenance/), [Monitoring and troubleshooting](https://geiserx.github.io/Telegram-Archive/operations/troubleshooting/)
- Reference: [Glossary](https://geiserx.github.io/Telegram-Archive/reference/glossary/), [Environment variables](https://geiserx.github.io/Telegram-Archive/reference/environment-variables/), [Command line and Python API](https://geiserx.github.io/Telegram-Archive/reference/cli/), [HTTP API](https://geiserx.github.io/Telegram-Archive/reference/api/)
- [Development](https://geiserx.github.io/Telegram-Archive/development/) and the [Roadmap](https://geiserx.github.io/Telegram-Archive/roadmap/)
- [Useful tools & discounts](https://geiserx.github.io/Telegram-Archive/tools/)

Release notes are in the [changelog](https://github.com/GeiserX/Telegram-Archive/blob/main/docs/CHANGELOG.md). Open an [issue](https://github.com/GeiserX/Telegram-Archive/issues) for bugs and questions; the [troubleshooting page](https://geiserx.github.io/Telegram-Archive/operations/troubleshooting/#reporting-a-bug) says what to include. Report security problems through the [security policy](https://github.com/GeiserX/Telegram-Archive/blob/main/SECURITY.md), never in a public issue.

## Useful tools & discounts

If you are self-hosting Telegram Archive or keeping an off-site copy of your archive, these tools and discounts pair well with it:

- **[pCloud](https://partner.pcloud.com/r/159820)** — off-site encrypted cloud storage for your Telegram archives. Encrypt the copy before you upload it: it holds the Telegram session files.
- **[Hostinger VPS](https://www.hostinger.com/vps-hosting?REFERRALCODE=ZETQINFOOMAB)** — a Linux server to run the backup and the viewer with Docker; **up to 20% off** your first 12+ month plan (new customers) with code `ZETQINFOOMAB`.
- **[Railway](https://railway.com?referralCode=QfZlHJ)** — runs the containers as a managed service from Git or Docker; **$20 credit** when you upgrade to a paid plan.
- **[Unraid](https://unraid.net/pricing?via=b4de8c)** — NAS and Docker/VM OS to run the backup and the viewer on your own home server; both install from the Community Applications tab, as in [Run on Unraid](https://geiserx.github.io/Telegram-Archive/getting-started/unraid/).
- **[CashPilot](https://github.com/GeiserX/CashPilot)** — another project by the same author: a self-hosted dashboard that puts idle homelab hardware to work.
- More tools and discounts across GeiserX projects: **[geiserx.github.io/referrals](https://geiserx.github.io/referrals/)**.

<sub>Some links above may be affiliate links — if you use them, the author may earn a small commission at no extra cost to you, which helps keep Telegram Archive maintained. Direct support: [GitHub Sponsors](https://github.com/sponsors/geiserx) · [Buy Me a Coffee](https://www.buymeacoffee.com/geiser).</sub>

## License

[GPL-3.0-or-later](https://github.com/GeiserX/Telegram-Archive/blob/main/LICENSE). Built on [Telethon](https://github.com/LonamiWebs/Telethon).
The port was accelerated with `rust-anything`; its rules and migration notes are
in `docs/rust/RULES.md` and `docs/rust/MIGRATIONS.md`.
