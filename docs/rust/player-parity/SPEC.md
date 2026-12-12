# Telegram media viewer parity — complete specification

Status: **implemented final (2026-12-10)**. The specification was written
before the code change; the **Current viewer** column records the baseline at
`d2d5848`, the **Status** column is the state delivered on `player-parity`,
and [`REPORT.md`](REPORT.md) maps every row to its browser assertion.

Sources analysed (full source trees cloned read-only, never modified):

| Client | Commit | Path |
| --- | --- | --- |
| Telegram Android (DrKLO/Telegram) | `4a0740dc2a41e53bbb563eee9dafdcf3999bb8d7` (2026-12-08) | `TMessagesProj/src/main/java/org/telegram/ui/PhotoViewer.java`, `Components/VideoPlayer.java`, `Components/VideoPlayerSeekBar.java`, `Components/VideoForwardDrawable.java`, `Components/MediaActionDrawable.java`, `messenger/video/VideoPlayerRewinder.java`, `ActionBar/Theme.java` |
| Telegram Desktop (telegramdesktop/tdesktop) | `8f36519379fdfc4141cffadbb2561fb2d0c1e4cf` (2026-12-10) | `Telegram/SourceFiles/media/view/media_view_overlay_widget.cpp`, `media_view_playback_controls.cpp`, `media_view_playback_progress.cpp` |
| Telegram Web A (Ajaxy/telegram-tt) | `96f6294763b298709e38d83ddd02874a89fff730` (2026-12-07) | `src/components/mediaViewer/VideoPlayer.tsx`, `VideoPlayerControls.tsx`, `MediaViewerSlides.tsx` |

Android is authoritative where clients disagree. Desktop supplies the
web/desktop keyboard and mouse conventions; Web A supplies the browser
feasibility baseline. Every row names the evidence, the current viewer
behaviour (as of `d2d5848`), the target state, and the acceptance check used in
`tests/browser/player-parity.mjs`.

Legend for **Status**:

- **aligned** — current viewer already matches the target for the web.
- **to implement** — feasible in the browser and included in this change.
- **platform limit** — not implementable in a read-only web viewer; substitute
  or hidden control is specified.
- **decision** — needs a product decision; listed, not silently dropped.
- **n/a** — Android-only concern with no browser counterpart.

---

## 1. Entry points and layout

Android opens `PhotoViewer` for photos, videos and GIFs/animations. A video
note never opens full screen; it plays in the chat bubble. The viewer is one
full-screen surface: top action bar, media, optional caption, and (for video) a
player control frame at the bottom.

Evidence: `PhotoViewer.setImageIndex` 14620-15420; `preparePlayer`
10210-10830; `createVideoControlsInterface` 9656-9770; `PhotoViewer` 4930-4990;
`MessageObject.isGif/isVideo`; `isLightboxVideo` deliberately excludes
`video_note` in the current viewer for the same reason.

