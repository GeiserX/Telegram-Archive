# Development

This page explains how to send a change to Archive-TG: the two project rules, local setup, and what a pull request needs before it can merge. The project is licensed GPL-3.0-or-later, and by contributing you agree to license your work under it. Changes arrive as pull requests against `main` from a fork.

## Two rules that come first

!!! warning "The archive rule"
    Archive-TG is an archive. Nothing it has captured is deleted or overwritten. New state is recorded beside the old state, as a new row, a new column or a new file, and the viewer decides what to show.

    - Edited messages keep their earlier versions. Deleted messages stay in soft mode. Removed reactions, old avatars and every avatar change are kept.
    - Chat and user metadata, such as titles, usernames and participant counts, still overwrite in place. This is known debt. New code must not copy it.
    - The only removals are the ones an operator turns on:
        - `DELETION_MODE=hard`. The default is `soft`.
        - `EXCLUDE_DELETE_EXISTING`
        - `SKIP_MEDIA_DELETE_EXISTING`
        - `YOUTUBE_VIDEOS_DELETE_EXISTING`
        - `VERIFY_MEDIA`, which replaces a corrupted file with a fresh copy of the same media.
    - A new or wider removal needs three things: a setting that defaults to keeping data, a row on the [environment variables page](reference/environment-variables.md) that says it deletes, and explicit approval from the maintainer in the pull request.

    Reviews state what a pull request deletes, what it overwrites and what it forgets, in that order.

!!! danger "The privacy rule"
    Issues, pull requests, commits, review comments, docs and tests are all public.

    - Never name a person. Say "account 1" or "the second account".
    - Never describe a real deployment: no account labels, chat titles or ids, message or chat counts, hostnames, ports, domains or paths.
    - Never quote a private conversation, not even a short excerpt. Describe the problem in the project's own terms.
    - Fake data in tests and docs must look fake, such as `Account A` or `+1 555 0100`.

    If a detail was pushed by mistake, remove it from every place it reached at once: edit the pull request body or comment, rewrite the commit on an unmerged branch, or fix the file in a follow-up commit. If it already reached `main`, tell the maintainer.

## Set up a checkout

The 10.x program is written in Rust and lives in `rust/`. The web interface in `telegram_archive/web/` is shared: the Rust viewer serves the same files. The Python code in `telegram_archive/` is the 9.x program. On `main` it stays as the reference that the comparison tests check 10.x against.

A fork keeps its name when the upstream repository is renamed. If your fork is still called `Telegram-Archive`, use that name in the commands below, or rename the fork first.

```bash
git clone https://github.com/YOUR_USERNAME/Archive-TG.git
cd Archive-TG
```

