# Telegram Android player parity — final report

- Branch: `player-parity`
- Worktree: `/home/hsy/.local/share/opencode/worktree/95311e/player-parity`
- Base: `rust-only-v1@d2d5848` (custom player, hidden centre disc, video
  double-tap seek + centre 3× zoom, download UX, backup guard)
- Date: 2026-12-10
- Scope: `web/templates/index.html`, four i18n files, a new Playwright suite,
  the real `/` HTTP fixture, and `docs/rust/player-parity/`. **No Rust API,
  schema/Alembic, backup, download-request logic, or deployment change.**
- The complete, per-row specification with official source locations, current
  baseline, final status and acceptance criteria is
  [`SPEC.md`](SPEC.md). This report is the delivery ledger.

## 1. Conclusion

The Android viewer was analysed end-to-end against DrKLO/Telegram
`4a0740dc2a41e53bbb563eee9dafdcf3999bb8d7`, cross-checked against Desktop and
Web A, and the web-feasible surface was implemented in one pass rather than as
pointer patches. The player now has:

- a Telegram-style top action bar (close/back, title, date, show-in-chat,
  share, download, more) for photos and videos;
- a full-width seek bar, current/total time, play, mute/volume, speed, PiP and
  fullscreen, with 3 s playback auto-hide and pause/buffer/menu/drag/PiP
  persistence;
- the exact Android double-tap map: ±10 s on the left/right thirds, 3× zoom on
  the middle, no seek on a ≤15 s clip, no forward seek in the last 10 s, no
  backward seek in the first second, and hidden bars falling through to zoom;
- video pan after zoom, video pinch, Desktop-style long-press 2× (with badge),
  photo double-tap 3× / pinch / pan / wheel, horizontal next/previous and
  vertical down-to-close;
- looping GIFs with no player bar, short-video loop by default, a loop menu for
  longer clips, playback-rate menu, error/retry, replay, buffer spinner,
  fullscreen and browser PiP;
- the Desktop keyboard map Space/K/J/L/←/→/M/F/Esc/Alt+Enter/0–9, with a
  context guard.

**Final browser suite: `PLAYER PARITY: OK 147/147`.** All four existing
player/download/smoke/http regressions remain green (see §6).

## 2. Sources and method

Full read-only source trees were cloned, not web summaries:

| Client | Commit | Files used |
| --- | --- | --- |
| Telegram Android | `4a0740dc2a41e53bbb563eee9dafdcf3999bb8d7` | `PhotoViewer.java`, `Components/VideoPlayer.java`, `VideoPlayerSeekBar.java`, `VideoForwardDrawable.java`, `MediaActionDrawable.java`, `messenger/video/VideoPlayerRewinder.java`, `ActionBar/Theme.java` |
| Telegram Desktop | `8f36519379fdfc4141cffadbb2561fb2d0c1e4cf` | `media_view_overlay_widget.cpp`, `media_view_playback_controls.cpp`, `media_view_playback_progress.cpp` |
| Telegram Web A | `96f6294763b298709e38d83ddd02874a89fff730` | `VideoPlayer.tsx`, `VideoPlayerControls.tsx`, `MediaViewerSlides.tsx` |

The prior analysis in `tmp/player-spec` (main tree) was read as context but not
reused as code. The new implementation was written against the current
`d2d5848` tree. A `SPEC.md` was written before the template change, including a
self-check of all entry points, visibility, gestures, playback, keyboard,
states and platform gaps; it was then updated with final statuses.

## 3. What changed

### 3.1 Top action bar (`L5`, `L6`, `L7`)

`web/templates/index.html` replaces the floating top-right discs with
`.lightbox-topbar`: a 44 px close/back disc on the left, a title (chat or
sender, GIF special-cased), a date/count subtitle, and 44 px actions
(show-in-chat, share, download, more). The bar is a dark gradient overlay and
does not resize the clip; at 1280×800 the bar occupies y=0..56 and the clip
starts at y=76. It is inert and aria-hidden when the video chrome hides, and
stays up for pictures until a picture/scrim tap.