| # | Behaviour | Official evidence | Current viewer (`d2d5848`) | Status | Acceptance |
| --- | --- | --- | --- | --- | --- |
| L1 | Photo opens a full-screen dialog over the chat with dark scrim, `object-fit: contain`, no native chrome | Android `PhotoViewer.openPhoto`; full-screen container 14046 | lightbox with `<img>` and custom buttons | aligned | `L1` photo lightbox renders and image decodes |
| L2 | Video opens the same full screen and replaces the photo with the clip; no native `<video controls>` | `PhotoViewer` video texture + `VideoPlayerControlFrameLayout` | custom `<video>` with `controls` off | aligned | `L2` no `controls` attribute; only custom bars |
| L3 | GIF/animation opens in the viewer; title "GIF"; loops; Android shows no player seek bar/mute for animations | `PhotoViewer` 14883/15315 (`isGif`), `currentAnimation`; `setVideoPlayerControlVisible(false)` 10822; `sendPhotoTypeIsGif` hides mute 12308 | animation is handled like a video with the full player controls; no loop | implemented | `L3` animation loops muted, bottom bar and centre play hidden, top bar says GIF |
| L4 | Round video (`video_note`) never opens the full-screen viewer; it plays in the bubble | `PhotoViewer` never receives a video note as a current video; current `isLightboxVideo` note | excluded by `isLightboxVideo` | aligned | `L4` round video has no lightbox entry; an `animation` does |
| L5 | Top action bar: back arrow left, title (sender/chat) and date subtitle, actions right | `actionBar` 4950-4990; title/subtitle 14672, 15355; subtitle date 17472; back closes 4970 | only floating Close/Download/Show-in-chat discs in the top-right; no title/date, no left back | implemented | `L5` top bar has back/close, title, date, and right actions; no overlap with the clip |
| L6 | Video top bar carries share (forward), more, and a video-settings entry for speed/quality/loop/PiP; download is in the more menu | `PhotoViewer` menu 5867-6050 (`videoItem`, `speedItem`, `loopItem`, `pipItem`, save/share/show-in-chat), `videoItem` 5878, speed stops 5886 | no menu, no share, no speed/loop/PiP; download is a top-right icon | implemented | `L6` more menu exposes speed/loop/PiP; share/download/show-in-chat present |
| L7 | Bottom video control frame: 48 dp at the very bottom, full-width seek, current/total time, thumb 24 dp, 4 dp line, buffered track | `VideoPlayerControlFrameLayout` 3584-3770; created 9656; seek 9709-9722; time 9746-9751, 10082-10112; `VideoPlayerSeekBar` 74-75 | bottom bar exists: play, current, seek (padded between times), total, mute, volume, fullscreen | implemented (full-width seek, times, speed/PiP/fullscreen) | `L7` seek spans the whole bar; current/total labels, 4 px track/14 px thumb |
| L8 | Seek bar colours: played white, buffered `0x59ffffff`, background `0x33ffffff`, thumb white, `currentRadius` 6→8 dp while pressed | `PhotoViewer` 9719-9722; `VideoPlayerSeekBar` 160-260 | played white, buffered white 42%, rest 22%, 14 px thumb | aligned | `L8` computed track gradient shows played/buffered/rest |
| L9 | Time format: `MM:SS`, `HH:MM:SS` past an hour, minutes/seconds zero-padded; Android style chosen over Desktop `0:06` | `PhotoViewer` 3684-3689, 10082-10112 | `formatLightboxVideoTime` pads minutes and adds hours | aligned | `L9` `00:06`, `01:02:03`, and end time match |
| L10 | Central 64 dp play disc, 28 px icon; while playing the official Android can also draw its pause state, but the user explicitly rejected that occlusion | `PhotoProgressView` 2542-2590 (`size=dp(64)`, `PlayPauseDrawable(28)`); player state 10357-10368 | 64 px disc, playing hides it entirely; centre shown only paused/ended/first-frame/blocked/controls visible | aligned (deliberate user-approved difference) | `L10` 64 px, label Play, never visible during playback |
| L11 | Caption: sender + date + text (album caption), above the bottom bar; video caption moves up | `PhotoViewer` caption 14180, 15660-15690; `captionScrollView` with bar alpha | caption exists above bottom bar, 3-line clamp, sender/date | aligned | `L11` caption + "more" still work; video caption above controls |
| L12 | Buttons: 40-48 dp touch targets; 44 px minimum on the web | `PhotoViewer` mute 40 dp 6819; `exitFullscreen` 48 dp 9759; action bar 48 dp | 44 px custom controls | aligned | `L12` desktop/mobile player buttons >=44 px |
| L13 | The media sits between chrome and is never permanently covered by the bars; bars are overlays with gradients | Android bars overlay the viewer; alpha toggling 13431-13620 | video max 90vmin, bars overlay | aligned | `L13` video rectangle is not resized when chrome hides/shows |

## 2. Visibility, animation and focus

Android's `hideActionBarRunnable` (1039-1060) encodes the rule: never hide while
playing is false, while a menu is open, while the caption is scrolled, while a
progress view is up, or while the viewer is in PiP. Videos hide after 3000 ms
(10219-10230); the hide animation is 200 ms, alpha plus a 24 dp vertical offset
(13394-13421, 13431-13620). Photos do not auto-hide; a single tap toggles bars
(`onSingleTapConfirmed` 20968-21056).

