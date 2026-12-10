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
  `target/release/telegram-archive`
- A fixture archive. The default for the fast run is
  `tmp/align-data/backups` (small, 3 chats, valid photo + voice media).
- Playwright's Chromium. This repo's cache has revision **1243**, which matches
  **playwright 1.63.0** (pinned in `package.json`). Install the npm package:
  ```bash
  cd tests/browser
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
node tests/browser/smoke.mjs
```

or:

```bash
cd tests/browser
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
node tests/browser/smoke.mjs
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

## Video centre-control regression

`player-center.mjs` covers the lightbox video's centre play button: it must be
hidden and inert while a clip plays (the Android pause disc is intentionally not
drawn over the picture), appear on pause/end, resume from the centre and the
bottom bar, leave focus nowhere invisible, and never flash during a double-tap
seek. It also checks the 390×844 layout: the 64 px play disc sits clear of the
caption and the bottom controls. It needs a fixture with a >15 s video and a
≤15 s video; point it at a private viewer:

```bash
PLAYER_URL=http://127.0.0.1:8942 \
PLAYER_SHOTS=$PWD/tmp/player-shots \
node tests/browser/player-center.mjs
```

Variables: `PLAYER_URL`, `PLAYER_CHAT`, `PLAYER_MSG` (120 s clip),
`PLAYER_SHORT` (5 s clip), `PLAYER_SHOTS` (optional screenshot directory),
`PLAYER_TIMEOUT`. Expected output: `PLAYER CENTRE: OK 90/90`.

## Video double-tap zoom regression

`video-zoom.mjs` covers Android PhotoViewer's double-tap fallback: the left and
right thirds seek when a seek applies; the middle third, a short clip, the last
10 s or hidden controls zoom the `<video>` to 3× around the tapped point; the
next such double tap returns to 1×. The transform is on the video only, so the
controls, centre play button, caption and arrows stay unscaled. It also checks
that pictures still double-tap zoom to 3× and that closing/switching media resets
the video zoom. Needs the same private video fixture as `player-center.mjs`:

```bash
PLAYER_URL=http://127.0.0.1:8943 \
PLAYER_SHOTS=$PWD/tmp/player-shots \
node tests/browser/video-zoom.mjs
```

Expected output: `VIDEO DOUBLE TAP ZOOM: OK 76/76`.

## Chat scroll performance

`scroll-perf.mjs` drives the real chat timeline in Chromium (1280×800): login,
open a chat, then 3 rounds of 40 upward wheel steps (900 px every 180 ms). Before
the wheel phase it also probes **open**: click-to-first-row time, row count /
`scrollHeight` / thumb ratio at first row and +100/+300/+1000 ms, the first
full-window moment, and open long tasks. The wheel phase reports rAF frame
p50/p95/max, Event Timing long tasks, `/messages` resource time/payload, DOM
rows, window trims, element-anchor drift, window continuity, and (with
`SCROLL_CPU_PROFILE=1`) CDP CPU hotspots. Results go to `tmp/scroll-perf/`.

```bash
BACKUP_PATH=$PWD/tmp/ta-data/backups \
target/release/telegram-archive viewer --host 127.0.0.1 --port 8972

SCROLL_LABEL=final SCROLL_ROUNDS=3 SCROLL_CPU_PROFILE=1 \
node tests/browser/scroll-perf.mjs
```

Variables: `SCROLL_URL`, `SCROLL_BINARY`, `SCROLL_CHAT_TITLE` (default
`Profile Chat 1`), `SCROLL_ROUNDS`, `SCROLL_WHEELS`, `SCROLL_WHEEL_PX`,
`SCROLL_WHEEL_INTERVAL`, `SCROLL_LABEL`, `SCROLL_OUT`, `SCROLL_CPU_PROFILE`,
`SCROLL_OPEN_SAMPLE_MS` (default 1200), `SCROLL_OPEN_TARGET_ROWS` (default
140), `SCROLL_DISABLE_RIC` (1 tests the setTimeout fallback),
`SCROLL_MIN_ROWS`. See `docs/rust/viewer-scroll/REPORT.md` for the
measured baseline, B1/B2 A/B and the acceptance targets.

## Full Telegram player parity

`player-parity.mjs` is the acceptance suite for
`docs/rust/player-parity/SPEC.md`: top/bottom action bars, 3 s auto-hide and
pause/menu/seek persistence, ±10 s double taps and the 3×/pan/long-press
gestures, speed/loop/PiP/fullscreen, error/retry, end/replay, the full keyboard
map, GIFs, photo gestures, swipes/down-close, and the 390×844 touch layout. It
uses the private video fixture with a >15 s clip, a ≤15 s clip, an animation
and a missing/broken source:

```bash
ALLOW_ANONYMOUS_VIEWER=true \
BACKUP_PATH=/tmp/opencode/player-parity/video/backups \
TA_ASSETS_DIR="$PWD/web" \
target/debug/telegram-archive viewer --host 127.0.0.1 --port 8947

PARITY_URL=http://127.0.0.1:8947 \
PARITY_SHOTS=$PWD/tmp/player-shots \
node tests/browser/player-parity.mjs
```

Variables: `PARITY_URL`, `PARITY_CHAT`, `PARITY_MSG`, `PARITY_SHORT`,
`PARITY_ERROR`, `PARITY_GIF`, `PARITY_PHOTO`, `PARITY_SHOTS`,
`PARITY_TIMEOUT`. Expected output: `PLAYER PARITY: OK 143/143`. The fixture
also needs the prepared animation/broken-file rows described in
`docs/rust/player-parity/REPORT.md`; those live only in the private test copy,
not in the repo.
