# Rust-only migration report

Date: 2026-12-09

## Metadata

| Item | Value |
|---|---|
| Worktree | `/home/hsy/.local/share/opencode/worktree/95311e/rust-only-v1` |
| Branch | `rust-only-v1` |
| Base | `main@99e9f21` |
| Python final tag | `python-final-9.13.0` (annotated; tag object `48587b3`, source commit `99e9f21`) |
| Checkpoint commit | `ae05ae4` — `checkpoint: current rust port before rust-only restructure` |
| Final commit | branch tip of `rust-only-v1` (the commit containing this report) |
| Layout | Option B: Rust crate flattened to the repository root |

The worktree was created independently and no file outside it was modified. The
main worktree, production containers, compose project, database and `tmp/`
fixtures were not touched. Nothing was pushed, deployed or loaded to the NAS.

## Target layout

```text
Cargo.toml / Cargo.lock    Rust crate, package telegram-archive 9.13.0
src/                      Rust implementation (was rust/src)
tests/                    Rust integration tests + replay evidence
tests/app-cases/          was rust/app-cases (28 CLI cases)
tests/http-cases/         was rust/app-cases-http (37 HTTP cases)
tests/browser/            was tests_browser (Playwright smoke)
web/                      templates/ + static/ extracted from telegram_archive/web
scripts/                  shell + SQL helpers
docs/rust/                Rust notes (was rust/*.md, content preserved)
docs/rust/historical/     Python-dependent parity scripts and port evidence
Dockerfile                independent Rust image (was Dockerfile.rust)
docker-compose.yml        Rust backup + viewer services
```

## Moves

- `rust/Cargo.toml`, `rust/Cargo.lock`, `rust/src/`, `rust/tests/` → repository root.
- `telegram_archive/web/templates/` → `web/templates/`.
- `telegram_archive/web/static/` → `web/static/` (including
  `static/export/style.css`, `static/i18n/`, wallpapers and viewer assets).
- `rust/app-cases/` → `tests/app-cases/`.
- `rust/app-cases-http/` → `tests/http-cases/`.
- `tests_browser/` → `tests/browser/`; `node_modules` excluded.
- `rust/scripts/` kept as root `scripts/`:
  - executable: `cutover.sh`, `healthcheck.sh`, `http-replay.sh`,
    `replay-cli.sh` (new), `replay-viewer.sh`, `release.sh` (rewritten for Rust).
  - SQL: `fix_reactions_sequence.sql`, `migrate_to_marked_ids.sql`,
    `migrate_to_marked_ids_sqlite.sql`.
- Python-dependent evidence moved, non-executable, under
  `docs/rust/historical/`: `bench-viewer.sh`, `cli-parity.sh`,
  `db-http-parity.sh`, `live-telegram-acceptance.sh`,
  `original-data-acceptance.sh`, `pg-parity.sh`, `realtime-pg-test.sh`,
  `run-parity.sh`.
- `rust/message-utils-rs/` (PyO3 gate crate) archived under
  `docs/rust/historical/message-utils-rs/` with its cases and report; it is not
  part of the root build.
- `rust/*.md` → `docs/rust/`; the root `README.md` is a new Rust-only README.

## Deletions

Measured against the Python tag: **353 tracked `.py` files** at
`python-final-9.13.0`, **0** now.

- `telegram_archive/` (runtime, web Python, db, alembic, transcription,
  listener, scheduler, `__pycache__`).
- `telegram_archive/alembic/`, `telegram_archive/alembic.ini` (schema frozen at
  044; SQL snapshots kept in `src/db/sql/`).
- `tests/` Python suite (242 files) — replaced by the Rust integration tests.
- `src/` legacy Python package — replaced by Rust `src/`.
- `telegram-archive` Python launcher.
- `scripts/*.py` (13 maintenance scripts), `scripts/entrypoint.sh`,
  `scripts/healthcheck_backup.py`, `scripts/healthcheck_viewer.py`.