| # | Behaviour | Official evidence | Current | Status | Acceptance |
| --- | --- | --- | --- | --- | --- |
| V1 | Video bars auto-hide 3 s after playback starts | `scheduleActionBarHide(3000)` 10219-10230 | 3 s timer | aligned | `V1` controls hidden after 3.3 s playing |
| V2 | Paused, ended, first frame, error, autoplay-blocked: bars stay | `toggleVideoPlayer` 13660-13690; pause state 10365-10370 | pause clears timer and shows; error/waiting show | aligned | `V2` paused 3.3 s stays visible |
| V3 | Buffering: cancel hide timer and keep bars; spinner appears (initial immediately, re-buffer after 500 ms) | `updatePlayerState` 10290-10299; `toggleMiniProgress` 13320-13380 | waiting shows spinner and shows bars | aligned (delay not modelled) | `V3` dispatch `waiting`; bars stay |
| V4 | Open menu or PiP: cancel auto-hide; close menu re-arms | `hideActionBarRunnable` 1039-1060; menu delegate 6052-6066 | no menu/PiP yet | implemented | `V4` menu open >3 s keeps bars; close then hides |
| V5 | Seek drag: do not hide while pointer/thumb is down; re-arm on release | `VideoPlayerSeekBar.isDragging`; Desktop hides only when not dragging | input `@input` shows controls but timer can still fire | implemented | `V5` hold pointer on seek 3.3 s stays visible |
| V6 | Hide/show animation 200 ms alpha + translate; direction top up, bottom down | 13394-13398, 13431-13620 | 200 ms opacity/translateY(8px) | aligned (timing), to enhance (topbar) | `V6` transitions present and reduced-motion disables them |
| V7 | Single tap on photo toggles bars; single tap on video scrim toggles bars | `onSingleTapConfirmed` 20968-21056 | photo scrim closes the viewer; video scrim toggles bars | implemented | `V7` photo tap on image/scrim toggles chrome; close via button/Esc/swipe |
| V8 | Single tap on the clip: centre 100 dp disc toggles play/pause, but only while the disc is drawn; elsewhere toggles bars | `onSingleTapConfirmed` 20968-21056 | centre 100 px disc (visible only paused/ended/first-frame/blocked) toggles playback; any other single tap, including while playing, only toggles bars | aligned | `V2` outside-disc and playing-centre taps never pause; keyboard pause draws the disc; letterbox/scrim toggles bars |
| V9 | Controls hidden: all buttons inert, aria-hidden, focus returns to the stage; no invisible focused control | Android `setVisibility(INVISIBLE)` + focus handling; web requirement | center/bottom handled; top buttons always visible | implemented | `V9` Tab never reaches hidden chrome; focus on stage |
| V10 | Accessibility touch exploration disables auto-hide | `isAccessibilityEnabled` 10232-10242 | no check | platform limit | `V10` emulate via no auto-hide only when reduced motion? (web has no touch exploration signal) → platform limit documented |
| V11 | Caption scroll/menu interaction keeps bars; hidden bars hide caption too | `hideActionBarRunnable`; toggleActionBar alpha includes captionScrollView | caption stays visible when video bars hide | implemented | `V11` caption hides/returns with chrome; no caption overlay on hidden media |
| V12 | Opening a video moves focus to the stage (Space must not activate Close) | current viewer fix; official no focus concept | stage focused | aligned | `V12` `document.activeElement` is stage after open |

`V10` is marked **platform limit**: the browser exposes no assistive-touch
state; `prefers-reduced-motion` is respected instead and a user can pin bars by
opening a menu. This is listed rather than guessed.

## 3. Gestures

Android uses a `GestureDetector` plus manual touch handling. Key numbers:

- double-tap timeout 300 ms (`ViewConfiguration` default; the current viewer
  uses the same value and 100 px slop);
- a double tap is refused within 500 ms of the photo being set
  (`canDoubleTap` 20870-20885, `lastPhotoSetTime`);
- video seek: duration > 15 s, left third `-10 s`, right third `+10 s`, forward
  only while >10 s remain, backward that would pass the first second is
  consumed but not applied (21087-21135);
- middle third falls through to `animateTo(3.0f)` and a second double tap
  returns to 1x (21139-21170);