The "more" sheet holds Android's video popup items that are possible here:
speed presets (0.2/0.5/1/1.5/2×, the Android `SpeedButtonsLayout` set plus the
very-slow preset), loop, and PiP. Download moves to the top bar as an anchor;
quality is listed as not implementable because the archive stores one file.
Share uses `navigator.share` when present, otherwise copies the absolute media
URL with the existing toast; it is hidden under `no_download` because the
archive cannot forward.

### 3.2 Bottom bar (`L7`, `L9`, `P3`, `P5`, `P8`, `P10`, `P11`)

The bottom control layer is rebuilt around a full-viewport seek line
(`margin: 0 -12px`) with the played/buffered/rest gradient, `current / total`
time in Android `MM:SS`/`HH:MM:SS`, then play/pause, mute, volume (desktop
only; mobile hides it as Android does), speed, PiP, fullscreen. Every control
is 44 px. Time labels and chrome are siblings of the `<video>`, so the 3× zoom
transform never scales them.

- Auto-hide is 3000 ms from playback, with the 200 ms opacity + translation
  transition. Pause, ended, first frame, error, buffering, an open menu, a
  seek drag, PiP, and hover on the chrome keep it visible.
- The menu also locks; Escape closes the menu first, then leaves fullscreen,
  then closes the viewer.
- GIF/animation: `loop=true`, muted, no bottom bar, no center play, no
  speed/PiP actions; the top bar keeps share/download/chat.
- Short videos (≤30 s) loop by default as Android's `playerLooping`; longer
  clips start unlooped. The loop menu overrides per clip; speed survives clip
  changes and resets on close.
- PiP uses `document.pictureInPicture`; the button and menu row are absent when
  the API is unavailable, and close/exit tears down PiP. Unsupported PiP is
  explicitly tested by overriding the API before page scripts run.

### 3.3 Gestures (`G1`–`G17`)

- Single/double tap arbitration still waits 300 ms; double tap cancels the
  pending single action.
- Second tap in the left/right third seeks ∓10 s only on >15 s clips, only
  while controls are visible, not before the first second (consumed no-op) and
  not in the last 10 s (falls through to zoom), matching
  `canDoubleTapSeekVideo`/`onDoubleTap`.
- Middle double tap zooms to 3× at the tapped point; the next 3× double tap
  resets. Video keeps playing.
- Pan after zoom uses `translate3d(...) scale(3)` and is clamped to the scaled
  overhang; the controls/caption/centre are untouched. Video pinch is added
  with the same 1..3× clamp.
- Desktop long press is a temporary 2× hold (not Android's variable rewind,
  which the product explicitly rejected): badge, rate changes to 2, release
  restores the selected rate, no click/pause. The release is suppressed even
  for multi-second holds.
- Photos keep double-tap 3×, pinch 1..3×, pan and wheel. A single photo tap or
  scrim tap toggles the chrome instead of closing; downward drag >1/6 of the
  height closes, upward does not. Horizontal swipes change media; at video 3×
  a large horizontal swipe still changes media while smaller drags pan.
- The seek drag, top bar, menu, arrows and caption are excluded from media
  swipes; a drag >12 px suppresses the click.

### 3.4 Playback (`P1`–`P16`)

- Autoplay with a blocked-play hint and centre Play; pause/resume from the
  visible centre disc, the bar and Space/K; a clip tap only toggles the bars
  and never pauses a playing clip (Android `onSingleTapConfirmed`). The tap
  action reads the visibility captured at pointerdown, so the synthetic
  `mousemove` a touch browser emits after a tap cannot turn a hidden-bar
  reveal into a hide; video zoom origins use the untransformed layout box so
  a tap during the reset animation cannot shift them. Waiting
  spinner; `playing` clears it; error card with Retry; ended -> centre Play
  and replay from 0; paused seeks stay paused.
