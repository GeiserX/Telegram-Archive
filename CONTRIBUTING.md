# Contributing to Archive-TG

Send a pull request from your fork to `main` for v10. The 9.x line lives on
`release/9.x` and gets critical and security fixes only. Contributions use the [GPL-3.0-or-later license](LICENSE).

## Quick start

Install the newest stable Rust with Cargo, rustfmt and Clippy. You also need a C toolchain
and CMake. Install FFmpeg for playable demo media. From your fork, run these
commands in a clean shell without archive or database settings.

```sh
git clone https://github.com/YOUR_USERNAME/Archive-TG.git
cd Archive-TG
git switch -c fix/viewer-search
cd rust
cargo build --locked --bin telegram-archive --bin generate-dummy-db
cd ..
```

### Try the viewer without a Telegram account

Run from the repository root without a local `.env`. Use anonymous access
only for this disposable archive on loopback.

```sh
work=$(mktemp -d)
rust/target/debug/generate-dummy-db --data-dir "$work/sample"
BACKUP_PATH="$work/sample/backups" ALLOW_ANONYMOUS_VIEWER=true \
  VIEWER_HOST=127.0.0.1 VIEWER_PORT=8000 rust/target/debug/telegram-archive viewer
```

Open <http://127.0.0.1:8000/>. Stop the viewer with Ctrl+C.

### Run a backup

Create `$HOME/archive-tg-dev` as a private directory outside the checkout.
Put `TELEGRAM_API_ID`,
`TELEGRAM_API_HASH` and `TELEGRAM_PHONE` in a private `backup.env` there.
Keep the credentials and session files out of Git. Review the
[chat selection](docs/configuration/choosing-chats.md) before capture.

```sh
data="$HOME/archive-tg-dev"
cli=rust/target/debug/telegram-archive
"$cli" --env-file "$data/backup.env" --data-dir "$data" config check
"$cli" --env-file "$data/backup.env" --data-dir "$data" migrate
"$cli" --env-file "$data/backup.env" --data-dir "$data" auth
"$cli" --env-file "$data/backup.env" --data-dir "$data" backup
```

To browse that backup, set `VIEWER_USERNAME` and `VIEWER_PASSWORD` in a
separate `viewer.env` in the same directory. Give the viewer no Telegram secrets.

```sh
BACKUP_PATH="$data/backups" VIEWER_HOST=127.0.0.1 VIEWER_PORT=8000 \
  "$cli" --env-file "$data/viewer.env" viewer
```

## Project structure

- `rust/crates/ta-cli` runs commands. `ta-config` reads settings.
- `ta-telegram` handles sessions. `ta-capture` reads history. `ta-listener`
  handles live updates. `ta-backup` writes archive data. `ta-db` owns the schema.
- `ta-viewer` and `ta-viewer-*` serve the API and the page in
  `web/templates/index.html` and `web/static/`.
- `rust/parity/` checks search, upgrades and the browser demo.
  `rust/packaging/` builds wheels and release archives.

## Tests and lint

Add a regression test for each fix. Use synthetic data. Run Rust checks
from `rust/` and the Python checks from the repository root.
Install [uv](https://docs.astral.sh/uv/) and Node.js 24 for the latter.

```sh
cd rust
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --no-fail-fast
cd ..
uvx ruff@0.17.8 check .
uvx ruff@0.17.8 format --check .
uv run --no-project --python 3.14 --with pytest==9.2.0 --with httpx==0.29.0 --with websockets==16.1.1 \
  python -m pytest -q -rs --confcutdir=tests/repo web/tests tests/repo \
  rust/parity/upgrade/test_answers.py rust/parity/upgrade/test_images.py
uv run --no-project --python 3.14 python -m unittest -v rust.parity.upgrade.test_compose
```

The `test` job fails on skipped tests. See the [development guide](docs/development.md#tests)
for the rollback image, PostgreSQL and FFmpeg checks.

## Database changes

Preserve every observation. Store new state beside the old state.
Never log message content. Hide chat and topic IDs and titles by default.
Read the [archive and privacy rules](docs/development.md#two-rules-that-come-first)
before changing a write or removal path.

- Scope queries by account. Store marked chat IDs and UTC timestamps.
  Apply the same conversions on insert and update.
- Update the SQL and migration code in `rust/crates/ta-db/`.
  Keep revision `044` for 10.0.x. Cover existing archives at `044` too.
- Test fresh databases, upgrades and a second migration on SQLite and PostgreSQL.
  Follow the [database checklist](docs/development.md#database-changes).

## Pull requests

Use [Conventional Commits](https://www.conventionalcommits.org/) for commits
and the PR title. Describe the change, its tests and any upgrade steps.
State what it deletes, overwrites and forgets, in that order.

The required checks on `main` are `test`, `ruff`, `Analyze` and `build (strict)`.
Check the [other CI jobs](docs/development.md#branches-commits-and-pull-requests) too.

### Release notes for parallel changes

For each user-facing change or documentation update, add bullets without
headings to `changelog.d/<encoded-branch>.md`. Encode `%` as `%25` first,
then `/` as `%2F`. For example, `fix/viewer-search` gives `fix%2Fviewer-search.md`.

In the release PR, add a section `## [X.Y.Z] - YYYY-MM-DD` for the new version
to the [changelog](docs/CHANGELOG.md). Put it between the empty
`## [Unreleased]` and the previous release. Move the bullets there, add PR
numbers and remove the fragments in the same commit. Never add bullets to
the section of a released version. Before tagging, check that
`git ls-files 'changelog.d/*.md'` returns no files.

## Issues and security

Use the [issue forms](https://github.com/GeiserX/Archive-TG/issues/new/choose)
for bugs, questions and feature requests. Never publish personal information,
private conversations, secrets or deployment details. Report vulnerabilities
privately through the [security policy](SECURITY.md).