- long press: Android starts the variable-speed rewinder
  (20923-20948, `VideoPlayerRewinder` 1-260), while Desktop holds a temporary
  2.0x speed boost and horizontal drag continues to change the speed
  (`media_view_overlay_widget.cpp` 7376-7409, 8568, 8717-8735); the product
  asked for the Desktop-style 2x long press, so Android's rewind is a documented
  difference;
- video zoom keeps playing and pans by dragging the zoomed surface (the same
  `translationX/Y` transform is applied to the video in Android, 19142-19300);
  pinch is clamped to 3x, double tap 3x;
- horizontal swipe changes media when the drag exceeds a third of the width or
  the fling velocity exceeds 650 dp/s (19400-19430); vertical down-drag closes
  when it passes a sixth of the height (19280-19290, 19414-19422);
- dragging the seek bar never becomes a media swipe (controls consume touches).

| # | Behaviour | Official evidence | Current | Status | Acceptance |
| --- | --- | --- | --- | --- | --- |
| G1 | Single tap: tap arbitration waits ~300 ms; second tap within slop becomes a double tap, cancelling the single action | GestureDetector 300 ms; current `handleLightboxTap` | yes, 300 ms/100 px | aligned | `G1` single action delayed; double tap consumes single |
| G2 | Double tap left third: -10 s | 21087-21135 | yes | aligned | `G2` time goes 100→90 |
| G3 | Double tap right third: +10 s, only if >10 s remain | 21110-21130 | yes | aligned | `G3` 2→12; 115→no seek |
| G4 | Double tap backward in the first second: consumed, no seek, no zoom | 21121-21130 (`apply=false`, `return true`) | yes | aligned | `G4` 0.5 stays; no zoom |
| G5 | Double tap middle third: 3x zoom around the tap point; video keeps playing; second double tap resets | 21139-21170 | yes, transform-origin follows tap | aligned | `G5` scale 3→1, time advances |
| G6 | Clip <=15 s, hidden bars, error: double tap cannot seek and zooms instead | `canDoubleTapSeekVideo` false; `videoPlayerControlVisible` condition 21103 | yes | aligned | `G6` 5 s right tap zooms; hidden-bar tap zooms |
| G7 | Zoomed video can be dragged (pan); controls/caption/centre do not scale | Android transforms the video container; UI is siblings | zoom changes video, no pan yet | implemented | `G7` drag changes `translate3d`; screenshot/boxes of controls unchanged |
| G8 | Zoomed video pan is clamped to the scaled picture | Android `updateMinMax`/`checkMinMax` 19460-19560 | n/a | implemented | `G8` repeated drag stops at bounds |
| G9 | Photo double tap: 3x around tap, second tap resets; photo pinch 1x..3x; pan/wheel preserved | 21139-21170; pinch max 3.0 at 19490 | photo dblclick 3x, pinch/pan/wheel | aligned | `G9` photo gestures unchanged |
| G10 | Long press video: temporary 2x speed with an indicator; release restores; never pauses, never opens a context menu | Desktop 7376-7409, 8568; Android rewinds instead | no long-press | implemented | `G10` hold 600 ms → playbackRate 2, release → 1, paused state unchanged |
| G11 | Long press during zoom does not start a pan or cancel the zoom | Desktop `_speedBoostFromMouse` independent of zoom | n/a | implemented | `G11` long press at 3x keeps scale and applies 2x |
| G12 | Horizontal swipe (>=50 px or 1/3 width) changes to previous/next media; photos and videos; while video-zoomed a deliberate large horizontal swipe still changes media | Android 19400-19430; current viewer regression | yes (photo & video, including zoomed video) | aligned, extended | `G12` swipe to neighbours; zoomed large swipe still changes media |
| G13 | Vertical down swipe closes when dragged >1/6 height; upward swipe does not close | 19280-19290, 19414-19422 | no | implemented | `G13` drag down 200 px closes; up 200 does nothing |
| G14 | Swipe does not fire on the seek/volume/centre controls | controls consume touches | controls excluded in `lightboxTouchStart` | aligned (top bar/menu excluded too) | `G14` drag on seek does not change media |
| G15 | Slide seek is continuous while dragging and applies at release; time/buffered track update | 9709-9722; `SeekBarDelegate` 9662-9676 | native input applies continuously | aligned | `G15` seek to 60; time label follows |
| G16 | Pinch on a photo does not zoom the page; no page scroll while the dialog is open | web necessity; Android canvas | `touch-action` tuned | implemented | `G16` visualViewport scale 1; 0 page scroll |
| G17 | A drag that moves >touch slop cancels the pending tap/long press | 19142-19300 `discardTap`; Desktop `lastAction` | 12 px tap slop, long-press to add | implemented | `G17` drag 40 px → no pause after release |