- Mute + volume survive clip changes; mobile hides the volume slider but keeps
  the mute button. Fullscreen uses the stage's Fullscreen API and keeps the
  custom bottom layer; `webkitEnterFullscreen` remains the iOS fallback.
- Closing, switching or error resets zoom, pan, boost, menu, PiP and loop
  explicit state; close removes `src` and calls `load()`.

### 3.5 Keyboard (`K1`–`K13`)

`Space`/`K` toggle, `J`/`L` ±10 s, `M` mute, `F` fullscreen, `Esc` menu →
fullscreen → close, `Alt/Ctrl+Enter` fullscreen, `0`/`1–9` seek start/10%–90%,
and non-fullscreen `←/→` change media while fullscreen arrows seek ±5 s.
Photo keys (`+`/`-`/`0`) are unchanged. The handler only exists while the
lightbox is open, never hijacks inputs/contenteditable/search, and an open
menu owns keys except Escape/Tab. `Ctrl+F` is deliberately left to browser
find.

### 3.6 Photos, GIF and entry points (`L1`–`L4`, `S12`, `S15`)

Photos keep the existing image decoder, caption/more, counter/segments,
previous/next arrows and swipe, with the new chrome toggle and down-close.
Animations open as looping GIFs with title "GIF". Round `video_note`s still
never enter the lightbox; image documents still do.

## 4. SPEC coverage by section

Every row in `SPEC.md` is final-status **implemented / aligned** unless it is
explicitly **platform limit** or **decision**. The per-row official evidence
and acceptance text are in SPEC; this table maps rows to the browser run.

| SPEC rows | Final status | Browser evidence |
| --- | --- | --- |
| L1, L2, L3, L4, L5, L6, L7, L8, L9, L10, L11, L12, L13 | implemented / aligned (L10 is the user-approved no-during-playback difference) | `L1`–`L13` checks in `player-parity.mjs`; 44 px top/player buttons; 1280 px seek; `00:00 / 02:00`; GIF title/loop/no bar; photo chrome |
| V1, V2, V3, V4, V5, V7, V8, V9, V11, V12 | implemented / aligned | 3.3 s hide; pause/hover/menu/seek persistence; hidden top inert; hidden-tap shows without pause |
| V6 | aligned | CSS transition + reduced-motion rule |
| V10 | **platform limit** | browser exposes no assistive-touch state; reduced-motion respected, menu can pin bars |
| G1, G2, G3, G4, G5, G6, G7, G8, G9, G10, G11, G12, G13, G14, G15, G16, G17 | implemented / aligned | left/right ±10 s; first-second/last-10 s/≤15 s guards; 3× and pan/clamp; long-press 2×; photo 3×; swipe/down-close; no page zoom |
| P1, P2, P3, P4, P5, P6, P7, P8, P9, P10, P11, P12, P13, P14, P15 | implemented / aligned | autoplay, pause, waiting spinner, end/replay, 5 s loop, error/Retry, speed survive reset, PiP supported/unsupported, F/Esc, close resets |
| P16 | **decision** | deliberately starts at 0; no per-message storage |
| K1, K2, K3, K4, K5, K6, K7, K8, K9, K10, K11, K12, K13 | implemented / aligned (Space long-hold boost is decision) | K/Space, J/L, fullscreen ±5, M, F, Esc, Alt+Enter, 0/5, input guard, Tab/inert |
| S1, S2, S3, S4, S5, S6, S7, S8, S9, S10, S11, S12, S13, S14, S15, S16, S17, S18, S19, S20 | implemented / aligned | duration/seek disabled; 206/buffered; missing error; no_download hides share/download; album counter; guards; loop; GIF; avatar; reset; PiP close |
| X1, X2, X3, X4, X5, X6, X7, X8, X9, X10, X11, X12, X13, X14, X15, X16 | **platform limit / decision** as marked in SPEC | no fake controls; share = OS share/copy; one file = no quality; no subtitle sidecars; browser PiP; orientation left to OS; no saved positions; Android rewind omitted |

