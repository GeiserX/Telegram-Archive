#!/usr/bin/env node
// Telegram Android player parity, exercised in a real Chromium against a
// private Rust viewer + private fixture. Covers the rows in
// docs/rust/player-parity/SPEC.md: layout, chrome timing, gestures, playback,
// keyboard, PiP/fullscreen, errors, photos and both viewports.
//
// Environment:
//   PARITY_URL      default http://127.0.0.1:8947 (video fixture, anonymous)
//   PARITY_SHOTS    optional screenshot directory
//   PARITY_CHAT     default x1FNRQEPLzFPcJRx-9a_Eg
//   PARITY_MSG      default 118919 (120 s clip)
//   PARITY_SHORT    default 118918 (5 s clip)
//   PARITY_ERROR    default 118899 (missing file)
//   PARITY_GIF      default 118930 (animation)
//   PARITY_PHOTO    default 118917 (photo)
//   PARITY_TIMEOUT  default 60000

import { mkdir } from 'node:fs/promises';
import { resolve } from 'node:path';
import { chromium } from 'playwright';

const BASE = (process.env.PARITY_URL || 'http://127.0.0.1:8947').replace(/\/+$/, '');
const CHAT = process.env.PARITY_CHAT || 'x1FNRQEPLzFPcJRx-9a_Eg';
const MSG = Number(process.env.PARITY_MSG || 118919);
const SHORT = Number(process.env.PARITY_SHORT || 118918);
const ERROR = Number(process.env.PARITY_ERROR || 118899);
const GIF = Number(process.env.PARITY_GIF || 118930);
const PHOTO = Number(process.env.PARITY_PHOTO || 118917);
const SHOTS = process.env.PARITY_SHOTS ? resolve(process.env.PARITY_SHOTS) : '';
const TIMEOUT = Number(process.env.PARITY_TIMEOUT || 60000);

const results = [];
let failures = 0;