Android's **rewind on long press** (20923-20948) is deliberately not copied:
the product explicitly asked for the Desktop 2x hold. The SPEC records this in
§9 (non-parity) rather than pretending it was missed.

## 4. Playback

Evidence: `PhotoViewer.updatePlayerState` 10320-10430; `VideoPlayer.play/pause`
1447-1480; speed 1483-1495; mute 1538-1550; volume 1552-1560; seek 1568-1615;
looping 1669-1685; end state 10365-10420; error `VideoPlayer.onError`
1714-1760; PiP `pipAvailable` 9581 and `switchToPip`; Android autoplay
`shouldMessageObjectAutoPlayed` 19570-19590; default loop `duration <= 30`
10794-10804.

| # | Behaviour | Official evidence | Current | Status | Acceptance |
| --- | --- | --- | --- | --- | --- |
| P1 | Open a video and autoplay (subject to browser policy) | Android auto-play 19570-19590; current `autoplay`+`play()` | autoplay; blocked hint | aligned | `P1` opens not paused; blocked case shows centre + hint |
| P2 | Pause/resume by the visible centre disc, bottom bar, Space/K; a clip tap only toggles the bars | Android `toggleVideoPlayer` 13660-13690 + `onSingleTapConfirmed` 20968-21056; Desktop K/Space | centre disc, bottom bar, Space/K; outside-disc tap toggles bars only | aligned | `P2` disc/bar/keyboard toggle; clip taps never pause a playing video |
| P3 | Buffering spinner while waiting, not during normal playback | `toggleMiniProgress` 13320-13380 | ring spinner | aligned | `P3` `waiting` shows, `playing` hides |
| P4 | End: show centre play, controls stay; pressing play restarts from 0 | 10390-10405 (`seek...0`, `toggleActionBar(true)`) | ended → centre visible; restart resets | aligned | `P4` ended label Play, restart time <2 |
| P5 | Short videos (<=30 s) loop by default; explicit loop menu item toggles; GIF always loops | 10794-10804 (`duration <= 30`), `VideoPlayer.setLooping` | 120 s tests; no loop, no toggle | implemented | `P5` 5 s clip loops; 120 s not looped by default; menu toggles |
| P6 | Error card with reason and retry; no silent black screen; error keeps bars and centre hidden | `VideoPlayerDelegate.onError`; player failure 1714-1760 | error card + Retry | aligned | `P6` missing file shows card; Retry re-requests |
| P7 | Mute toggle; volume slider on desktop; volume survives next/prev; mobile hides volume slider | Android mute 1538-1550 and hardware keys; Desktop volume slider | mute + volume, hidden <768 px | aligned | `P7` mute toggles; 0.4 volume; next clip keeps it |
| P8 | Playback speed menu 0.5/1/1.5/2 (official Android also 0.2..3.0 continuous); current speed reflected in button | `SpeedButtonsLayout` 0.2/0.5/1/1.5/2; `SpeedSlider` 0.2..3.0; `chooseSpeed` 23375-23390 | none | implemented | `P8` set 1.5/2; video.playbackRate follows; label updates |
| P9 | Loop/speed menu state is preserved while moving between clips and reset on close | Android per-message saved speed + player loop state | n/a | implemented | `P9` speed 1.5 survives next; resets on reopen |
| P10 | Picture-in-Picture: button only when `document.pictureInPictureEnabled` and request succeeds; hidden/disabled otherwise; leaving PiP restores the page controls | Android `pipAvailable` + `pipItem` 9581, 5993; Desktop bottom PiP; Web A `usePictureInPicture` | none | implemented | `P10` supported → `pictureInPictureElement` is the video; unsupported → no button |
| P11 | Fullscreen toggles the whole stage, keeps the custom control layer, Esc leaves fullscreen first and then closes | Android rotates/fullscreens the viewer; Desktop fullscreen button; current `toggleLightboxVideoFullscreen` | stage Fullscreen API, Esc order | aligned | `P11` F enters; Esc leaves and lightbox stays; second Esc closes |
| P12 | On close/prev/next: pause, detach src, exit fullscreen/PiP and reset all playback state | current viewer; Android `releasePlayer` | pause/remove src/load; not PiP | aligned (PiP included) | `P12` no audio after close; reopen starts at 0/1x |
| P13 | A paused video with a failed/refused play keeps the centre play and hint | current tested regression | yes | aligned | `P13` blocked play stays paused |
| P14 | Video zoom or pan never changes playback state | Android `onDoubleTap` zoom only while video plays | yes | aligned | `P14` paused stays paused; playing advances |
| P15 | The viewer never pauses other page audio implicitly by opening the lightbox; native media handles its own focus | Android audio focus; browser default | video.play() pauses nothing else | aligned (browser-managed) | `P14` open with no page audio interference in the fixture |
| P16 | Save/resume position for long videos across reopen | Android 5 min threshold saved positions | not implemented | decision | not implemented: archive viewer intentionally starts at 0; would need per-message storage |