- `tests_rust/` Python pytest shim.
- `pyproject.toml`, `uv.lock`, `requirements.txt`, `MANIFEST.in`,
  `.pre-commit-config.yaml`, `.coverage`, `codecov.yml`, `zensical.toml`,
  `overrides/`, `docs/requirements-docs.txt`, `docs/design/rig/logo-sheet.py`.
- `Dockerfile`, `Dockerfile.viewer`, `Dockerfile.rust` (replaced by the new
  root `Dockerfile`).
- Python CI: `tests.yml`, `package.yml`, `docker-publish.yml`,
  `docker-publish-dev.yml`, `docker-publish-viewer.yml`, `docs.yml`, `lint.yml`,
  `codeql.yml`, `.github/scripts/*.py`, `.github/scripts/package_smoke.sh`,
  and the PyPI job in `release.yml`.
- `rust/scripts/export-parity.py`, `rust/scripts/parity.py`.
- `init_auth.sh` / `init_auth.bat` were kept but rewritten to call the Rust
  `auth` subcommand through `docker compose run --rm telegram-backup auth`.

Retained: `LICENSE`, `SECURITY.md`, `CITATION.cff`, `CONTRIBUTING.md` (updated
to Rust commands), `AGENTS.md`, `.beads/`, `.editorconfig`, all `docs/`
Markdown, `shellcheck.yml`, `stale.yml`, `dockerhub-description.yml`,
`release.yml` (GitHub release only).

## Code and path changes

- `src/html_export.rs`: `include_bytes!("../web/static/export/style.css")`.
- `src/util.rs::assets_dir()`: candidates `web`, `/app/web`, `../web`, then
  compatibility fallbacks `/app/telegram_archive/web` and
  `telegram_archive/web`; final fallback `web`.
- `tests/browser/smoke.mjs`: repository root is now `tests/browser/../..`, the
  binary is `target/release/telegram-archive`, and `SMOKE_BINARY` can override it.
- `scripts/replay-viewer.sh`: `TA_ASSETS_DIR=$ROOT/web`,
  `$ROOT/target/debug/telegram-archive`.
- `scripts/http-replay.sh`: copies `tests/http-cases`, passes an absolute
  `BACKUP_PATH` so the harness can run from a scratch directory.
- `scripts/replay-cli.sh`: new adapter; rust-anything expects
  `<repo>/rust/app-cases`, so it creates a temporary workspace with a symlink to
  `tests/app-cases` (no `rust/` source tree is reintroduced).
- `.github/workflows/rust.yml` → `ci.yml`: root working directory, paths
  `Cargo.toml`, `Cargo.lock`, `src/**`, `tests/**`, `web/**`, `scripts/**`,
  `Dockerfile`; Python/PostgreSQL parity steps removed.
- `.gitignore` / `.dockerignore`: root `target/`, `tmp/`, `.worktrees/`,
  `tests/browser/node_modules/`, build and fixture paths.
- `docker-compose.yml`: one Rust image
  `telegram-archive-rust:9.13.0-rust-only-local`, backup runs `schedule`, viewer
  runs `viewer --host 0.0.0.0 --port 8000`; same `/data` volumes and env allowlist.

## Verification

Native, in the worktree root (build artifacts kept outside the repository in
`/tmp/opencode/rust-only-target`):

| Check | Result |
|---|---|
| `cargo fmt --check` | pass |
| `cargo clippy --all-targets -- -D warnings` | pass |
| `cargo test --lib` | **121 passed**, 0 failed |
| `cargo build --release --bin telegram-archive` | pass, binary 26,199,304 bytes, reports `9.13.0` |
| `find . -path ./.git -prune -o -name '*.py' -print` | **empty** (353 → 0) |
| `docker compose config` | valid |

Viewer against a private copy of the align fixture (`tmp/align-data/backups`,
port 8941, `TA_ASSETS_DIR=$PWD/web`):