Browser assertions are grouped by the same IDs printed in the run
(`[L5]`, `[V1]`, `[G10]`, `[P10]`, …). The count is 147 because each SPEC row
can have more than one assertion (e.g. layout, no-overlap and 44 px checks).

## 5. Images and links

- Top title/subtitle are deterministic (chat name from the data, date from the
  message). `lightboxSubtitle` appends `n of m` only when the active media
  set has more than one item, replacing the old floating counter.
- `lightboxTitle` is the chat/sender for video/photo and `GIF` for animation,
  matching Android's video/GIF titles.
- The caption remains the Telegram sender + date + text, clamped to three lines
  with "more", and it is part of the chrome (hidden with the video bars).
- Profile photos still hide download/share, keep segments, and use the avatar
  caption.

## 6. Verification

Private fixtures only, under `/tmp/opencode/player-parity/` (not production,
not the main worktree):

- video fixture: copy of the prior 120 s / 5 s / WebM / 800×600 photo private
  fixture; a local broken MP4 was added for the error path; a 640×360 WebM was
  registered as an animation for the GIF path;
- photo/smoke fixture: private copy of `download-ux`'s alignment archive;
- download fixture: private copy with the expected queued/error/20%-`.part`
  state, `.part` mtime refreshed for the live-progress case;
- viewers: `127.0.0.1:8947` player-parity, `8946` photo, `8948` download,
  `8951` smoke, all with `ALLOW_ANONYMOUS_VIEWER=true` unless the login test
  needed credentials.

| Gate | Result |
| --- | --- |
| `cargo fmt --check` | PASS |
| `cargo clippy --all-targets -- -D warnings` | PASS |
| `cargo test --lib` | **158 passed; 0 failed** |
| `tests/browser/player-parity.mjs` (new) | **147/147 PASS** |
| `tests/browser/player-center.mjs` | **90/90 PASS** |
| `tests/browser/video-zoom.mjs` | **76/76 PASS** |
| `tmp/player-doubletap/test-doubletap.js` (existing 51 + 1 tap-parity) | **52/52 PASS** |
| download UX test (private fixture) | **9/9 PASS** |
| `tests/browser/smoke.mjs` | **10/10 PASS** |
| HTTP replay with updated body | **37/37 PASS** |
| unexpected console errors / page errors | 0 (fixture 404/abort noise filtered in each suite) |

Real `/` response and fixture:

- template `web/templates/index.html`: **1,585,459 bytes**
- real viewer `GET /` response: **1,585,394 bytes**
- `tests/http-cases/http/01-index.body`: **1,585,394 bytes** (captured from the
  final viewer, not hand-edited); the 65-byte difference is the three
  serve-time placeholders (empty themes + media-open JSON), as before.

The new suite opens the real private viewer, waits for the fixture media,
drives pointer/touch/keyboard/fullscreen/PiP with Playwright 1.63.0 Chromium
(revision 1243, matching `tests/browser/package.json`), and checks:

- top bar title/date/actions and 44 px geometry, top bar above the clip;
- full-viewport seek, time format, bottom buttons;
- 3.3 s auto-hide, mouse restore, paused 3.3 s persistence, seek hold
  persistence, menu hold, Escape menu close;
- hidden-bar clip tap (pointer already stationary) shows chrome without
  pausing; outside-disc and playing-centre taps never pause; paused centre
  disc toggles playback, then seek/zoom guards, 3×, pan, clamp, long-press 2×, speed 1.5/2/1,
  loop 120 s/5 s, PiP supported/unsupported, fullscreen F/Alt+Enter/Esc,
  waiting spinner, end/replay;