`P16` is a **decision**: persisting positions would add client storage and change
"close then reopen" expectations; it is not needed to render/control media and
is not in the current archive UX.

## 5. Keyboard and desktop

Android has no desktop mapping (only volume keys, 24082-24090). Desktop's map
(`media_view_overlay_widget.cpp` 7812-7973) and Web A's shortcuts
(`VideoPlayer.tsx` 318-344) are the reference.

| # | Key | Official Desktop | Target web | Current | Status | Acceptance |
| --- | --- | --- | --- | --- | --- | --- |
| K1 | `Space` | short press play/pause; long press speed boost | toggle play/pause (hold uses the pointer long-press path on touch; no keyboard boost) | toggles if stage focused | aligned (documented boost difference) | `K1` Space toggles, lightbox stays open |
| K2 | `K` | play/pause | play/pause | none | implemented | `K2` K toggles |
| K3 | `J` / `L` | -10 s / +10 s | -10 s / +10 s | none | implemented | `K3` J/L seek and show controls |
| K4 | `←` / `→` | fullscreen: ±5 s; otherwise previous/next | fullscreen video ±5 s; otherwise previous/next | video always ±10 s; photos next/prev | implemented | `K4` fullscreen arrow seeks 5; non-fullscreen arrow changes media |
| K5 | `M` | mute | mute | yes | aligned | `K5` mute toggles |
| K6 | `F` | fullscreen | fullscreen | yes | aligned | `K6` F enters fullscreen |
| K7 | `Esc` | leave fullscreen first, then close | same | yes | aligned | `K7` two-step |
| K8 | `0`, `1`–`9` (video/fullscreen) | 0 = start, digits = 10%..90% | same when video | none | implemented | `K8` 5 → 50% |
| K9 | `Alt/Ctrl+Enter`, `Ctrl+F` | fullscreen | same | Ctrl+F absent | implemented (Alt/Ctrl+Enter; Ctrl+F left to browser find) | `K9` Alt+Enter toggles |
| K10 | `+`, `-`, `0` | photo zoom | unchanged photo zoom | yes | aligned | `K10` zoom controls |
| K11 | Shortcuts never hijack inputs/contenteditable/search | Desktop/menus; current keyboard handler guard | guard exists | aligned | `K11` type in search does not seek/close |
| K12 | Shortcut handling only while the lightbox owns focus; no global hijack | modal dialog | document listener only while open | aligned | `K12` closed viewer: keys act on chat normally |
| K13 | Focus order: Close/stage first; Tab cycles only within the dialog; hidden chrome is not tabbable | current modal; official a11y | photo close first, video stage first | aligned (top bar included) | `K13` Tab stays inside; hidden buttons skipped |

`Space` long-hold speed boost is **decision**: the requested behaviour is a
long-press 2x on the video itself; adding a second, keyboard-only boost would
need a visible indicator and risks interfering with typing/browser scrolling.
It is listed as an intentional difference, not a missing pointer gesture.

