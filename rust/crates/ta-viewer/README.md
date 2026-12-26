# Archive-TG viewer

The Rust executable serves the existing web interface, static files, service worker, API and WebSocket. It shares a database connection pool across health checks and route handlers.

## Try a disposable archive

Install FFmpeg, then run these commands from the repository root in a clean environment. Use a fresh directory to avoid editing an existing archive. Anonymous mode is for this isolated demo only.

```sh
work=$(mktemp -d)
cargo run --locked --manifest-path rust/Cargo.toml --bin generate-dummy-db -- --data-dir "$work/sample"
PYTHON_DOTENV_DISABLED=1 ALLOW_ANONYMOUS_VIEWER=true \
  BACKUP_PATH="$work/sample/backups" SESSION_DIR="$work/session" \
  VIEWER_HOST=127.0.0.1 VIEWER_PORT=8000 VIEWER_WEB_DIR=web \
  cargo run --locked --manifest-path rust/Cargo.toml --bin telegram-archive-viewer
```

Visit <http://127.0.0.1:8000/>. Stop the process with Ctrl+C. Remove the temporary demo directory once you finish. The [browser check](../../parity/browser/README.md) does this in Chrome.

## Configuration

- Set `VIEWER_WEB_DIR` to the directory containing `templates/index.html` and `static/` when launching outside the repository. A port of zero requests a free port. The process prints the bound address on stderr.
- `VIEWER_DEFAULT_THEME` and `VIEWER_CHAT_BACKGROUND` supply the theme and wallpaper. Put a custom wallpaper in `static/`.
- Set `MEDIA_OPEN_CMD` and `MEDIA_OPEN_PATH_CMD` only on a trusted workstation. These controls run local programs.
- `CORS_ORIGINS` accepts a comma-separated list. Any list containing `*` disables credentials. An explicit list without `*` enables them.
- Set `DATABASE_URL` to a SQLite or PostgreSQL URL, including the SQLAlchemy driver prefixes. Otherwise use `DB_TYPE` with the existing PostgreSQL connection settings or set `DATABASE_PATH` for SQLite. The viewer initializes empty SQLite databases. Use the backup migration command for existing archives.
- `GET /api/health` checks the archive. A failed chat count or five-second timeout returns 503. The local schema is available at `/openapi.json`.

## Adding routes

Mount protected routes inside the authentication middleware. Handlers must apply the authenticated principal's account and chat grants to every lookup. Register independently authenticated provider callbacks separately. Add new operations to `api/openapi.json`. If a response has times, booleans or Telegram ids that need conversion, also list its fields in `ta-viewer-shape/src/manifest.rs` and in `docs/rust-rewrite/API-10.md`. Then update the expected number of fields in the test `document_lists_exactly_the_manifest` in `ta-viewer-shape/src/tests.rs`.
