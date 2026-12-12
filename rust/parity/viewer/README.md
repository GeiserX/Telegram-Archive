<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Viewer differential tests

Run from the repository root with Python 3.14 and the project's viewer and test dependencies, including Pillow, HTTPX, Uvicorn and websockets. The harness is test tooling only. The Rust executable runs independently.

```sh
python -m unittest rust.parity.viewer.test_driver
python -m rust.parity.viewer --self-check --inventory
python -m rust.parity.viewer --binary /absolute/path/to/viewer
python -m rust.parity.viewer --self-check --full
python -m rust.parity.viewer --binary /absolute/path/to/viewer --full
python -m rust.parity.viewer.postgres_events --binary /absolute/path/to/viewer
```

The default **partial smoke** run requires every scheduled check to pass. Each scenario stops at its first failure and reports how many steps it skipped. Independent scenarios continue. Setup errors, process failures, unexpected status codes, differences and route drift exit nonzero. A successful self-check establishes that two isolated Python instances agree on these fixtures.

**Strict full** runs the smoke scenarios on both SQLite and PostgreSQL. Each backend also runs the browse scenario on an upgraded archive, denials for every admin operation, missing records for every chat-ref operation, invalid updates for every PUT, Web Push registration and an OIDC login. A shared 404 never counts as a successful operation. The gate requires successful operations, callback discovery in both modes, every required scenario on both databases and an external candidate. A clean `--self-check --full` therefore exits 1 with only `external Rust candidate` outstanding. An ordinary `--self-check` still runs just SQLite smoke and can exit 0.

Full runs require Alembic, psycopg2, asyncpg, cryptography and the viewer Web Push dependencies. Run as a non-root user with `initdb`, `pg_ctl`, `createdb` and `psql` on PATH. The event check writes two messages with notifications, rolls back a third write, inserts an unannounced history row and sends 50 edits in one transaction. Both viewers must deliver each committed message exactly once over the subscribed socket and skip both the rolled-back message and the quiet insert. The edit frames must arrive in commit order. The private cluster disables TCP and fsync, listens on a Unix socket inside the temporary run directory and stops on exit. The driver creates a short private path under `/tmp` to fit the OS socket length limit. The harness supplies its own connection settings. It never needs an existing database URL.

## Process contract

The driver launches the supplied executable directly with no arguments, once per scenario, from the repository root. Use a trusted test build that binds only to `VIEWER_HOST` and `VIEWER_PORT` (loopback and a temporary port), honors the supplied environment and ignores local dotenv files. It should use `PARITY_EPOCH` (Unix seconds) as its test clock. Each side gets a fresh copy of the same SQLite database at `DATABASE_PATH` or a separate PostgreSQL database cloned from a closed template at `DATABASE_URL` (with a socket directory in the `host` parameter), its own `BACKUP_PATH` with media, `SESSION_DIR` and temporary home. The driver supplies synthetic login and signing values and local file existence checks for the two media actions. No existing service, external provider, user configuration or archive is needed.

The Python process fixes `time.time()` and the archive UTC timestamp helper. Monotonic time continues for timeouts. The generated archive has two private conversations with colliding numeric IDs, a retained deletion, an edit, a cached thumbnail, an avatar, an emoji, a pending file and a synthetic voice placeholder for enqueue tests. The restricted scenario creates and exchanges a scoped share, then checks download denial and revocation.

The legacy fixture uses the real Alembic migrations to revision 022, inserts a chat, a message and its earlier version, then upgrades to head. It retains the original null version source and adds the second account and media for the same browse requests. This exercises reading upgraded data. The viewer does not run the migrations.

The OIDC case runs a temporary HTTPS provider on loopback. Both processes receive its temporary certificate in `SSL_CERT_FILE`. Discovery and the code exchange use real HTTP requests. The driver validates the authorization redirect and submits a synthetic one-use code directly to each callback. The callback must redirect to the root after exchange, and the resulting cookie must grant admin access. The Web Push case supplies one generated VAPID keypair to both processes and registers then removes a chat subscription. The numeric HTTPS endpoint needs no DNS lookup and receives no delivery requests. Live provider delivery, HTML export, thumbnail generation and browser checks remain outside this harness.

## Coverage and comparison

The Python app's live route table supplies 63 HTTP operations, one optional callback, one WebSocket, eight framework operations and two static mount verbs. The independent recipes in `scenarios.py` expand the mount over 23 files. Preflights, slash redirects, wrong methods and absent routes are extra probes. Use `--inventory` to print both tables. A new method or path requires an explicit recipe.

* HTTP requests use a common Host header and never follow redirects. Compare status, headers including repeated cookie fields, and response bodies. Ignore transport-specific Date, Server, Connection and Transfer-Encoding. HTTP header names are case-insensitive.
* JSON objects compare by key, preserving missing versus null, scalar types and array order. Other bodies compare by SHA-256, including static files served as non-JSON and media ranges. Archive IDs, times, cache validators and cookie attributes stay in the comparison.
* Each client reuses its own cookies. Generated session values are checked for shape and replaced by creation-order labels. Share values are checked for shape, labeled and reused on exchange. Created viewer and token IDs are compared and used in later paths.
* For OIDC, check the state cookie signature, encoding, expiry and random field shapes. Check the exact authorization URL against the cookie and PKCE challenge. Bind each generated state and code to its own callback. Compare the validated redirect by label and replace only generated cookie fields and their signature, retaining cookie attributes and the remaining signed bytes.
* Each change cursor is opaque and varies per response. Check its alphabet and the link from next_cursor to the last event, then request the next page with each side's value. The event data stays intact.
* The socket exercise compares upgrade or refusal status, ordered JSON replies, six pushed event types and the session-revocation close code and reason. Upgrade negotiation headers are outside the comparison.