## 6. State and edge cases

| # | State | Official evidence | Current | Status | Acceptance |
| --- | --- | --- | --- | --- | --- |
| S1 | Duration unknown / `NaN` / `Infinity` | `C.TIME_UNSET` handling 9662-9675; seek disabled | `duration || 0`, seek disabled | aligned | `S1` labels `00:00`, seek disabled, no crash |
| S2 | Streaming / partially downloaded | `isStreaming`, buffered percentage 4270-4290; spinner 13320 | native ranged playback; buffered track | aligned | `S2` 206 ranges and buffered end represented |
| S3 | Missing file / decode error | `onError`; current viewer error card | error card + Retry | aligned | `S3` 404/missing source shows Retry |
| S4 | `no_download` viewer | Android `noforwards`; archive `no_download` | hides download icon | aligned (share hidden too) | `S4` no download/share controls; show-in-chat remains |
| S5 | Message deleted in archive | current lightbox caption marker | deleted marker | aligned | `S5` marker stays in caption |
| S6 | Album/gallery previous/next with count; profile photo segments | Android grouped list/count; profile segments | photo counter + segments | aligned | `S6` counter/segments unchanged |
| S7 | Last 10 s / first second double-tap guards | 21087-21135 | yes | aligned | `S7` same as G3/G4 |
| S8 | Video <=15 s cannot seek by double tap | 21087-21135 | yes | aligned | `S8` same as G6 |
| S9 | Video ends: controls visible, centre play, time resets/paused | 10390-10405 | yes | aligned | `S9` same as P4 |
| S10 | Loop on short videos, no end state | 10794-10804 | none | implemented | `S10` 5 s clip time wraps |
| S11 | Video note (round) | plays in bubble only | excluded | aligned | `S11` no lightbox on round video |
| S12 | Document that is an image | `canPreviewDocument`; current image document | opens as image | aligned | `S12` image doc opens image lightbox |
| S13 | GIF/animation with no duration | `currentAnimation`; GIF title | treated as video, seek shows `00:00` | implemented | `S13` no seek bar, loops, title GIF |
| S14 | Avatar/profile photo: no download, no show-in-chat, segments, date caption | `imagesArrLocations` 14780-14990 | no download/show-in-chat, segments | aligned | `S14` controls hidden appropriately |
| S15 | `file_path`/`url` missing but metadata present | mediaReady gate; current viewer doesn't open | n/a | aligned | `S15` no lightbox entry for non-ready media |
| S16 | Autoplay blocked | `play()` rejection; current hint | hint + centre | aligned | `S16` same as P13 |
| S17 | Seeking while paused keeps paused; seeking while playing keeps playing | Android `seekVideoOrWebTo`; Player | native behaviour | aligned | `S17` pause + seek stays paused |
| S18 | Switching media resets zoom, speed boost, drag, error and loading | current `resetLightboxVideoState`; Android `releasePlayer` | resets zoom | implemented (pan/boost/PiP/menu/error too) | `S18` next media starts 1x, not boosted, no stale error |
| S19 | Closing while in fullscreen exits fullscreen first | current `stopLightboxVideoPlayback` | yes | aligned | `S19` no orphan fullscreen |
| S20 | Closing while in PiP exits PiP | Android dismisses PiP on close | n/a | implemented | `S20` no orphan PiP on close |

## 7. Android vs web: impossible or deliberately different