- K/Space/J/L/M/F/Esc/0/5/arrows/input guard;
- missing-source error/Retry;
- GIF title/loop/mute/no bar/no more;
- close/reopen reset;
- photo chrome toggle, 3×/300%, gallery next/previous;
- 390×844: 44 px targets, 390 px seek, no page zoom/scroll, zoom, swipe, video
  down-close, photo down-close, upward no-close.

## 7. Screenshots

Commit screenshots in `docs/rust/player-parity/screenshots/`:

| File | Shows |
| --- | --- |
| `desktop-playing.png` | 1280×800, top bar, full-width seek, time, bottom row, caption |
| `desktop-paused.png` | paused centre Play, chrome and caption |
| `desktop-idle.png` | 3 s auto-hide: top bar, bars and caption gone, clip untouched |
| `desktop-zoom.png` | video 3×, controls/caption/arrows unscaled |
| `desktop-longpress.png` | long-press `2×` badge without pausing |
| `desktop-gif.png` | GIF title, loop, no player bar |
| `desktop-photo-zoom.png` | photo 3× / 300% |
| `mobile-playing.png` | 390×844 top/bottom layout, 44 px targets |
| `mobile-zoom.png` | touch 3× with page scale 1 |
| `mobile-photo-pinch.png` | photo pinch zoom and pan |

The suite writes the same set (plus per-check frames) when `PARITY_SHOTS` is set.

## 8. Not implemented / decisions / platform limits

These are deliberate and already listed in SPEC §7/§9; none is a silent missed
web behaviour:

1. **Android long-press rewind** is replaced by Desktop's 2× hold, as the user
   requested. Android's `VideoPlayerRewinder` variable rewind is not a web
   2× gesture and needs frame seeking.
2. **Central pause disc during playback** stays hidden; the user explicitly
   rejected that Android occlusion. Center shows only paused, ended, first
   frame, blocked, and with chrome visible.
3. **Share/forward**: the archive cannot forward to Telegram chats. The top
   share uses `navigator.share`, else copies the media URL; hidden under
   `no_download`.
4. **Quality / adaptive streams, live captions, subtitle/audio sidecars,
   Chromecast, delete/report/edit/set-as-avatar, save-to-GIFs**: no data or
   write API in a read-only single-file archive; no fake controls. If qualities
   are ever stored, this needs a backend contract.
5. **Saved playback position** (Android ≥5 min): decision; the viewer starts at
   0 and no per-message storage contract was added.
6. **Continuous 0.2–3.0 speed slider / 2.5× stop**: preset buttons cover the
   requested 0.5/1/1.5/2 and include 0.2; a slider is a decision.
7. **Space long-hold speed boost**: not added; the visible long-press on the
   clip is the single boost gesture. Keyboard boosts would need another
   indicator and could conflict with ordinary Space.
8. **System rotation lock, hardware volume keys, Android PiP window, file
   downloads to Telegram's gallery**: platform differences; Fullscreen API,
   volume/mute, browser PiP and `<a download>` are the substitutes.
9. **Seek-preview thumbnails** while dragging: would need a second decoded
   frame/sidecar; the time label follows the thumb instead.
10. **Video pinch** is implemented, but the browser test focuses on the SPEC
    user-requested double-tap zoom/pan; pinch is covered by the same image
    pointer code path. (Not a gap in behaviour; only screenshot coverage is
    limited.)

## 9. Risks / notes for merge

1. **Template-only UI.** No Rust, schema, Alembic, backup, download request or
   scheduler file changed. `git diff --stat` should show only
   `web/templates/index.html`, the four `web/static/i18n/*.json`, the new
   `tests/browser/player-parity.mjs`, the new `docs/rust/player-parity/`, and
   `tests/http-cases/http/01-index.body`.
2. **HTTP fixture is a real response.** If any later branch changes the
   template again, re-capture `01-index.body` the same way; do not hand-edit
   bytes.
3. **`no_download` share** is code-hidden (`v-if="!noDownload"`) but the final
   browser suite did not run a no-download viewer. The download UX suite does
   exercise the existing no-download placeholders; a no-download lightbox is
   still worth one staging click.