New features and fixes for 10.x go into the Rust workspace, or into `telegram_archive/web/` for the interface. A critical or security fix for 9.x goes to the `release/9.x` branch, as the [security policy](https://github.com/GeiserX/Archive-TG/blob/main/SECURITY.md) says.

## Rust: the 10.x program { #rust }

You need:

- The newest stable Rust, with `clippy` and `rustfmt`. The repository pins no version, and CI installs the newest stable release on every run. Run `rustup update stable` when CI reports a lint that you do not see.
- CMake and a C compiler, for the libraries that the build compiles.
- `ffmpeg` and `ffprobe` on the `PATH`, for the media tests and the demo archive.

### Build and run

Run these commands from the root of the repository. They make a demo archive with invented chats and open it in the viewer. They need no Telegram account.

```bash
cargo build --locked --manifest-path rust/Cargo.toml --bin telegram-archive --bin generate-dummy-db
rust/target/debug/generate-dummy-db --data-dir ./demo-data
BACKUP_PATH="$PWD/demo-data/backups" VIEWER_HOST=127.0.0.1 VIEWER_PORT=8000 \
  VIEWER_USERNAME=admin VIEWER_PASSWORD='choose-a-long-password' \
  VIEWER_WEB_DIR="$PWD/telegram_archive/web" \
  rust/target/debug/telegram-archive viewer
```

Open <http://127.0.0.1:8000/> and sign in. Stop the viewer with Ctrl+C. The program is the same one that the packages install as `archive-tg`.

To back up a real account, copy `.env.example` to `.env`, fill in the Telegram API credentials and use a data folder of its own. The program reads `.env` from the current directory.

```bash
rust/target/debug/telegram-archive --data-dir ./data migrate
rust/target/debug/telegram-archive --data-dir ./data auth
rust/target/debug/telegram-archive --data-dir ./data backup
```

### Test and lint { #rust-tests }

CI runs these commands on Linux. Run them in the `rust` folder before you open a pull request:

```bash
cd rust
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --no-fail-fast
```

The database and media tests need PostgreSQL. `ci/integration.sh` starts a private server that listens only on a local socket, runs the tests and removes it. It needs `initdb` and `pg_ctl` on the `PATH`.

```bash
bash ci/integration.sh
cd ..
```

A second CI job checks, lints and tests the workspace on Windows. The [workspace README](https://github.com/GeiserX/Archive-TG/blob/main/rust/README.md) describes the comparison of search queries with Python.

Commit `rust/Cargo.lock` when a dependency changes. CI and the published 10.x images build with `--locked`, so they use the versions in that file. The images hold the native program and no Python.

## Python: 9.x and the comparison tests { #python }

You need [uv](https://docs.astral.sh/uv/) and Python 3.14 or newer. The Python tests are required on every pull request, so set this up also when you change only the viewer's web files or the docs.

```bash
uv sync --locked --extra dev
source .venv/bin/activate
pre-commit install
cp .env.example .env
```

`uv sync --locked` creates `.venv` from the committed `uv.lock`. CI and the published 9.x images install from the same lockfile, so your checkout runs the same dependency versions. Fill in the Telegram API credentials in `.env` only when you test the backup against Telegram. The test suite does not need them.

The `dev` extra adds these tools:

| Tool | Version | Used for |
| --- | --- | --- |
| pytest | 9.0 or newer | The test suite, which needs the built-in `subtests` fixture |
| pytest-asyncio | 0.26.0 or newer | Async tests, with `asyncio_mode = auto` |
| pytest-cov | 7.1.0 or newer | Coverage reports |
| ruff | 0.17.8, pinned | Linting and formatting |
| pre-commit | 4.5.1 or newer | The commit hooks |

When you add a runtime dependency, add it to `[project] dependencies` in `pyproject.toml` and run `uv lock`. If the viewer needs it too, add the same requirement string, character for character, to the `viewer-runtime` dependency group. That group is the only set installed into the 9.x viewer image, and a test fails when its entries drift from the main list.

New Python code goes in the `telegram_archive` package. `src/` is the package's old name. The Docker images keep it so older compose files still work. It is not in the wheel. Put nothing new there.

### Run 9.x from a checkout

Run the backup with a local data directory. Migrate first, then log in, then start a backup:

```bash
python -m telegram_archive --data-dir ./data migrate
python -m telegram_archive --data-dir ./data auth
python -m telegram_archive --data-dir ./data backup
```

Use `schedule` instead of `backup` to run on the cron schedule. Without `--data-dir` or `BACKUP_PATH`, the commands use `/data`. Settings already exported in the shell win over the `.env` file at the repository root. `config check` and the viewer do not read `--data-dir`, so set `BACKUP_PATH` to the same folder for them.

The viewer is a separate process:

```bash
export BACKUP_PATH="$PWD/data/backups"
export VIEWER_USERNAME=admin
export VIEWER_PASSWORD='choose-a-long-password'
uvicorn telegram_archive.web.main:app --host 127.0.0.1 --port 8000
```

Without `VIEWER_USERNAME` and `VIEWER_PASSWORD`, every request that needs a login gets a 503. On SQLite, set `VIEWER_PORT=8000` for the backup process too, or live updates go to port 8080 and never reach this viewer.

[Install from PyPI](getting-started/pip.md) explains the order of the first commands and the data directory layout in more detail.

### Tests

```bash
# Everything
python -m pytest tests/ -v

# With coverage
python -m pytest tests/ --cov=telegram_archive --cov-report=term-missing

# One file
python -m pytest tests/test_db_adapter.py -v
```

Add a test with every change. A bug fix gets a test that fails without the fix. New database operations get tests for the data types they store.

#### SQLite and PostgreSQL

Tests that use the `real_db` or `real_adapter` fixture run twice, once on a throwaway SQLite file and once on PostgreSQL. Use those fixtures for new database tests; a mocked manager never compiles the SQL. Without a PostgreSQL server, the PostgreSQL leg is skipped with `no PostgreSQL server reachable`. That is fine for a quick local run, but CI fails the job when that message appears.

To run the PostgreSQL leg, start a server and point `TEST_POSTGRES_URL` at it:

```bash
docker run --rm -d --name telegram-archive-test-pg \
  -e POSTGRES_USER=telegram \
  -e POSTGRES_PASSWORD=not-a-secret \
  -p 127.0.0.1:5432:5432 \
  postgres:18-alpine

export TEST_POSTGRES_URL=postgresql://telegram:not-a-secret@localhost:5432/postgres
python -m pytest tests/ -v
```

The suite connects to the server in that URL but never touches the database named in it. It creates its own databases on that server, `telegram_archive_pytest` and a few more whose names start with `telegram_archive_`, and rebuilds each one's `public` schema on every run. The user in the URL therefore needs permission to create databases.

Use `TEST_POSTGRES_URL`, not `DATABASE_URL`. When `TEST_POSTGRES_URL` is unset, the suite falls back to `DATABASE_URL`. That variable also points the application at an archive. Exporting it therefore repoints every test that builds a database manager without its own settings.

#### ffmpeg

The tests for video thumbnails and the transcription audio check need `ffmpeg` and `ffprobe` on the `PATH`. Without them those tests are skipped locally. CI installs ffmpeg and fails the job if they are skipped.

#### Coverage

Codecov checks coverage on every pull request. The project target is 90% with a 2% threshold, and the patch target is 90% with a 5% threshold. Codecov does not count the tests themselves.

### Lint and format

[Ruff](https://docs.astral.sh/ruff/) does both. The line length is 120, the target is Python 3.14, and strings use double quotes.

```bash
ruff check .           # lint
ruff check --fix .     # lint and fix what Ruff can
ruff format --check .  # check formatting
ruff format .          # format
```

CI runs the Ruff version from `uv.lock`. Run Ruff from the `.venv` so you get the same version.

The pre-commit hooks run on every commit once you have run `pre-commit install`. To run them on the whole tree, as CI does:

```bash
pre-commit run --all-files
```

The hooks:

- check YAML and TOML syntax
- make every file end with one newline and strip trailing whitespace
- block merge-conflict markers and files over 500 KB
- run `ruff --fix` and `ruff format`

None of the fixing hooks touch `telegram_archive/web/static/vendor/`. Those vendored files are checked against a sha256 manifest, and any edit breaks it. A vendored file with no licence header ships its licence notice beside it, recorded in the manifest like the file itself: lottie-web's MIT notice is `lottie-web-5.13.0.LICENSE.md`. The Ruff hook version in `.pre-commit-config.yaml` can lag behind the Ruff pin in `pyproject.toml`. When they differ, the version the `ruff` CI job runs is the one that counts. When you change the Ruff pin, change the hook version to match.

### Database changes

10.0.x keeps the schema at revision 044. A schema change therefore cannot go into a 10.0.x release. In the Python code, a schema change needs an Alembic migration. Create it from the checkout:

```bash
alembic -c telegram_archive/alembic.ini revision --rev-id 045 -m "add something"
python -m telegram_archive --data-dir ./data migrate
```

`migrate` runs `alembic upgrade head` against the `./data` directory from the earlier section. A bare `alembic upgrade head` reads `BACKUP_PATH` from `.env`, which points at `/data/backups`.

Alembic puts the time of day in the new file's name. Rename the file to the pattern the existing revisions use, such as `YYYYMMDD_045_add_something.py`.

Revision ids are three-digit numbers in sequence, so pass the next one with `--rev-id` instead of taking the random id Alembic would generate. A new migration must also run safely on a database whose schema already has its change, because some databases are built without migration history. Guard each step by inspecting the table first. See [Migrations](configuration/database.md#migrations) for how the images run them.

Every change to database code follows these rules:

- Every `chat_id` uses the marked format, through `_get_marked_id()`.
- Every datetime passes through `_strip_tz()` before a database operation.
- INSERT and UPDATE handle the same fields in the same way.
- Tests for data type handling go in `tests/test_db_adapter.py`.

A data fix that cannot be a migration goes in `scripts/` as a data migration script.

## Build the docs locally

The site is built with [Zensical](https://zensical.org/) and published at <https://geiserx.github.io/Archive-TG>.

```bash
pip install -r docs/requirements-docs.txt
python -m zensical serve                    # live preview at http://localhost:8000
python -m zensical build --clean --strict   # what CI runs, then:
python -I .github/scripts/site-check.py site
```

The strict build fails on a broken link, a missing anchor or a missing snippet include. `site-check.py` fails on what the build lets through: a page in no nav entry, a nav entry for a missing file, a missing image, a link rooted at `/`, a raw `<title>` tag in a page and a list item that Markdown left as text.

- Every new page needs an entry in the `nav` list of `zensical.toml`.
- Zensical builds every Markdown file under `docs/`. A file that must not become a page goes in `exclude_docs`.
- Link between pages with relative paths, such as `[Upgrading](operations/upgrading.md)` from this page.
- Every page has an edit link that opens the file on GitHub.

Every pull request runs the strict build and the site check. A merge to `main` that touches `docs/`, `zensical.toml` or `docker-compose.yml` publishes the site.

## Branches, commits and pull requests

Branch from `main` and name the branch by its kind of change:

| Prefix | For |
| --- | --- |
| `feat/` | New features |
| `fix/` | Bug fixes |
| `docs/` | Documentation |
| `refactor/` | Code changes that keep behavior |
| `test/` | Tests only |

Commits follow [Conventional Commits](https://www.conventionalcommits.org/), in the form `type(scope): description`. The types are `feat`, `fix`, `docs`, `style`, `refactor`, `test`, `chore` and `ci`. For example:

```text
fix(backup): handle timezone-aware datetimes in updates
```

Pull requests are squash-merged, so the pull request title becomes the commit on `main`, with the pull request number added. Write the title as a Conventional Commit that says why the change matters.

The pull request template asks for:

| Section | What to write |
| --- | --- |
| Summary | The change in one or two bullets |
| Type of change | Bug fix, feature, breaking change, documentation, or infrastructure and CI |
| Database changes | An Alembic migration, a data migration script in `scripts/`, or none |
| Data consistency checklist | The database rules above |
| Testing | pytest, `ruff check`, `ruff format --check`, and a manual test |
| Security checklist | No committed secrets, validated input, checked authentication and authorization |
| Deployment notes | Anything an operator must do, such as an image rebuild |

These four checks are required on `main`. They run on every pull request, whatever it touches:

| Check | What it runs |
| --- | --- |
| Tests: `test` | The full Python suite on Python 3.14 with coverage, PostgreSQL 18 and ffmpeg. See [Tests](#tests) for the skip rules. |
| Lint: `ruff` | `ruff check .` and `ruff format --check .` |
| CodeQL: `Analyze` | Static analysis of the Python package |
| Docs: `build (strict)` | The [strict docs build](#build-the-docs-locally) and the site check |

These checks run on every pull request too. GitHub does not block a merge on them, but fix a red one:

| Check | What it runs |
| --- | --- |
| Rust: `Rust workspace` | The commands in [Test and lint](#rust-tests), the PostgreSQL and FFmpeg tests, and the comparison of search queries with Python |
| Rust: `Windows build` | Check, tests and Clippy on Windows |
| Archive parity: `Archive comparisons and browser checks` | Compares 10.x with the Python program on the same archives, and opens the viewer in a browser |
| Upgrade from released images: `Every released image upgrades` | Opens archives made by older released images with 10.x |
| Lint: `pre-commit` | Every hook on every file, so a pull request from a fork cannot skip them |
| CodeQL: `Analyze JavaScript` | Static analysis of the viewer's script blocks and service worker |
| Package: `Python rollback package: wheel` | Builds the Python sdist and wheel, runs `twine check --strict`, then installs the wheel in a clean environment and uses it |

Some pull requests start more checks, for example builds of the images or the native wheels when their files change.

## Issues and security

Open an issue with one of the three forms: Bug report, Feature request or Question. The repository does not accept blank issues. The bug report form asks for:

- the version
- how you deploy
- SQLite or PostgreSQL
- what happened
- what you expected
- steps to reproduce
- logs
- your environment

Remove names, chat titles and deployment details from logs before you paste them, as the privacy rule says.

Before you request a feature, check the [roadmap](roadmap/index.md).

Never report a security problem in a public issue. Use [GitHub Security Advisories](https://github.com/GeiserX/Archive-TG/security/advisories/new), or the email address in the [security policy](https://github.com/GeiserX/Archive-TG/blob/main/SECURITY.md). 10.x gets every fix. 9.x gets critical and security fixes only. Versions below 9 are unsupported.