| Check | Result |
|---|---|
| `GET /api/health` | `{"status":"ok","database":"connected"}` |
| `GET /` | **1,509,079 bytes** |
| photo Range `bytes=0-99` | `206`, 100 bytes, `image/jpeg` |
| voice Range `bytes=0-99` | `206`, 100 bytes, `audio/ogg` |
| `node tests/browser/smoke.mjs` | **10/10** (login, chat list, search, messages, scroll, photo lightbox, voice player, export, clean console/network) |

Recorded replay after the move:

| Replay | Result |
|---|---|
| CLI cases, full 28-case set | **28/28** via `scripts/replay-cli.sh` (needs the uncommitted `tmp/` fixtures) |
| HTTP cases | **34/37**, 3 known differences: `01-index` (web template has newer uncommitted zoom-control CSS than the recorded Python case), `10-api-status.database.size_bytes` and `18-api-admin-audit.logs.length` (the main fixture has grown / accumulated audit rows since recording; expected was 0 logs) |

Historical pre-deletion evidence (recorded in
`tmp/orchestrator/integration-checklist.md`, not rerun here because Python was
removed): CLI 28/28, HTTP 37/37, cli-parity 27/27, SQLite/PostgreSQL parity OK,
HTML export 6/6, browser smoke 10/10.

### Docker

The intended root `Dockerfile` (`rust:1.97-bookworm` builder,
`debian:bookworm-slim` runtime, `ca-certificates` + `ffmpeg` + `media-types`,
`COPY web /app/web`) could **not** be built in this sandbox: there is no
external network, so both `apt-get update` and crates.io access fail
(`Failed to fetch http://deb.debian.org/...`, `Could not resolve host:
index.crates.io`). This is an environment limit, not a Dockerfile error. The
runtime change was validated with a network-free packaging-only image
(`telegram-archive-rust:9.13.0-rustonly-local-test`, `debian:trixie-slim`,
no apt packages, native release binary + `web/`):

- `/usr/local/bin/telegram-archive --version` → `telegram-archive 9.13.0`
- `/app/web/templates/index.html` and `/app/web/static/export/style.css` present
- container health `ok`, `/` 1,509,079 bytes, photo/voice Range `206`

The repository Dockerfile was not pushed or loaded anywhere.

## Merge with the performance branch

`PERF_MERGE_REQUIRED: main rust/src changes`

The other agent is editing the main worktree's untracked `rust/src`. This
branch contains a point-in-time snapshot of that work (checkpoint `ae05ae4`,
copied around 2026-12-09 10:57; `cargo check` passed at that moment). The
orchestrator must take the **final** performance source and place it at the
flattened paths:

| Main worktree (performance) | Rust-only worktree |
|---|---|
| `rust/src/**` | `src/**` |
| `rust/tests/*.rs` | `tests/*.rs` |
| `rust/Cargo.toml`, `rust/Cargo.lock` | root `Cargo.toml`, `Cargo.lock` |
| `tests_browser/**` (if changed) | `tests/browser/**` |

Important when merging:

1. There is no `rust/` directory anymore. Do not copy/merge into `rust/src`.
2. Keep `src/html_export.rs` using
   `include_bytes!("../web/static/export/style.css")`; a performance edit that
   reintroduces the old `../../telegram_archive/web/...` path will not compile.
3. Keep `src/util.rs::assets_dir()` pointing at `web` / `/app/web` first.
4. Performance changes to `src/web/**` (the snapshot includes
   `media_routes.rs`, `state.rs`, `public.rs` edits) should overwrite the
   flattened files directly.
5. Do not restore `rust/scripts`; Python parity scripts are archived and
   non-executable under `docs/rust/historical/`.
6. The message-utils PyO3 gate crate is archived, not in the Cargo workspace;
   nothing in the root build depends on Python.

## Not done / risks

- **Final Docker image build** needs a networked host (apt + crates.io). CI
  builds/tests the source but does not build or publish an image; the image
  publishing workflows were removed with the Python packaging chain.
- **HTTP replay evidence drift**: the recorded cases predate the current
  uncommitted viewer template (zoom controls) and were recorded on a pristine
  DB; post-flatten replay is 34/37 for that reason. CLI 28/28 is clean. The
  historical 37/37 result remains the pre-deletion evidence.