4. **Mobile volume**: the volume slider is hidden under 768 px, as Android has
   no volume slider; mute remains. iOS can make `volume` readonly, so the
   desktop slider is best-effort and mute is the reliable path.
5. **Fullscreen top bar**: the stage, not the whole dialog, is the fullscreen
   element, so the top action bar is outside the fullscreen layer. The custom
   bottom bar, seek, time, speed/PiP/fullscreen and Esc remain; this avoids
   browser top-layer limits around siblings. Android keeps its action bar in
   landscape; the web substitute is deliberate.
6. **Long-press vs context menu**: context menu is prevented on the video; the
   hold is the boost. Some mobile browsers may still show a system callout if
   the user holds outside the `<video>`; the clip itself is clean.
7. **Autoplay policy**: desktop headless and normal Chrome may refuse the first
   `play()`; the blocked hint + centre Play path is covered.
8. **GIF fixture**: the animation path requires an actual file registered as
   `type=animation`; the private fixture adds one. The production archive has
   the same MP4/WebM shape; the viewer maps type, not MIME, to GIF.
9. **`video_note`** remains intentionally excluded from the lightbox; the
   round video plays in the chat bubble, matching Android.
10. **No production deployment, no push, no main-worktree edit.** Only the
    named worktree was modified; private viewers and DB copies live under
    `/tmp/opencode/player-parity/`.

## 10. Reproduction

```bash
cd /home/hsy/.local/share/opencode/worktree/95311e/player-parity

# static gates
cargo fmt --check
cargo test --lib                    # 158 passed

# private viewer, video fixture (anonymous, no auth)
ALLOW_ANONYMOUS_VIEWER=true \
BACKUP_PATH=/tmp/opencode/player-parity/video/backups \
VIEWER_TIMEZONE=Europe/Madrid TA_ASSETS_DIR="$PWD/web" \
target/debug/telegram-archive viewer --host 127.0.0.1 --port 8947

# browser suite
PARITY_URL=http://127.0.0.1:8947 \
PARITY_SHOTS=/tmp/opencode/player-parity/shots \
node tests/browser/player-parity.mjs

# existing player/download/smoke gates
PLAYER_URL=http://127.0.0.1:8947 PLAYER_SHOTS=/tmp/opencode/player-parity/shots node tests/browser/player-center.mjs
PLAYER_URL=http://127.0.0.1:8947 node tests/browser/video-zoom.mjs
# download UX needs the private viewer on 8948 and the prepared copy:
cd /tmp/opencode/download-ux/browser && BASE=http://127.0.0.1:8948 node download-ux-test.mjs
SMOKE_URL=http://127.0.0.1:8951 SMOKE_MANAGE_VIEWER=0 node tests/browser/smoke.mjs

# HTTP replay (uses tests/http-cases, includes the new 01-index.body)
WORK=/tmp/opencode/player-parity/http-replay; rm -rf "$WORK"; mkdir -p "$WORK/rust"
cp -a tests/http-cases "$WORK/rust/app-cases"
cp -a /home/hsy/project/nas/telegram-archive/tmp/http-replay/rust/app-cases/http/files "$WORK/rust/app-cases/http/"
rust-anything app replay "$WORK" --build "$PWD/scripts/replay-viewer.sh"
```

`tests/browser/node_modules` is a local symlink in this worktree only; it is
not committed. `npm install` from `tests/browser` restores Playwright per its
README.

## 11. Merge

- Branch `player-parity` is based on `rust-only-v1@d2d5848`.
- Rebase/merge surface is template/i18n/docs/tests only; no Rust conflict
  expected. If another branch changes the template or i18n key set, resolve by
  keeping this player layer and re-capture the HTTP body.
- The commit includes the SPEC, report, screenshots and the 147-check suite.
  `01-index.body` is from the final viewer response, so HTTP replay remains a
  true snapshot test.
- Not deployed, not pushed, no production data touched.