| # | Android behaviour | Why not portable | Web substitute / decision |
| --- | --- | --- | --- |
| X1 | Native share/forward to Telegram chats | The archive viewer is read-only, has no account/recipients | **Share** uses `navigator.share` when available, else copies the absolute media URL; hidden under `no_download`; forwarding is impossible |
| X2 | Delete/report/edit/set-as-avatar/save-to-GIFs/reply | Read-only archive; no Telegram session or write API | Not rendered. No placeholder button |
| X3 | Multiple video qualities / adaptive HLS / stream selection | The archive stores one downloaded file per message; no quality rows or manifests | Not rendered; the original file is the only source. If a future archive stores renditions, this needs a backend contract |
| X4 | Live captions, subtitle/audio track picker | No subtitle/audio sidecars are stored; browser `textTracks` is empty | Controls hidden when `video.textTracks.length === 0`; list as unimplemented capability |
| X5 | Android PiP window / outside-app overlay | Browser PiP is `document.pictureInPicture`, a different surface | Implemented with the browser API; button only when supported |
| X6 | System rotation / forced landscape / orientation lock | Web pages cannot lock orientation (`screen.orientation.lock` is unsupported in most desktop browsers and requires fullscreen) | Fullscreen API + CSS `object-fit`; orientation is left to the OS |
| X7 | Hardware volume keys, audio focus, media session | Browser controls audio and OS keys | Volume slider + mute; no key capture |
| X8 | Download to Telegram's gallery / Android Downloads | No filesystem write API | `<a download>` through the existing archive media URL; disabled by `no_download` |
| X9 | Seek-preview thumbnails while dragging | Would require decoding another frame/thumbnail stream; archive has only still thumbs | Time label follows the thumb; not implemented |
| X10 | `0.2x..3.0x` continuous speed slider, 2.5x stop | Browser `playbackRate` supports it; only UI is missing | Preset menu (0.2/0.5/1/1.5/2) is implemented; a continuous slider is a decision (not in the requested 0.5/1/1.5/2 set) |
| X11 | Saved playback position across sessions (>=5 min videos) | No per-message client storage contract in this viewer | Starts at 0; listed as decision (§4 P16) |
| X12 | Long-press variable-speed rewind (Android) | Desktop/product direction is a 2x hold, and rewind needs frame seeking | Implemented as 2x hold with indicator; Android rewind is documented as a client difference |
| X13 | Central pause disc during playback | User explicitly rejected the occlusion; Android can show it while bars are up | Centre only when paused/ended/blocked/first frame; deliberate user-approved difference |
| X14 | Live photo, sticker, poll, story, video-note fullscreen | Not media-viewer payloads in this archive | Not rendered; unchanged chat behaviour |
| X15 | Report/hide/reply/share menu extras | Read-only | No dead UI. SPEC lists them, viewer does not fake them |
| X16 | Playback of unsupported codecs (e.g., some AV1/HEVC variants) | Browser codec support varies | Error card + Retry; no transcoding backend |

## 8. Prioritisation and acceptance gate

P0 (must be green before commit):

1. No regressions: `player-center.mjs` 90/90, `video-zoom.mjs` 76/76,
   existing double-tap 51/51, download UX 9/9, smoke 10/10, HTTP replay 37/37,
   `cargo test` >=158.
2. Top bar and bottom bar at 1280×800 and 390×844; 44 px buttons; no scroll or
   page zoom.
3. 3 s auto-hide, pause/buffer/menu/seek persistence.
4. ±10 s / 3x / pan / long-press 2x / single-click arbitration.
5. Swipe next/previous and down-close; seek drag.
6. Speed, loop, PiP supported/unsupported, fullscreen/Esc, error/retry, end/replay.
7. Keyboard map Space/K/J/L/←/→/M/F/Esc/Alt+Enter/0-9.
8. Photo double tap 3x, pinch/pan, vertical close.

P1 (implemented if no conflict): share/copy link, animation/GIF minimal player,
wheel zoom unchanged, buffered track, focus polish.

The browser suite `tests/browser/player-parity.mjs` maps every acceptance ID
above to a named Playwright assertion and writes screenshots for the visual
rows. Any row not covered by a browser assertion is a test gap, not a completed
row.

## 9. Explicit non-parity / decisions

These are not silent omissions; each is marked above and reported again in
`REPORT.md`:

1. Central pause disc never drawn during playback (user instruction, L10/X13).
2. Android long-press rewind is replaced by Desktop-style 2x hold (G10/X12).
3. `Space` long-hold speed boost is not implemented; long-press on the clip is
   the single, visible boost gesture (K1).
4. Sharing means OS share/copy-link, never Telegram forwarding (X1).
5. Multiple qualities, live captions, subtitle tracks, Chromecast, delete/
   report/edit do not exist in a read-only single-file archive (X3/X4/X15).
6. Saved playback positions and continuous speed slider are product decisions
   (P16/X10).