- **`src/help.txt`** still mentions `python -m telegram_archive` and pip in its
  local-development/Docker examples. It was left untouched so the recorded
  help replay cases stay comparable; this is a follow-up product-copy cleanup.
- `scripts/healthcheck.sh` still uses host `python3` for its optional SQLite
  media scan (no `.py` files remain). It can be ported to the Rust CLI later.
- `docs/` Markdown was intentionally not rewritten; some pages still describe
  Python setup, Alembic or deleted paths.
- Schema is frozen at Alembic `044`; `src/db/sql/schema.sqlite.sql` and
  `schema.postgres.sql` are unchanged. Future schema work needs a Rust-owned
  migration.
- `dockerhub-description.yml` still lists the old viewer image repository;
  harmless, but should be updated when a new image registry target exists.
- No commit was made to `main`, no push, no deployment, no NAS image load, no
  database or production container change.

## Performance merge (2026-12-09)

The performance agent's final viewer changes were merged into the flattened
branch after the migration commit:

- `src/web/public.rs` — two-stage chat search, merged stats scan, cached index
  render and pre-gzip; includes the final `Compression::fast` and `q=` parser
  fixes and the new tests.
- `src/web/state.rs`, `src/web/media_routes.rs`, `Cargo.toml`, `Cargo.lock`
  were already present from the migration checkpoint (they matched the final
  performance source).
- `scripts/replay-viewer.sh` now honours `RUST_BIN` so replay can run from a
  private target directory.
- `tests/http-cases/http/01-index.body` regenerated from the flattened
  `web/templates/index.html`: **1,509,079 bytes**.
- `src/html_export.rs` and `src/util.rs` keep the flattened `web/` /
  `/app/web` paths from the Rust-only branch.

Measured after merge:

| Check | Result |
|---|---|
| `cargo test --lib` | **123 passed** |
| browser smoke | **10/10** |
| `GET /` | **1,509,079 bytes** |
| `GET /` with gzip | **435,324 bytes**, `content-encoding: gzip` |
| HTTP replay | **35/37**; remaining two are fixture drift: `10-api-status.database.size_bytes` (438272 recorded vs 446464 current, audit rows grew the DB) and `18-api-admin-audit.logs` (recorded empty, fixture has 9 login audit rows). The pre-deletion 37/37 remains historical evidence. |
| CLI replay | **28/28** (from the Rust-only validation before this merge) |

Final Docker image build is still a networking/host step; the root Dockerfile
is standalone Rust + Debian and must be built on a host with apt/crates.io
access. Do not deploy this branch image until it is built and smoke-tested.

## Final local staging image (2026-12-09)

Built from the flattened branch with mirror overrides for this network:

```bash
docker build --network host \
  --build-arg DEBIAN_MIRROR=http://mirrors.ustc.edu.cn/debian \
  --build-arg DEBIAN_SECURITY_MIRROR=http://mirrors.ustc.edu.cn/debian-security \
  --build-arg CARGO_REGISTRY=https://rsproxy.cn/index/ \
  -t telegram-archive-rust:9.13.0-rust8-test .
```

| Check | Result |
|---|---|
| image | `telegram-archive-rust:9.13.0-rust8-test` (`b78d38b1efd2`) |
| binary | `/usr/local/bin/telegram-archive` `8a740da1…`, reports `9.13.0` |
| Python | `command -v python3` → **NO_PYTHON** |
| ffmpeg | `/usr/bin/ffmpeg` present; `media-types` installed |
| `/app/web/templates/index.html` | 1,509,144 bytes |
| container health | `{"status":"ok","database":"connected"}` |
| `GET /` | 1,509,079 bytes |
| gzip `/` | 435,324 bytes, `content-encoding: gzip` |
| photo Range | **206**, 100 bytes |
| idle container RSS | ~14.3 MiB |

Image was built and tested locally only; **not pushed, not loaded to NAS, not deployed**. The default Dockerfile still uses upstream Debian/crates.io; the mirror build args are optional for restricted networks.