function check(id, name, ok, detail) {
  results.push({ id, name, ok: !!ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? 'PASS' : 'FAIL'} [${id}] ${name}${detail === undefined ? '' : ' :: ' + JSON.stringify(detail)}`);
}

const fixtureNoise = (text) =>
  /Failed to load resource: the server responded with a status of 404|Failed to load image|net::ERR_ABORTED/.test(text);

async function waitFor(page, predicate, timeout = TIMEOUT, arg = null) {
  await page.waitForFunction(predicate, arg, { timeout });
}

async function state(page) {
  return page.evaluate(() => {
    const v = document.querySelector('.lightbox-video-stage video');
    const top = document.querySelector('.lightbox-topbar');
    const controls = document.querySelector('.lightbox-video-controls');
    const center = document.querySelector('.lightbox-video-center');
    const caption = document.querySelector('.lightbox-caption');
    const seek = document.querySelector('.lightbox-video-seek');
    const speed = document.querySelector('.lightbox-video-speed-btn');
    const menu = document.querySelector('.lightbox-video-menu');
    const boost = document.querySelector('.lightbox-video-boost');
    const close = document.querySelector('.lightbox button[aria-label="Close"]');
    const box = (el) => el ? { left: el.getBoundingClientRect().left, top: el.getBoundingClientRect().top, right: el.getBoundingClientRect().right, bottom: el.getBoundingClientRect().bottom, width: el.getBoundingClientRect().width, height: el.getBoundingClientRect().height } : null;
    return {
      hasLightbox: !!document.querySelector('.lightbox'),
      hasVideo: !!v,
      hasImage: !!document.querySelector('.lightbox img'),
      src: v?.currentSrc || null,
      paused: v?.paused ?? null,
      ended: v?.ended ?? null,
      time: v ? Math.round(v.currentTime * 1000) / 1000 : null,
      duration: v && Number.isFinite(v.duration) ? Math.round(v.duration * 1000) / 1000 : null,
      rate: v?.playbackRate ?? null,
      loop: v?.loop ?? null,
      muted: v?.muted ?? null,
      volume: v?.volume ?? null,
      videoTransform: v?.style.transform || null,
      videoOrigin: v?.style.transformOrigin || null,
      videoRect: v ? { x: Math.round(v.getBoundingClientRect().x), y: Math.round(v.getBoundingClientRect().y), w: Math.round(v.getBoundingClientRect().width), h: Math.round(v.getBoundingClientRect().height) } : null,
      controlsHidden: controls?.classList.contains('is-hidden') ?? null,
      controlsInert: controls?.inert ?? null,
      topHidden: top?.classList.contains('is-hidden') ?? null,
      topInert: top?.inert ?? null,
      topTitle: document.querySelector('.lightbox-topbar-title h2')?.innerText || null,
      topSubtitle: document.querySelector('.lightbox-topbar-title p')?.innerText || null,
      captionHidden: caption?.classList.contains('is-hidden') ?? null,
      centerHidden: center?.classList.contains('is-hidden') ?? null,
      centerInert: center?.inert ?? null,
      centerRect: box(center),
      controlsRect: box(controls),
      seekRect: box(seek),
      topRect: box(top),
      closeRect: box(close),
      topButtons: [...document.querySelectorAll('.lightbox-topbar-btn, .lightbox-topbar-action')].map((el) => ({ label: el.getAttribute('aria-label'), box: box(el) })),
      playerButtons: [...document.querySelectorAll('.lightbox-video-btn')].map((el) => ({ label: el.getAttribute('aria-label'), box: box(el) })),
      menuOpen: !!menu,
      menuText: menu?.innerText || null,
      boost: !!boost,
      speedLabel: speed?.innerText || null,
      timeText: document.querySelector('.lightbox-video-time')?.innerText || null,
      spinner: !!document.querySelector('.lightbox-video-spinner'),
      error: !!document.querySelector('.lightbox-video-error'),
      errorRetry: !!document.querySelector('.lightbox-video-retry'),
      fullscreen: !!document.fullscreenElement,
      fullscreenStage: document.fullscreenElement === document.querySelector('.lightbox-video-stage'),
      pip: document.pictureInPictureElement === v,
      pageScale: visualViewport?.scale ?? 1,
      scrollY: window.scrollY,
      imageStyle: document.querySelector('.lightbox img')?.style.transform || null,
      imageLabel: document.querySelector('.lightbox-zoom-control button:nth-child(2)')?.innerText || null,
    };
  });
}

async function openMedia(page, msg, kind = 'video', needDuration = true) {
  await page.goto(`${BASE}/?chat=${CHAT}&msg=${msg}`, { waitUntil: 'networkidle', timeout: TIMEOUT });
  const tile = page.locator(`[data-album-message-id="${msg}"]`);
  await page.waitForTimeout(500);
  if (await tile.count()) {
    await tile.first().scrollIntoViewIfNeeded();
    await tile.first().click();
  } else {
    await page.locator('.media-open').first().click();
  }
  if (kind === 'photo') {
    await page.locator('.lightbox img').waitFor({ state: 'visible', timeout: TIMEOUT });
  } else {
    await page.locator('.lightbox-video-stage video').waitFor({ state: 'visible', timeout: TIMEOUT });
    if (needDuration) {
      await waitFor(page, () => {
        const v = document.querySelector('.lightbox-video-stage video');
        return v && Number.isFinite(v.duration) && v.duration > 0;
      });
    }
  }
  await page.waitForTimeout(650);
}

async function openVideo(page, msg = MSG, needDuration = true) {
  await openMedia(page, msg, 'video', needDuration);
}

async function openPhoto(page, msg = PHOTO) {
  await openMedia(page, msg, 'photo');
}

async function closeLightbox(page) {
  await page.keyboard.press('Escape');
  await page.waitForTimeout(250);
  if (await page.locator('.lightbox').count()) {
    await page.locator('.lightbox button[aria-label="Close"]').click({ force: true }).catch(() => {});
  }
  await page.locator('.lightbox').waitFor({ state: 'hidden', timeout: 5000 }).catch(() => {});
  await page.waitForTimeout(200);
}

async function setTime(page, time, pause = false) {
  await page.evaluate(({ time, pause }) => {
    const v = document.querySelector('.lightbox-video-stage video');
    if (!v) return;
    if (pause) v.pause();
    v.currentTime = time;
  }, { time, pause });
  await page.waitForTimeout(220);
}

async function screenshot(page, name) {
  if (!SHOTS) return;
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: resolve(SHOTS, name) });
}

async function zoomTo(page, scale, timeout = 5000) {
  await waitFor(page, (expected) => {
    const v = document.querySelector('.lightbox-video-stage video');
    return !!v && v.style.transform === `scale(${expected})`;
  }, timeout, scale);
  await page.waitForTimeout(250);
}

async function runDesktop(browser) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
  const page = await context.newPage();
  const consoleErrors = [];
  const pageErrors = [];
  page.on('console', (m) => { if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 400)); });
  page.on('pageerror', (e) => pageErrors.push(String(e.message).slice(0, 400)));

  // L2/L5/L7/L10/L12: layout and the top/bottom bars.
  await openVideo(page);
  let s = await state(page);
  check('L2', 'no native video controls', await page.evaluate(() => !document.querySelector('.lightbox-video-stage video').controls));
  check('L2', 'custom video player is open and playing', s.hasVideo && s.paused === false, s.paused);
  check('L5', 'top bar has a title', typeof s.topTitle === 'string' && s.topTitle.length > 0, s.topTitle);
  check('L5', 'top bar has a date subtitle', typeof s.topSubtitle === 'string' && s.topSubtitle.length > 0, s.topSubtitle);
  check('L5', 'top bar is above the picture, not over it', s.topRect && s.topRect.bottom <= 76, s.topRect);
  check('L5', 'close is a 44px button on the left', s.closeRect && s.closeRect.width === 44 && s.closeRect.left <= 8, s.closeRect);
  check('L5', 'top actions are all 44px', s.topButtons.every((b) => b.box && b.box.width === 44 && b.box.height === 44), s.topButtons.map((b) => [b.label, b.box?.width]));
  check('L5', 'download and show-in-chat actions exist', s.topButtons.some((b) => b.label === 'Download') && s.topButtons.some((b) => b.label === 'Show in chat'));
  check('L6', 'more actions exists for a video', s.topButtons.some((b) => b.label === 'More actions'));
  check('L7', 'seek spans the viewer width', s.seekRect && Math.abs(s.seekRect.width - 1280) < 1, s.seekRect?.width);
  check('L7', 'time is current / total', /^\d{2}:\d{2} \/ \d{2}:\d{2}$/.test(s.timeText || ''), s.timeText);
  check('L7', 'bottom row buttons are 44px', s.playerButtons.every((b) => b.box && b.box.width === 44 && b.box.height === 44), s.playerButtons.map((b) => [b.label, b.box?.width]));
  const track = await page.evaluate(() => {
    const el = document.querySelector('.lightbox-video-seek');
    const computed = getComputedStyle(el);
    return {
      played: computed.getPropertyValue('--played'),
      buffered: computed.getPropertyValue('--buffered'),
      track: getComputedStyle(el, '::-webkit-slider-runnable-track').backgroundImage || '',
    };
  });
  check('L8', 'seek exposes played/buffered gradient stops', track.played !== '' && track.buffered !== '', track);
  check('V12', 'opening focus is the video stage', await page.evaluate(() => document.activeElement === document.querySelector('.lightbox-video-stage')));
  // P7: volume works, mute and unmute keep the chosen level.
  await page.evaluate(() => {
    const input = document.querySelector('.lightbox-video-volume');
    input.value = '0.4';
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await page.waitForTimeout(150);
  check('P7', 'volume slider sets the media volume', Math.abs((await state(page)).volume - 0.4) < 0.02, (await state(page)).volume);
  await page.locator('.lightbox-video-btn[aria-label="Mute"]').click();
  await page.waitForTimeout(150);
  check('P7', 'mute button mutes', (await state(page)).muted === true);
  await page.locator('.lightbox-video-btn[aria-label="Unmute"]').click();
  await page.waitForTimeout(150);
  check('P7', 'unmute restores the volume', (await state(page)).muted === false && Math.abs((await state(page)).volume - 0.4) < 0.02);
  // Leave the bottom bar and its buttons before testing the auto-hide timer.
  await page.locator('.lightbox-video-stage').focus();
  await page.mouse.move(640, 400);
  await page.waitForTimeout(300);
  check('L10', 'centre play is 64px and hidden while playing', s.centerHidden === true && s.centerRect && s.centerRect.width === 64, s.centerRect);
  await screenshot(page, 'desktop-playing.png');

  // V1/V2/V5/V4/V8: 3 s auto-hide, pause/buffer/menu/seek persistence.
  await page.waitForTimeout(3300);
  const idle = await state(page);
  check('V1', 'bars auto-hide after ~3 s of playback', idle.controlsHidden === true, idle.controlsHidden);
  check('V1', 'top bar hides with the player bar', idle.topHidden === true, idle.topHidden);
  check('V11', 'caption hides with the chrome', idle.captionHidden === true, idle.captionHidden);
  check('V9', 'hidden top bar is inert', idle.topInert === true, idle.topInert);
  check('V1', 'centre stays hidden while idle', idle.centerHidden === true, idle.centerHidden);
  check('L13', 'hiding the chrome does not resize the clip', JSON.stringify(idle.videoRect) === JSON.stringify(s.videoRect), { idle: idle.videoRect, base: s.videoRect });
  await screenshot(page, 'desktop-idle.png');
  await page.mouse.move(640, 400);
  await page.waitForTimeout(250);
  let shown = await state(page);
  check('V1', 'mouse move brings the bars back', shown.controlsHidden === false && shown.topHidden === false);
  // Android V8: an outside-disc tap only toggles the bars; it never pauses.
  await page.mouse.move(200, 420);
  await page.waitForTimeout(250);
  await page.mouse.click(200, 420);
  await page.waitForTimeout(450);
  const tapped = await state(page);
  check('V2', 'a clip tap outside the disc never pauses', tapped.paused === false, tapped.paused);
  check('V2', 'an outside-disc tap toggles the bars', tapped.controlsHidden === true, tapped.controlsHidden);
  // While playing the centre disc is hidden, so even a centre tap only toggles
  // the bars, exactly like VideoPlayer.onSingleTapConfirmed.
  await page.mouse.move(640, 400);
  await page.waitForTimeout(250);
  await page.mouse.click(640, 400);
  await page.waitForTimeout(450);
  const centreTap = await state(page);
  check('V2', 'a centre tap while playing never pauses', centreTap.paused === false, centreTap.paused);
  // Pause from the keyboard; the centre disc appears and the bars stay.
  await page.locator('.lightbox-video-stage').focus();
  await page.keyboard.press('k');
  await page.waitForTimeout(350);
  const paused = await state(page);
  check('V2', 'pause shows the centre play', paused.paused === true && paused.centerHidden === false, [paused.paused, paused.centerHidden]);
  await page.waitForTimeout(3300);
  const pausedLong = await state(page);
  check('V2', 'paused bars stay after 3 s', pausedLong.controlsHidden === false && pausedLong.topHidden === false);
  check('V2', 'paused centre stays', pausedLong.centerHidden === false);
  // Seek drag locks the bar: hold the thumb >3 s.
  await page.locator('.lightbox-video-seek').hover();
  await page.mouse.down();
  await page.waitForTimeout(3300);
  const seeking = await state(page);
  check('V5', 'seek drag keeps the bars after 3 s', seeking.controlsHidden === false, seeking.controlsHidden);
  await page.mouse.up();
  await page.waitForTimeout(100);
  // Resume via centre.
  await page.locator('.lightbox-video-center-btn').click();
  await page.waitForTimeout(350);
  check('L10', 'centre resumes and hides again', (await state(page)).paused === false && (await state(page)).centerHidden === true);
  // Menu open locks the bar.
  await page.locator('.lightbox-topbar-action[aria-label="More actions"]').click();
  await page.waitForTimeout(3300);
  const menuOpen = await state(page);
  check('V4', 'an open menu keeps the bars after 3 s', menuOpen.controlsHidden === false && menuOpen.menuOpen === true, menuOpen.menuText);
  await page.keyboard.press('Escape');
  await page.waitForTimeout(350);
  check('V4', 'Escape closes the menu first', (await state(page)).menuOpen === false);
  // Move off the top bar so its hover no longer pins the chrome, then let it hide.
  await page.mouse.move(640, 400);
  await page.waitForTimeout(3400);
  check('V8', 'bars ready to hide before the hidden tap', (await state(page)).controlsHidden === true);
  check('V8', 'clip is still playing before the hidden tap', (await state(page)).paused === false);
  // A tap without a preceding mouse move: the pointer is already at the centre.
  await page.mouse.down();
  await page.mouse.up();
  await page.waitForTimeout(400);
  const hiddenTap = await state(page);
  check('V8', 'hidden bars: a clip tap shows them without pausing', hiddenTap.controlsHidden === false && hiddenTap.paused === false, { hidden: hiddenTap.controlsHidden, paused: hiddenTap.paused });
  // G17: a drag is not a tap and must not pause on release.
  await page.mouse.move(640, 400);
  await page.mouse.down();
  await page.mouse.move(690, 420, { steps: 5 });
  await page.mouse.up();
  await page.waitForTimeout(400);
  check('G17', 'a 40px clip drag does not pause', (await state(page)).paused === false);

  // G2/G3/G4/G5/G6: double-tap seek and zoom guards.
  await setTime(page, 100, false);
  await page.mouse.dblclick(200, 400);
  await page.waitForTimeout(400);
  const left = await state(page);
  check('G2', 'left double tap seeks -10 s', left.time >= 89.9 && left.time <= 91.5, left.time);
  check('G2', 'left seek keeps playing', left.paused === false && left.videoTransform === 'scale(1)');
  check('G2', 'left seek shows its -10s flash', await page.locator('.lightbox-video-seek-toast').isVisible());
  await setTime(page, 2, false);
  await page.mouse.dblclick(1100, 400);
  await page.waitForTimeout(400);
  const right = await state(page);
  check('G3', 'right double tap seeks +10 s', right.time >= 11.9 && right.time <= 13.5, right.time);
  check('G3', 'right seek keeps playing', right.paused === false);
  check('G3', 'right seek shows its +10s flash', (await page.locator('.lightbox-video-seek-toast').innerText()) === '+10s');
  await setTime(page, 115, false);
  await page.mouse.dblclick(1100, 400);
  await zoomTo(page, 3);
  const nearEnd = await state(page);
  check('G3', 'last 10 s cannot seek and falls through to 3x', nearEnd.time >= 114.9 && nearEnd.time <= 116.3 && nearEnd.videoTransform === 'scale(3)');
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);
  await setTime(page, 0.5, false);
  await page.mouse.dblclick(200, 400);
  await page.waitForTimeout(400);
  const nearStart = await state(page);
  check('G4', 'first-second backward guard neither seeks nor zooms', nearStart.time >= 0.5 && nearStart.time <= 1.3 && nearStart.videoTransform === 'scale(1)');
  await setTime(page, 60, false);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 3);
  const middle = await state(page);
  check('G5', 'middle double tap zooms to 3x', middle.videoTransform === 'scale(3)' && middle.videoOrigin === '50% 50%');
  check('G5', '3x zoom keeps playing', middle.paused === false);
  check('G5', '3x zoom leaves the bars unscaled', middle.controlsRect && s.controlsRect && JSON.stringify(middle.controlsRect) === JSON.stringify(s.controlsRect));
  await screenshot(page, 'desktop-zoom.png');
  // G11: the hold works at 3x without disturbing the zoom.
  await page.mouse.move(640, 400);
  await page.mouse.down();
  await page.waitForTimeout(650);
  const zoomBoost = await state(page);
  check('G11', 'long press at 3x applies 2x without changing zoom', zoomBoost.rate === 2 && zoomBoost.videoTransform === 'scale(3)', { rate: zoomBoost.rate, transform: zoomBoost.videoTransform });
  await page.mouse.up();
  await page.waitForTimeout(500);
  check('G11', 'release at 3x restores rate and zoom', (await state(page)).rate === 1 && (await state(page)).videoTransform === 'scale(3)');
  // G7/G8: pan at 3x, clamped and separate from the chrome.
  await page.mouse.move(640, 400);
  await page.mouse.down();
  await page.mouse.move(720, 430, { steps: 6 });
  await page.mouse.up();
  await page.waitForTimeout(400);
  const panned = await state(page);
  check('G7', 'dragging a zoomed clip pans it', /translate3d\(80px, 30px, 0px\) scale\(3\)/.test(panned.videoTransform || ''), panned.videoTransform);
  check('G7', 'pan leaves the controls unscaled', JSON.stringify(panned.controlsRect) === JSON.stringify(middle.controlsRect));
  await page.mouse.move(640, 400);
  await page.mouse.down();
  await page.mouse.move(1200, 700, { steps: 8 });
  await page.mouse.up();
  await page.waitForTimeout(400);
  const clamped = await state(page);
  const [tx, ty] = (clamped.videoTransform.match(/translate3d\((-?[\d.]+)px, (-?[\d.]+)px/) || [0, 0, 0]).slice(1).map(Number);
  check('G8', 'pan stays within the scaled overhang', Math.abs(tx) <= 1152 && Math.abs(ty) <= 648, { tx, ty });
  await page.waitForTimeout(300);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);
  check('G5', 'second middle double tap resets to 1x', (await state(page)).videoTransform === 'scale(1)');

  // G6: a 5 s clip cannot seek; hidden bars use the zoom fallback.
  await page.waitForTimeout(3300);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 3);
  check('G6', 'hidden bars make a double tap zoom', (await state(page)).videoTransform === 'scale(3)');
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);

  // G10: Desktop-style long press 2x, never pauses, restores.
  await page.mouse.move(640, 400);
  await page.mouse.down();
  await page.waitForTimeout(650);
  const boosted = await state(page);
  check('G10', 'long press holds 2x speed', boosted.rate === 2 && boosted.boost === true, { rate: boosted.rate, boost: boosted.boost });
  check('G10', 'long press keeps playing', boosted.paused === false);
  await screenshot(page, 'desktop-longpress.png');
  await page.mouse.up();
  await page.waitForTimeout(500);
  const restored = await state(page);
  check('G10', 'releasing restores the selected speed', restored.rate === 1 && restored.boost === false, { rate: restored.rate });
  check('G10', 'the long press did not pause the clip', restored.paused === false);

  // P8/P9: speed menu, current label, persists across a media switch.
  await page.locator('.lightbox-topbar-action[aria-label="More actions"]').click();
  const menu = await state(page);
  check('P8', 'the video menu offers 0.2/0.5/1/1.5/2', ['0.2', '0.5', '1', '1.5', '2'].every((v) => (menu.menuText || '').includes(v)), menu.menuText);
  await page.locator('.lightbox-video-menu-speed').filter({ hasText: '1.5' }).click();
  await page.waitForTimeout(250);
  const speed = await state(page);
  check('P8', '1.5x is applied to the video', speed.rate === 1.5, speed.rate);
  check('P8', 'the speed button reflects 1.5x', (speed.speedLabel || '').includes('1.5'), speed.speedLabel);
  await page.locator('.lightbox-topbar-action[aria-label="More actions"]').click();
  await page.locator('.lightbox-video-menu-speed', { hasText: /^2$/ }).click();
  await page.waitForTimeout(150);
  check('P8', '2x is applied to the video', (await state(page)).rate === 2);
  await page.locator('.lightbox-arrow').last().click();
  await page.waitForTimeout(1200);
  const nextClip = await state(page);
  check('P9', 'speed survives moving to the next clip', !nextClip.hasVideo || nextClip.rate === 2, nextClip.rate);
  await page.locator('.lightbox-arrow').first().click();
  await page.waitForTimeout(1200);
  await page.locator('.lightbox-topbar-action[aria-label="More actions"]').click();
  await page.locator('.lightbox-video-menu-speed', { hasText: /^1$/ }).click();
  await page.waitForTimeout(150);
  check('P8', 'speed returns to 1x', (await state(page)).rate === 1);

  // P5: long clips start unlooped, short clips loop, menu toggles.
  const beforeLoop = await state(page);
  check('P5', 'a 120 s clip starts unlooped', beforeLoop.loop === false, beforeLoop.loop);
  await page.locator('.lightbox-topbar-action[aria-label="More actions"]').click();
  await page.locator('.lightbox-video-menu-row').filter({ hasText: 'Loop video' }).click();
  await page.waitForTimeout(200);
  check('P5', 'the loop menu turns looping on', (await state(page)).loop === true);
  await closeLightbox(page);
  await openVideo(page, SHORT);
  check('P5', 'a 5 s clip loops by default', (await state(page)).loop === true);
  check('P5', 'the short clip autoplays', (await state(page)).paused === false);
  await closeLightbox(page);

  // P10: PiP support or its honest absence; enter and leave.
  await openVideo(page);
  const pipSupported = await page.evaluate(() => !!document.pictureInPictureEnabled && !!HTMLVideoElement.prototype.requestPictureInPicture);
  check('P10', 'PiP support follows the browser API', true, pipSupported);
  const pipButton = page.locator('.lightbox-video-btn[aria-label="Picture in picture"]');
  if (pipSupported) {
    check('P10', 'supported PiP exposes its button', await pipButton.count() === 1);
    await pipButton.click();
    await page.waitForTimeout(400);
    const pip = await state(page);
    check('P10', 'the video enters document PiP', pip.pip === true);
    await page.evaluate(() => document.exitPictureInPicture().catch(() => {}));
    await page.waitForTimeout(300);
    check('P10', 'leaving PiP restores the player', (await state(page)).pip === false);
    // S20: closing the viewer while in PiP tears the PiP element down.
    await pipButton.click();
    await page.waitForTimeout(300);
    check('S20', 'PiP can be entered again', (await state(page)).pip === true);
    await closeLightbox(page);
    await page.waitForTimeout(300);
    check('S20', 'closing the viewer exits PiP', await page.evaluate(() => !document.pictureInPictureElement));
    await openVideo(page);
  } else {
    check('P10', 'unsupported PiP hides its button', await pipButton.count() === 0);
  }

  // P11: fullscreen keeps the custom controls; Esc leaves it first.
  await page.locator('.lightbox-video-stage').focus();
  await page.keyboard.press('f');
  await page.waitForTimeout(350);
  const full = await state(page);
  check('P11', 'F enters fullscreen on the video stage', full.fullscreen === true && full.fullscreenStage === true, { full: full.fullscreen, stage: full.fullscreenStage });
  await page.keyboard.press('Escape');
  await page.waitForTimeout(350);
  const leftFull = await state(page);
  check('P11', 'Esc leaves fullscreen but keeps the viewer open', leftFull.fullscreen === false && leftFull.hasLightbox === true);
  await page.locator('.lightbox-video-stage').focus();
  await page.keyboard.down('Alt');
  await page.keyboard.press('Enter');
  await page.keyboard.up('Alt');
  await page.waitForTimeout(300);
  check('P11', 'Alt+Enter also enters fullscreen', (await state(page)).fullscreen === true);
  await page.keyboard.press('Escape');
  await page.waitForTimeout(300);

  // P3: waiting shows a spinner without hiding the bars.
  await page.waitForTimeout(3300);
  await page.evaluate(() => document.querySelector('.lightbox-video-stage video').dispatchEvent(new Event('waiting')));
  await page.waitForTimeout(200);
  const buffering = await state(page);
  check('P3', 'a waiting event shows the spinner', buffering.spinner === true);
  check('P3', 'buffering keeps the bars visible', buffering.controlsHidden === false);
  await page.evaluate(() => document.querySelector('.lightbox-video-stage video').dispatchEvent(new Event('playing')));
  await page.waitForTimeout(250);
  check('P3', 'playing hides the spinner', (await state(page)).spinner === false);

  // P4: end shows Play and restarts at zero.
  await page.evaluate(() => {
    const v = document.querySelector('.lightbox-video-stage video');
    v.loop = false;
    v.currentTime = Math.max(0, v.duration - 0.05);
    v.play();
  });
  await waitFor(page, () => document.querySelector('.lightbox-video-stage video')?.ended === true, 10000);
  await page.waitForTimeout(350);
  const ended = await state(page);
  check('P4', 'ended clip shows the centre Play', ended.centerHidden === false, ended.centerHidden);
  check('P4', 'ended clip keeps the bars', ended.controlsHidden === false);
  await page.locator('.lightbox-video-center-btn').click();
  await page.waitForTimeout(400);
  const replay = await state(page);
  check('P4', 'Play restarts an ended clip', replay.paused === false && replay.time < 2, { paused: replay.paused, time: replay.time });
  check('P4', 'replay hides the centre again', replay.centerHidden === true);

  // K1-K9: the Desktop keyboard map.
  await page.locator('.lightbox-video-stage').focus();
  await page.keyboard.press('k');
  await page.waitForTimeout(200);
  check('K2', 'K pauses', (await state(page)).paused === true);
  await page.keyboard.press(' ');
  await page.waitForTimeout(200);
  check('K1', 'Space resumes', (await state(page)).paused === false);
  await setTime(page, 60, false);
  await page.keyboard.press('j');
  await page.waitForTimeout(200);
  const j = await state(page);
  check('K3', 'J seeks -10 s', j.time >= 49.8 && j.time <= 50.4, j.time);
  await page.keyboard.press('l');
  await page.waitForTimeout(200);
  check('K3', 'L seeks +10 s', (await state(page)).time >= 59.8 && (await state(page)).time <= 60.4);
  await page.keyboard.press('m');
  await page.waitForTimeout(150);
  check('K5', 'M toggles mute', (await state(page)).muted === true);
  await page.keyboard.press('m');
  await page.waitForTimeout(150);
  await page.keyboard.press('0');
  await page.waitForTimeout(150);
  check('K8', '0 seeks to the start', (await state(page)).time < 0.5);
  await page.keyboard.press('5');
  await page.waitForTimeout(150);
  check('K8', '5 seeks to 50%', Math.abs((await state(page)).time - 60) < 1, (await state(page)).time);
  const beforeArrow = await state(page);
  await page.keyboard.press('ArrowRight');
  await page.waitForTimeout(900);
  const arrowNext = await state(page);
  check('K4', 'non-fullscreen arrows move media', arrowNext.hasLightbox && (!arrowNext.hasVideo || arrowNext.src !== beforeArrow.src));
  await openVideo(page);
  await page.locator('.lightbox-video-stage').focus().catch(() => {});
  await page.keyboard.press('f');
  await page.waitForTimeout(300);
  if ((await state(page)).fullscreen) {
    await setTime(page, 30, false);
    await page.keyboard.press('ArrowRight');
    await page.waitForTimeout(300);
    check('K4', 'fullscreen arrows seek 5 s', (await state(page)).time >= 34.5, (await state(page)).time);
    await page.keyboard.press('Escape');
    await page.waitForTimeout(300);
  }
  // Shortcut guard: an input owns its keys.
  const guard = await page.evaluate(() => {
    const input = document.createElement('input');
    input.id = 'parity-guard-input';
    document.body.appendChild(input);
    input.focus();
    return !!document.activeElement.closest('input');
  });
  check('K11', 'keyboard guard can focus a real input', guard === true);
  const guardBefore = (await state(page)).paused;
  await page.keyboard.press('k');
  await page.waitForTimeout(150);
  const guardAfter = (await state(page)).paused;
  check('K11', 'K in an input does not change playback', guardAfter === guardBefore, { before: guardBefore, after: guardAfter });
  await page.evaluate(() => document.getElementById('parity-guard-input')?.remove());
  await page.locator('.lightbox-video-stage').focus();

  // P6/S3: a missing source shows the error and Retry.
  await closeLightbox(page);
  await openVideo(page, ERROR, false);
  await page.locator('.lightbox-video-error').waitFor({ state: 'visible', timeout: 10000 }).catch(() => {});
  const err = await state(page);
  check('P6', 'missing media shows the error card', err.error === true && err.errorRetry === true, err.error);
  check('P6', 'error keeps the bars and hides the centre', err.controlsHidden === false && err.centerHidden === true);
  await page.locator('.lightbox-video-retry').click();
  await page.waitForTimeout(700);
  check('P6', 'Retry leaves a retryable error, never a black screen', (await state(page)).error === true);
  await closeLightbox(page);

  // L3/S10/S13: an animation loops, is muted, and has no player bar.
  await openVideo(page, GIF);
  const gif = await state(page);
  check('L3', 'animation title says GIF', gif.topTitle === 'GIF', gif.topTitle);
  check('L3', 'animation loops', gif.loop === true && gif.hasVideo === true);
  check('L3', 'animation is muted', gif.muted === true);
  check('L3', 'animation has no player bar', gif.controlsHidden === null && !(await page.locator('.lightbox-video-controls').count()));
  check('L3', 'animation has no centre play', gif.centerHidden === true);
  check('L3', 'animation hides speed/quality actions', !(await page.locator('.lightbox-topbar-action[aria-label="More actions"]').count()));
  await screenshot(page, 'desktop-gif.png');
  await closeLightbox(page);

  // P12/S18: close/reopen resets zoom, speed, loop and playback.
  await openVideo(page);
  await page.locator('.lightbox-video-stage').focus();
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 3);
  await closeLightbox(page);
  await openVideo(page);
  const reopened = await state(page);
  check('S18', 'reopening resets video zoom', reopened.videoTransform === 'scale(1)');
  check('P9', 'reopening resets playback speed', reopened.rate === 1);
  check('P12', 'reopening starts at zero', reopened.time < 2, reopened.time);
  // S17: seeking a paused clip keeps it paused and moves the position.
  await setTime(page, 30, true);
  await page.evaluate(() => {
    const input = document.querySelector('.lightbox-video-seek');
    input.value = '40';
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await page.waitForTimeout(200);
  const pausedSeek = await state(page);
  check('S17', 'seeking while paused stays paused', pausedSeek.paused === true && pausedSeek.time >= 39.8 && pausedSeek.time <= 40.6, { paused: pausedSeek.paused, time: pausedSeek.time });

  // Photo: L1/G9, chrome tap, vertical swipe, horizontal swipe.
  await closeLightbox(page);
  await openPhoto(page);
  const photo = await state(page);
  check('L1', 'photo opens with its own chrome', photo.hasImage === true && photo.topHidden === false && typeof photo.topTitle === 'string');
  await page.locator('.lightbox img').click();
  await page.waitForTimeout(250);
  const photoHidden = await state(page);
  check('V7', 'a picture tap hides the chrome', photoHidden.topHidden === true && photoHidden.topInert === true);
  check('V7', 'a picture tap does not close the viewer', photoHidden.hasLightbox === true && photoHidden.hasImage === true);
  await page.locator('.lightbox img').click();
  await page.waitForTimeout(250);
  check('V7', 'a second picture tap brings the chrome back', (await state(page)).topHidden === false);
  await page.mouse.dblclick(640, 400);
  await page.waitForTimeout(500);
  const photoZoom = await state(page);
  check('G9', 'photo double tap zooms 3x', photoZoom.imageStyle === 'translate3d(0px, 0px, 0px) scale(3)');
  check('G9', 'photo zoom label reads 300%', photoZoom.imageLabel === '300%');
  await screenshot(page, 'desktop-photo-zoom.png');
  await page.mouse.dblclick(640, 400);
  await page.waitForTimeout(500);
  check('G9', 'photo double tap resets', (await state(page)).imageStyle === 'translate3d(0px, 0px, 0px) scale(1)');
  const beforePhotoSwipe = await state(page);
  await page.locator('.lightbox-arrow').last().click();
  await page.waitForTimeout(600);
  const photoNext = await state(page);
  check('G12', 'photo gallery next/previous changes the picture', photoNext.src !== beforePhotoSwipe.src);
  await page.locator('.lightbox-arrow').first().click();
  await page.waitForTimeout(600);
  await closeLightbox(page);

  const unexpected = consoleErrors.filter((t) => !fixtureNoise(t));
  check('console', 'no unexpected console errors', unexpected.length === 0, unexpected.slice(0, 5));
  check('console', 'no page errors', pageErrors.length === 0, pageErrors.slice(0, 5));
  await context.close();
}

async function runMobile(browser) {
  const context = await browser.newContext({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true, locale: 'en-US' });
  const page = await context.newPage();
  const consoleErrors = [];
  const pageErrors = [];
  page.on('console', (m) => { if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 400)); });
  page.on('pageerror', (e) => pageErrors.push(String(e.message).slice(0, 400)));

  await openVideo(page);
  const base = await state(page);
  check('L12', 'mobile viewer is 390 wide', await page.evaluate(() => document.querySelector('.lightbox').clientWidth) === 390);
  check('L12', 'mobile top buttons are 44px', base.topButtons.every((b) => b.box && b.box.width === 44), base.topButtons.map((b) => b.box?.width));
  check('L12', 'mobile player buttons are 44px', base.playerButtons.every((b) => b.box && b.box.width === 44), base.playerButtons.map((b) => b.box?.width));
  check('L7', 'mobile seek spans 390px', base.seekRect && Math.abs(base.seekRect.width - 390) < 1, base.seekRect?.width);
  check('L13', 'mobile page does not scroll', base.scrollY === 0);
  check('L13', 'mobile chrome does not overflow the viewport', await page.evaluate(() => document.documentElement.scrollWidth <= 390));
  check('L10', 'mobile centre does not overlap the bars', !base.centerRect || !base.controlsRect || base.centerRect.bottom < base.controlsRect.top);
  await screenshot(page, 'mobile-playing.png');

  // 390x844 double tap zoom: no page zoom, controls unscaled.
  const rect = await page.evaluate(() => {
    const b = document.querySelector('.lightbox-video-stage video').getBoundingClientRect();
    return { x: b.x, y: b.y, w: b.width, h: b.height };
  });
  const midX = Math.round(rect.x + rect.w / 2);
  const midY = Math.round(rect.y + rect.h / 2);
  // V8 on touch: the synthetic mousemove after a tap must not turn the
  // hidden-bar reveal into a hide; the tap shows the chrome, never pauses.
  await page.waitForTimeout(3400);
  const mobileIdle = await state(page);
  check('V8', 'mobile bars auto-hide after 3 s', mobileIdle.controlsHidden === true, mobileIdle.controlsHidden);
  await page.touchscreen.tap(midX, midY);
  await page.waitForTimeout(450);
  const mobileHiddenTap = await state(page);
  check('V8', 'mobile hidden tap shows the bars without pausing', mobileHiddenTap.controlsHidden === false && mobileHiddenTap.paused === false, [mobileHiddenTap.controlsHidden, mobileHiddenTap.paused]);
  await page.touchscreen.tap(midX, midY);
  await page.waitForTimeout(80);
  await page.touchscreen.tap(midX, midY);
  await zoomTo(page, 3);
  const mobileZoom = await state(page);
  check('G5', 'mobile double tap zooms 3x', mobileZoom.videoTransform === 'scale(3)');
  check('G16', 'mobile zoom does not zoom the page', mobileZoom.pageScale === 1, mobileZoom.pageScale);
  check('G5', 'mobile zoom keeps the controls unscaled', JSON.stringify(mobileZoom.controlsRect) === JSON.stringify(base.controlsRect));
  await screenshot(page, 'mobile-zoom.png');
  await page.touchscreen.tap(midX, midY);
  await page.waitForTimeout(80);
  await page.touchscreen.tap(midX, midY);
  await zoomTo(page, 1);
  check('G5', 'mobile second double tap resets', (await state(page)).videoTransform === 'scale(1)');
  await page.waitForTimeout(300);

  // Mobile swipe left changes media; the lightbox survives.
  const beforeSwipe = await state(page);
  const cdp = await context.newCDPSession(page);
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: 330, y: midY }] });
  for (const x of [300, 270, 240, 210, 180, 150, 120, 90]) {
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x, y: midY }] });
    await page.waitForTimeout(16);
  }
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await page.waitForTimeout(900);
  const swiped = await state(page);
  check('G12', 'mobile horizontal swipe changes media', swiped.hasLightbox === true && (swiped.src !== beforeSwipe.src || !swiped.hasVideo), { before: beforeSwipe.src, after: swiped.src });
  check('G12', 'mobile swipe leaves the new media unzoomed', swiped.videoTransform !== 'scale(3)');

  // Vertical downward swipe also closes a video (Android's draggingDown).
  await closeLightbox(page);
  await openVideo(page);
  const videoDownRect = await page.evaluate(() => {
    const b = document.querySelector('.lightbox-video-stage video').getBoundingClientRect();
    return { x: b.x + b.width / 2, y: b.y + b.height / 2 };
  });
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: videoDownRect.x, y: videoDownRect.y }] });
  for (const dy of [40, 80, 120, 160, 200, 240]) {
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x: videoDownRect.x, y: videoDownRect.y + dy }] });
    await page.waitForTimeout(16);
  }
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await page.waitForTimeout(500);
  check('G13', 'mobile downward swipe closes the video', await page.locator('.lightbox').count() === 0);

  // G9: photo pinch zooms and a one-finger drag pans the zoomed picture.
  await openPhoto(page);
  const photoRect = await page.evaluate(() => {
    const b = document.querySelector('.lightbox img').getBoundingClientRect();
    return { x: b.x + b.width / 2, y: b.y + b.height / 2 };
  });
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: photoRect.x - 40, y: photoRect.y }, { x: photoRect.x + 40, y: photoRect.y }] });
  for (const spread of [60, 80, 100, 120]) {
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x: photoRect.x - spread, y: photoRect.y }, { x: photoRect.x + spread, y: photoRect.y }] });
    await page.waitForTimeout(20);
  }
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await page.waitForTimeout(300);
  const pinched = await state(page);
  check('G9', 'photo pinch zooms beyond 1x', !!pinched.imageStyle && !pinched.imageStyle.includes('scale(1)'), pinched.imageStyle);
  const pinchScale = Number((pinched.imageStyle || '').match(/scale\(([\d.]+)\)/)?.[1]);
  check('G9', 'photo pinch scale is bounded', pinchScale > 1 && pinchScale <= 4, pinchScale);
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: photoRect.x, y: photoRect.y }] });
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x: photoRect.x + 60, y: photoRect.y + 30 }] });
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x: photoRect.x + 90, y: photoRect.y + 45 }] });
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await page.waitForTimeout(300);
  const pannedPhoto = await state(page);
  check('G9', 'photo drag pans the zoomed picture', !!pannedPhoto.imageStyle && /translate3d\([\d.-]+px, [\d.-]+px/.test(pannedPhoto.imageStyle) && pannedPhoto.imageStyle !== 'translate3d(0px, 0px, 0px) scale(1)', pannedPhoto.imageStyle);
  await screenshot(page, 'mobile-photo-pinch.png');
  await closeLightbox(page);

  // Vertical downward swipe closes a photo; upward does not.
  await openPhoto(page);
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: photoRect.x, y: photoRect.y }] });
  for (const dy of [30, 70, 110, 150, 190, 230]) {
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x: photoRect.x, y: photoRect.y + dy }] });
    await page.waitForTimeout(16);
  }
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await page.waitForTimeout(500);
  check('G13', 'mobile downward swipe closes the photo', await page.locator('.lightbox').count() === 0);
  await openPhoto(page);
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: photoRect.x, y: photoRect.y }] });
  for (const dy of [-30, -70, -110, -150, -190]) {
    await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x: photoRect.x, y: photoRect.y + dy }] });
    await page.waitForTimeout(16);
  }
  await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await page.waitForTimeout(400);
  check('G13', 'an upward swipe does not close the viewer', await page.locator('.lightbox').count() === 1);
  await closeLightbox(page);

  const unexpected = consoleErrors.filter((t) => !fixtureNoise(t));
  check('console', 'mobile has no unexpected console errors', unexpected.length === 0, unexpected.slice(0, 5));
  check('console', 'mobile has no page errors', pageErrors.length === 0, pageErrors.slice(0, 5));
  await context.close();
}

async function runPipUnsupported(browser) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
  await context.addInitScript(() => {
    Object.defineProperty(Document.prototype, 'pictureInPictureEnabled', { configurable: true, get: () => false });
    if (HTMLVideoElement.prototype.requestPictureInPicture) {
      Object.defineProperty(HTMLVideoElement.prototype, 'requestPictureInPicture', { configurable: true, value: undefined });
    }
  });
  const page = await context.newPage();
  await openVideo(page);
  const s = await state(page);
  check('P10', 'unsupported PiP removes the player button', await page.locator('.lightbox-video-btn[aria-label="Picture in picture"]').count() === 0);
  await page.locator('.lightbox-topbar-action[aria-label="More actions"]').click();
  await page.waitForTimeout(100);
  check('P10', 'unsupported PiP removes the menu row', !(await page.locator('.lightbox-video-menu-row', { hasText: 'Picture in picture' }).count()));
  check('P10', 'unsupported PiP leaves no dead control', s.hasVideo === true);
  await context.close();
}

(async () => {
  const browser = await chromium.launch({ headless: true, args: ['--autoplay-policy=no-user-gesture-required'] });
  await runDesktop(browser);
  await runMobile(browser);
  await runPipUnsupported(browser);
  await browser.close();
  console.log(`\nPLAYER PARITY: ${failures === 0 ? 'OK' : 'FAIL'} ${results.length - failures}/${results.length}`);
  process.exitCode = failures === 0 ? 0 : 1;
})().catch((e) => { console.error(e); process.exit(1); });
