# Browser smoke test (Rust viewer + existing Vue frontend)

`smoke.mjs` drives the **real** frontend in a real Chromium via Playwright and
runs it against the Rust viewer. It proves more than the API JSON tests: the
login form, chat list, message rendering, scroll/pagination, cross-chat search,
photo lightbox, voice player, and Export chat JSON all have to work in the
browser, and any console error / failed request / unexpected 4xx/5xx fails the
run.

## Prerequisites

- Node.js 24 and npm.
- The Rust viewer binary already built (the test never rebuilds it):
  `rust/target/release/telegram-archive`
- A fixture archive. The default for the fast run is
  `tmp/align-data/backups` (small, 3 chats, valid photo + voice media).
- Playwright's Chromium. This repo's cache has revision **1243**, which matches
  **playwright 1.63.0** (pinned in `package.json`). Install the npm package:
  ```bash
  cd tests_browser
  npm install
  ```
  If `~/.cache/ms-playwright/chromium-1243` is missing and the network is
  available, download it with:
  ```bash
  npx playwright install chromium
  ```
  With no network, use any Playwright version whose cached Chromium revision is
  present; keep `package.json` in sync with that version.

## Run it

From the repository root:

```bash
node tests_browser/smoke.mjs
```

or:

```bash
cd tests_browser
npm run smoke
```

The script is headless and idempotent. If nothing is listening on
`127.0.0.1:8971`, it starts the Rust viewer itself with:

```text
BACKUP_PATH=<repo>/tmp/align-data/backups
VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass
ALLOW_ANONYMOUS_VIEWER=false
```

waits for `/api/health`, runs the suite, and stops that viewer on exit. If a
viewer is already answering on the URL, it reuses it and leaves it running.
Logs from a viewer the script started go to `tmp/agent-m/viewer-smoke.log`.

## What the steps assert

| Step | Assertion |
| --- | --- |
| viewer health | `/api/health` returns `status: ok` and `database: connected` |
| login form | fills `VIEWER_USERNAME` / `VIEWER_PASSWORD`, `POST /api/login` is 200 with `success: true`, and the login card closes |
| chat list | at least one `.chat-row`, and `SMOKE_CHAT_TITLE` is visible |
| search results | typing in the real search box opens `#search-results` with chat and message hits |
| messages render | opens the chat (and its first forum topic), requires `.message-bubble`, `.sender-name`, `.date-separator` |
| scroll/paginate | scrolls the `flex-col-reverse` pane and requires an older page to load, or the fixture's "Nothing older in the archive" marker |
| photo media | clicks the real photo button, waits for the lightbox image to decode (`naturalWidth > 0`), requires a 200/206 response for `/media/...` |
| voice media | clicks the real play button, requires a new 200/206 `/media/...` response and the player bar |
| export chat | Menu → Export chat → Export; requires a 200 JSON response and a downloaded `.json` file with bytes |
| console/network clean | no unexpected console errors, page errors, failed requests, or 4xx/5xx responses |

Success prints a per-step table and:

```text
BROWSER SMOKE: OK 10/10
```

Failure prints `BROWSER SMOKE: FAIL …` and exits with code 1.

## Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `SMOKE_URL` | `http://127.0.0.1:8971` | viewer to test |
| `BACKUP_PATH` | `<repo>/tmp/align-data/backups` | fixture used when the script starts the viewer |
| `SMOKE_CHAT_TITLE` | `Alignment Group` | chat opened for the message/media/export steps |
| `SMOKE_SEARCH_QUERY` | `alignment` | query typed into the search box |
| `SMOKE_REQUIRE_VOICE` | `1` | set `0` for a fixture whose chosen chat has no voice note (voice step is then SKIP) |
| `SMOKE_MANAGE_VIEWER` | `1` | set `0` to require an already-running viewer |
| `SMOKE_HEADLESS` | `1` | set `0` to watch the browser |
| `SMOKE_TIMEOUT_MS` | `60000` | per-wait timeout |
| `VIEWER_USERNAME` | `admin` | login form username |
| `VIEWER_PASSWORD` | `testpass` | login form password |

## Larger fixture (true pagination)

The align fixture has only 5 messages, so the scroll step finds the "Nothing
older" marker instead of an older page. To exercise a real 50 → 99 message
pagination, run against the 64 MB fixture and a chat with 500 messages:

```bash
BACKUP_PATH=$PWD/tmp/ta-data/backups \
SMOKE_CHAT_TITLE='Profile Chat 1' \
SMOKE_SEARCH_QUERY='server' \
SMOKE_REQUIRE_VOICE=0 \
node tests_browser/smoke.mjs
```

Stop any viewer already on port 8971 first, otherwise the script reuses it and
`BACKUP_PATH` has no effect. The 64 MB fixture's profile JPEGs are deliberately
tiny/truncated fakes in this tree, so Chromium cannot decode them; that fixture
is useful for pagination and export, not for the photo/console-clean steps. Use
the default align fixture for the full green run.

## Intentional console/network noise

These are classified as expected and do **not** fail the run:

- `WebSocket connection to .../ws/updates failed: HTTP Authentication failed`
  before login: the page opens the realtime socket while signed out, gets a 401,
  and reconnects after the cookie is set.
- `net::ERR_ABORTED` on `/api/chats/<ref>/export`: the app probes response
  headers with `fetch`, aborts it on purpose, then downloads through a link.
- `net::ERR_ABORTED` on a `/media/...` URL that already answered 200/206: a
  media element cancelling a range request after the bytes arrived.

Anything else is printed as `[UNEXPECTED]` and fails the run.
