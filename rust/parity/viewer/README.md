<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Viewer differential tests

Run from the repository root with Python 3.14 and the project's viewer and test dependencies, including Pillow, HTTPX, Uvicorn and websockets. The harness is test tooling only. The Rust executable runs independently.

```sh
python -m unittest rust.parity.viewer.test_driver
python -m rust.parity.viewer --self-check --inventory
python -m rust.parity.viewer --binary /absolute/path/to/viewer
python -m rust.parity.viewer --binary /absolute/path/to/viewer --full
```

The default **partial smoke** run requires every scheduled check to pass. Each scenario stops at its first failure and reports how many steps it skipped. Independent scenarios continue. Setup errors, process failures, unexpected status codes, differences and route drift exit nonzero. A successful self-check establishes that two isolated Python instances agree on these fixtures.

**Strict full** additionally requires a Rust candidate, discovery in both modes, successful operations and the required SQLite and PostgreSQL fixture matrix. It checks for admin denials, missing chat records and invalid updates separately. It currently exits nonzero even with a matching candidate. PostgreSQL and legacy fixtures are absent. OIDC and Web Push are disabled, so only their disabled responses are covered. Additional negative cases, provider flows, HTML export, thumbnail generation and browser checks remain outside this smoke suite. A shared 404 never counts as a successful operation.

## Process contract

The driver launches the supplied executable directly with no arguments, once per scenario, from the repository root. Use a trusted test build that binds only to `VIEWER_HOST` and `VIEWER_PORT` (loopback and a temporary port), honors the supplied environment and ignores local dotenv files. It should use `PARITY_EPOCH` (Unix seconds) as its test clock. Each side gets a fresh copy of the same SQLite database at `DATABASE_PATH`, its own `BACKUP_PATH` with media, `SESSION_DIR` and temporary home. The driver supplies synthetic login and signing values and local file existence checks for the two media actions. No existing service, external provider, user configuration or archive is needed.

The Python process fixes `time.time()` and the archive UTC timestamp helper. Monotonic time continues for timeouts. The generated archive has two private conversations with colliding numeric IDs, a retained deletion, an edit, a cached thumbnail, an avatar, an emoji, a pending file and a synthetic voice placeholder for enqueue tests. The restricted scenario creates and exchanges a scoped share, then checks download denial and revocation.

## Coverage and comparison

The Python app's live route table supplies 63 HTTP operations, one optional callback, one WebSocket, eight framework operations and two static mount verbs. The independent recipes in `scenarios.py` expand the mount over 23 files. Preflights, slash redirects, wrong methods and absent routes are extra probes. Use `--inventory` to print both tables. A new method or path requires an explicit recipe.

* HTTP requests use a common Host header and never follow redirects. Compare status, headers including repeated cookie fields, and response bodies. Ignore transport-specific Date, Server, Connection and Transfer-Encoding. HTTP header names are case-insensitive.
* JSON objects compare by key, preserving missing versus null, scalar types and array order. Other bodies compare by SHA-256, including static files served as non-JSON and media ranges. Archive IDs, times, cache validators and cookie attributes stay in the comparison.
* Each client reuses its own cookies. Generated session values are checked for shape and replaced by creation-order labels. Share values are checked for shape, labeled and reused on exchange. Created viewer and token IDs are compared and used in later paths.
* Each change cursor is opaque and varies per response. Check its alphabet and the link from next_cursor to the last event, then request the next page with each side's value. The event data stays intact.
* The socket exercise compares upgrade or refusal status, ordered JSON replies, six pushed event types and the session-revocation close code and reason. Upgrade negotiation headers are outside the comparison.
