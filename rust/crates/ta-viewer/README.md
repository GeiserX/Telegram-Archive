# Telegram Archive viewer shell

Run the harness from the repository root with a clean environment and synthetic data.

```sh
VIEWER_HOST=127.0.0.1 VIEWER_PORT=8000 VIEWER_WEB_DIR=telegram_archive/web \
  cargo run --manifest-path rust/crates/ta-viewer/Cargo.toml --bin telegram-archive-viewer
```

The defaults match this command. Set `VIEWER_WEB_DIR` to the directory containing
`templates/index.html` and `static/` when launching the built executable from
another directory. Assets are read at request time. The static directory must
exist at startup to mount it. Port zero asks the OS for a free port. The process
prints the bound address on stderr.

This binary serves the public page, static files, root service worker, health
and framework documentation. Keep it on loopback during integration. The page
will encounter 404 responses for archive and authentication operations until
those handlers are installed. The documentation pages use the framework's
external script URLs, which the viewer CSP blocks. The local schema at
`/openapi.json` describes only the three shell operations.

- `VIEWER_DEFAULT_THEME` and `VIEWER_CHAT_BACKGROUND` supply the initial palette
  slug and bare wallpaper filename. Place a custom wallpaper in `static/`.
- Nonblank `MEDIA_OPEN_CMD` and `MEDIA_OPEN_PATH_CMD` advertise the two controls.
  The shell never runs commands.
- `CORS_ORIGINS` accepts a comma-separated list. The default `*` disables
  credentials. An explicit list enables them.
- Without a database setting, `GET /api/health` reports process health only.
  Set `DATABASE_URL` to a SQLAlchemy SQLite or PostgreSQL URL, including
  `sqlite+aiosqlite` or `postgresql+asyncpg`, to probe an existing fixture.
  With no URL, `DB_TYPE=postgresql` or `postgres` uses `POSTGRES_HOST`,
  `POSTGRES_PORT`, `POSTGRES_USER`, `POSTGRES_PASSWORD` and `POSTGRES_DB`.
  Otherwise, SQLite paths resolve in order from `DATABASE_PATH`, `DATABASE_DIR`,
  `DB_PATH`, or `BACKUP_PATH`. Directory settings use `telegram_backup.db`.
  The SQLite probe is read-only. A failed chat count or five-second timeout
  returns 503. The shell does no schema creation or migration.

For integration, pass a configured `ViewerConfig` and a state-bound Axum
`Router` to `ta_viewer::router`. Supply an existing SQLx pool with
`DatabaseProbe::Sqlite` or `DatabaseProbe::Postgres` to share connections.
Additional routes must enforce their own access controls. Use `ViewerError`
for unexpected failures and database outages. Add new operations to the
schema when integrating their routes.

Run `cargo test --manifest-path rust/crates/ta-viewer/Cargo.toml` for in-process
HTTP tests against synthetic fixtures and the repository's public assets.
