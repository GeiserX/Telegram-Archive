#!/usr/bin/env node
// Regression for the lightbox video's centre control and its interaction with
// the double-tap seek. Android's PhotoViewer draws a large pause disc over the
// clip while the controls are up; this viewer deliberately never does, so the
// picture stays clear. The centre button is therefore only the "play" affordance
// shown while paused/blocked/ended, and it must be inert while hidden.
//
// Runs against a real viewer and a fixture with two videos (120 s and 5 s).
// Environment:
//   PLAYER_URL     default http://127.0.0.1:8942
//   PLAYER_CHAT    default x1FNRQEPLzFPcJRx-9a_Eg
//   PLAYER_MSG     default 118919 (120 s clip)
//   PLAYER_SHORT   default 118918 (5 s clip)
//   PLAYER_SHOTS   optional screenshot directory (default: none)
//   PLAYER_TIMEOUT default 60000 (per wait)

import { mkdir } from 'node:fs/promises';
import { resolve } from 'node:path';
import { chromium } from 'playwright';

const BASE = (process.env.PLAYER_URL || 'http://127.0.0.1:8942').replace(/\/+$/, '');
const CHAT = process.env.PLAYER_CHAT || 'x1FNRQEPLzFPcJRx-9a_Eg';
const MSG = Number(process.env.PLAYER_MSG || 118919);
const SHORT = Number(process.env.PLAYER_SHORT || 118918);
const SHOTS = process.env.PLAYER_SHOTS ? resolve(process.env.PLAYER_SHOTS) : '';
const TIMEOUT = Number(process.env.PLAYER_TIMEOUT || 60000);

const results = [];
let failures = 0;

function check(name, ok, detail) {
  results.push({ name, ok: !!ok, detail });
  if (!ok) failures++;
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail === undefined ? '' : ' :: ' + JSON.stringify(detail)}`);
}

const fixtureNoise = (text) =>
  /Failed to load resource: the server responded with a status of 404|Failed to load image|net::ERR_ABORTED/.test(text);

async function videoState(page) {
  return page.evaluate(() => {
    const v = document.querySelector('.lightbox-video-stage video');
    const stage = document.querySelector('.lightbox-video-stage');
    const controls = document.querySelector('.lightbox-video-controls');
    const center = document.querySelector('.lightbox-video-center');
    const centerBtn = document.querySelector('.lightbox-video-center-btn');
    const toast = document.querySelector('.lightbox-video-seek-toast');
    const seek = document.querySelector('.lightbox-video-seek');
    const caption = document.querySelector('.lightbox-caption');
    const b = centerBtn?.getBoundingClientRect();
    const c = controls?.getBoundingClientRect();
    const cap = caption?.getBoundingClientRect();
    let hit = null;
    if (b) {
      const x = b.left + b.width / 2;
      const y = b.top + b.height / 2;
      const el = document.elementFromPoint(x, y);
      hit = el ? (el.className?.baseVal || el.className || el.tagName) : null;
    }
    return {
      hasLightbox: !!document.querySelector('.lightbox'),
      hasVideo: !!v,
      src: v?.currentSrc || null,
      time: v ? Math.round(v.currentTime * 1000) / 1000 : null,
      duration: v && Number.isFinite(v.duration) ? Math.round(v.duration * 1000) / 1000 : null,
      paused: v?.paused ?? null,
      ended: v?.ended ?? null,
      controlsHidden: controls?.classList.contains('is-hidden') ?? null,
      controlsInert: controls?.inert ?? null,
      centerHidden: center?.classList.contains('is-hidden') ?? null,
      centerInert: center?.inert ?? null,
      centerAriaHidden: center?.getAttribute('aria-hidden') ?? null,
      centerOpacity: center ? getComputedStyle(center).opacity : null,
      centerLabel: centerBtn?.getAttribute('aria-label') ?? null,
      centerWidth: b ? Math.round(b.width) : null,
      centerRect: b ? { left: b.left, top: b.top, right: b.right, bottom: b.bottom } : null,
      controlsRect: c ? { left: c.left, top: c.top, right: c.right, bottom: c.bottom } : null,
      captionRect: cap ? { left: cap.left, top: cap.top, right: cap.right, bottom: cap.bottom } : null,
      centerHit: hit,
      stageFocused: document.activeElement === stage,
      toast: toast?.innerText || null,
      seekAriaText: seek?.getAttribute('aria-valuetext') || null,
      zoom: visualViewport?.scale ?? null,
    };
  });
}

async function waitFor(page, predicate, timeout = TIMEOUT, arg = null) {
  await page.waitForFunction(predicate, arg, { timeout });
}

async function waitForCenter(page, hidden, timeout = TIMEOUT) {
  await page.waitForFunction((expected) => {
    const c = document.querySelector('.lightbox-video-center');
    return !!c && c.classList.contains('is-hidden') === expected && c.inert === expected;
  }, hidden, { timeout });
}

async function openVideo(page, msg = MSG) {
  await page.goto(`${BASE}/?chat=${CHAT}&msg=${msg}`, { waitUntil: 'networkidle', timeout: TIMEOUT });
  const tile = page.locator(`[data-album-message-id="${msg}"]`);
  await tile.waitFor({ state: 'visible', timeout: TIMEOUT });
  await tile.scrollIntoViewIfNeeded();
  await tile.click();
  await page.locator('.lightbox-video-stage video').waitFor({ state: 'visible', timeout: TIMEOUT });
  await waitFor(page, () => {
    const v = document.querySelector('.lightbox-video-stage video');
    return v && Number.isFinite(v.duration) && v.duration > 0;
  });
  await page.waitForTimeout(700);
}

async function setTime(page, time, pause = true) {
  await page.evaluate(({ time, pause }) => {
    const v = document.querySelector('.lightbox-video-stage video');
    if (!v) return;
    if (pause) v.pause();
    v.currentTime = time;
  }, { time, pause });
  await page.waitForTimeout(250);
}

async function screenshot(page, name) {
  if (!SHOTS) return;
  await mkdir(SHOTS, { recursive: true });
  await page.screenshot({ path: resolve(SHOTS, name) });
}

async function assertPlayingCenterHidden(page, label) {
  const s = await videoState(page);
  check(`${label}: clip is playing`, s.paused === false, s.paused);
  check(`${label}: centre control hidden while playing`, s.centerHidden === true, s.centerHidden);
  check(`${label}: centre control inert`, s.centerInert === true, s.centerInert);
  check(`${label}: centre control aria-hidden`, s.centerAriaHidden === 'true', s.centerAriaHidden);
  check(`${label}: centre control fully transparent`, s.centerOpacity === '0', s.centerOpacity);
  check(`${label}: central disc does not intercept the picture`, s.centerHit !== 'lightbox-video-center-btn', s.centerHit);
  return s;
}

async function runDesktop(browser) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
  const page = await context.newPage();
  const consoleErrors = [];
  const pageErrors = [];
  page.on('console', (m) => { if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 400)); });
  page.on('pageerror', (e) => pageErrors.push(String(e.message).slice(0, 400)));

  await openVideo(page);
  const playing = await assertPlayingCenterHidden(page, 'desktop open');
  check('desktop: viewer width is 1280', (await page.evaluate(() => document.querySelector('.lightbox').clientWidth)) === 1280);
  check('desktop: controls are visible right after opening', playing.controlsHidden === false, playing.controlsHidden);
  await screenshot(page, 'after-desktop-playing.png');

  // Android V8: a clip tap only toggles the bars; the bottom bar pauses and
  // then the centre play button appears.
  await page.locator('.lightbox-video-btn[aria-label="Pause"]').click();
  await page.waitForTimeout(420);
  const paused = await videoState(page);
  check('desktop: bottom pause pauses the clip', paused.paused === true, paused.paused);
  await waitForCenter(page, false);
  await page.waitForTimeout(250);
  const shown = await videoState(page);
  check('desktop: centre play appears after pause', shown.centerHidden === false, shown.centerHidden);
  check('desktop: centre play is not inert when shown', shown.centerInert === false, shown.centerInert);
  check('desktop: centre play has no aria-hidden when shown', shown.centerAriaHidden === null, shown.centerAriaHidden);
  check('desktop: centre play is opaque', shown.centerOpacity === '1', shown.centerOpacity);
  check('desktop: centre label is Play', shown.centerLabel === 'Play', shown.centerLabel);
  check('desktop: centre play is 64 px, not the old 76 px', shown.centerWidth === 64, shown.centerWidth);
  await screenshot(page, 'after-desktop-paused.png');

  // First frame, never played: it is simply the paused state.
  await setTime(page, 0, true);
  await waitForCenter(page, false);
  check('desktop: first frame not played shows centre play', (await videoState(page)).centerHidden === false);

  // Autoplay refused: the click starts a play() that rejects. The hint and
  // the centre play must stay up; a second click after the block clears works.
  await page.evaluate(() => {
    window.__origMediaPlay = HTMLMediaElement.prototype.play;
    HTMLMediaElement.prototype.play = () => Promise.reject(new DOMException('NotAllowedError', 'NotAllowedError'));
  });
  await page.locator('.lightbox-video-center-btn').click();
  await page.waitForTimeout(400);
  const blocked = await videoState(page);
  check('desktop: blocked autoplay stays paused', blocked.paused === true, blocked.paused);
  check('desktop: blocked autoplay keeps centre play', blocked.centerHidden === false, blocked.centerHidden);
  check('desktop: blocked autoplay shows the hint', await page.locator('.lightbox-video-hint').isVisible(), 'hint not visible');
  await page.evaluate(() => { HTMLMediaElement.prototype.play = window.__origMediaPlay; });

  // Clicking the centre button resumes playback and hides it again.
  await page.locator('.lightbox-video-center-btn').click();
  await page.waitForTimeout(350);
  const resumed = await videoState(page);
  check('desktop: centre play resumes playback', resumed.paused === false, resumed.paused);
  check('desktop: centre hides again on resume', resumed.centerHidden === true, resumed.centerHidden);
  check('desktop: focus leaves the now-inert centre button', resumed.stageFocused === true, resumed.stageFocused);
  check('desktop: bottom bar pause button still says Pause', (await page.locator('.lightbox-video-btn').first().getAttribute('aria-label')) === 'Pause');

  // The bottom bar still pauses and plays.
  await page.locator('.lightbox-video-btn').first().click();
  await page.waitForTimeout(250);
  const bottomPaused = await videoState(page);
  check('desktop: bottom bar pause pauses', bottomPaused.paused === true, bottomPaused.paused);
  await waitForCenter(page, false);
  check('desktop: centre play appears after bottom-bar pause', (await videoState(page)).centerHidden === false);
  await page.locator('.lightbox-video-btn').first().click();
  await page.waitForTimeout(300);
  const bottomPlayed = await videoState(page);
  check('desktop: bottom bar play resumes', bottomPlayed.paused === false, bottomPlayed.paused);
  check('desktop: centre hides after bottom-bar play', bottomPlayed.centerHidden === true, bottomPlayed.centerHidden);

  // Double tap seek still works while playing, and the centre never flashes.
  await setTime(page, 2, false);
  const beforeRight = await videoState(page);
  check('desktop: clip playing before right double tap', beforeRight.paused === false, beforeRight.paused);
  await page.mouse.dblclick(1100, 420);
  await page.waitForTimeout(60);
  const duringRight = await videoState(page);
  check('desktop: centre stays hidden 60 ms after right double tap', duringRight.centerHidden === true && duringRight.centerOpacity === '0', { hidden: duringRight.centerHidden, opacity: duringRight.centerOpacity });
  await page.waitForTimeout(400);
  const right = await videoState(page);
  check('desktop: t=2 right double tap -> 12 (playing)', right.time >= 11.9 && right.time <= 13.0, right.time);
  check('desktop: right double tap keeps playing', right.paused === false, right.paused);
  check('desktop: right double tap shows +10s flash', right.toast === '+10s', right.toast);
  check('desktop: centre stays hidden after right double tap', right.centerHidden === true, right.centerHidden);
  check('desktop: right double tap still playing no centre occlusion', right.centerOpacity === '0', right.centerOpacity);

  await setTime(page, 100, false);
  await page.mouse.dblclick(200, 420);
  await page.waitForTimeout(450);
  const left = await videoState(page);
  check('desktop: t=100 left double tap -> 90 (playing)', left.time >= 89.9 && left.time <= 91.5, left.time);
  check('desktop: left double tap keeps playing', left.paused === false, left.paused);
  check('desktop: centre stays hidden after left double tap', left.centerHidden === true, left.centerHidden);

  // Middle third: no seek and no toggle.
  await setTime(page, 60, false);
  await page.mouse.dblclick(640, 420);
  await page.waitForTimeout(420);
  const middle = await videoState(page);
  check('desktop: middle double tap does not seek', middle.time >= 60 && middle.time <= 61.3, middle.time);
  check('desktop: middle double tap keeps playing', middle.paused === false, middle.paused);
  check('desktop: middle double tap keeps centre hidden', middle.centerHidden === true, middle.centerHidden);

  // Guards: last 10 s refuses forward, first second refuses backward.
  await setTime(page, 115, false);
  await page.mouse.dblclick(1100, 420);
  await page.waitForTimeout(420);
  const nearEnd = await videoState(page);
  check('desktop: last-10s guard keeps t=115', nearEnd.time >= 114.9 && nearEnd.time <= 116.0, nearEnd.time);
  check('desktop: last-10s guard shows no flash', nearEnd.toast === null, nearEnd.toast);
  await setTime(page, 0.5, false);
  await page.mouse.dblclick(200, 420);
  await page.waitForTimeout(420);
  const nearStart = await videoState(page);
  check('desktop: first-1s guard keeps t≈0.5', nearStart.time >= 0.5 && nearStart.time <= 1.3, nearStart.time);

  // Auto-hide after 3 s while playing; the centre stays hidden. Pausing keeps
  // the controls (and therefore the play button) up past the same delay.
  await page.mouse.move(200, 420);
  await page.waitForTimeout(300);
  const beforeIdle = await videoState(page);
  check('desktop: controls visible before idle wait', beforeIdle.controlsHidden === false, beforeIdle.controlsHidden);
  await page.waitForTimeout(3300);
  const idle = await videoState(page);
  check('desktop: controls auto-hide after ~3 s of playback', idle.controlsHidden === true, idle.controlsHidden);
  check('desktop: centre stays hidden while idle playing', idle.centerHidden === true, idle.centerHidden);
  check('desktop: centre inert while idle playing', idle.centerInert === true, idle.centerInert);
  await page.mouse.move(640, 790);
  await page.waitForTimeout(250);
  const hover = await videoState(page);
  check('desktop: mouse move brings controls back', hover.controlsHidden === false, hover.controlsHidden);
  check('desktop: centre stays hidden while playing with controls back', hover.centerHidden === true, hover.centerHidden);

  // Paused: controls never auto-hide, and the play button stays.
  await page.locator('.lightbox-video-btn[aria-label="Pause"]').click();
  await page.waitForTimeout(420);
  await waitForCenter(page, false);
  const pausedStable = await videoState(page);
  check('desktop: paused clip shows centre play', pausedStable.centerHidden === false);
  await page.waitForTimeout(3300);
  const pausedLong = await videoState(page);
  check('desktop: paused controls stay visible after 3 s', pausedLong.controlsHidden === false, pausedLong.controlsHidden);
  check('desktop: paused centre play stays visible after 3 s', pausedLong.centerHidden === false, pausedLong.centerHidden);

  // End of clip: play icon returns and restarts from zero.
  await page.evaluate(() => {
    const v = document.querySelector('.lightbox-video-stage video');
    v.currentTime = Math.max(0, v.duration - 0.05);
    v.play();
  });
  await waitFor(page, () => document.querySelector('.lightbox-video-stage video')?.ended === true, 10000);
  await page.waitForTimeout(300);
  const ended = await videoState(page);
  check('desktop: ended clip shows centre play', ended.centerHidden === false, ended.centerHidden);
  check('desktop: centre label is Play at end', ended.centerLabel === 'Play', ended.centerLabel);
  await page.locator('.lightbox-video-center-btn').click();
  await page.waitForTimeout(350);
  const restarted = await videoState(page);
  check('desktop: centre play restarts an ended clip', restarted.paused === false && restarted.time < 2, { paused: restarted.paused, time: restarted.time });
  check('desktop: centre hides again after restart', restarted.centerHidden === true, restarted.centerHidden);

  const unexpected = consoleErrors.filter((t) => !fixtureNoise(t));
  check('desktop: no unexpected console errors', unexpected.length === 0, unexpected.slice(0, 5));
  check('desktop: no page errors', pageErrors.length === 0, pageErrors.slice(0, 5));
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
  const playing = await assertPlayingCenterHidden(page, 'mobile open');
  check('mobile: viewer width is 390', (await page.evaluate(() => document.querySelector('.lightbox').clientWidth)) === 390);
  await screenshot(page, 'after-mobile-playing.png');

  const videoRect = await page.evaluate(() => {
    const b = document.querySelector('.lightbox-video-stage video').getBoundingClientRect();
    return { x: b.x, y: b.y, w: b.width, h: b.height };
  });
  const midX = Math.round(videoRect.x + videoRect.w / 2);
  const midY = Math.round(videoRect.y + videoRect.h / 2);

  await page.locator('.lightbox-video-btn[aria-label="Pause"]').tap();
  await page.waitForTimeout(420);
  await waitForCenter(page, false);
  const paused = await videoState(page);
  check('mobile: bottom pause pauses', paused.paused === true, paused.paused);
  check('mobile: centre play appears after tap pause', paused.centerHidden === false, paused.centerHidden);
  check('mobile: centre play is 64 px', paused.centerWidth === 64, paused.centerWidth);
  check('mobile: centre play does not overlap the bottom bar', !paused.controlsRect || paused.centerRect.bottom < paused.controlsRect.top, { center: paused.centerRect, controls: paused.controlsRect });
  check('mobile: centre play does not overlap the caption', !paused.captionRect || paused.centerRect.bottom < paused.captionRect.top, { center: paused.centerRect, caption: paused.captionRect });
  check('mobile: centre play is above the bottom edge', paused.centerRect.bottom < 844, paused.centerRect.bottom);
  await screenshot(page, 'after-mobile-paused.png');
  const buttonRect = await page.evaluate(() => {
    const b = document.querySelector('.lightbox-video-center-btn').getBoundingClientRect();
    return { x: b.x + b.width / 2, y: b.y + b.height / 2 };
  });
  await page.touchscreen.tap(Math.round(buttonRect.x), Math.round(buttonRect.y));
  await page.waitForTimeout(400);
  check('mobile: tapping centre play resumes', (await videoState(page)).paused === false);
  check('mobile: centre hides after tap resume', (await videoState(page)).centerHidden === true);

  // Touch double tap still seeks; the centre does not flash.
  await setTime(page, 2, false);
  await page.touchscreen.tap(Math.round(videoRect.x + videoRect.w - 18), midY);
  await page.waitForTimeout(80);
  const betweenTaps = await videoState(page);
  check('mobile: centre hidden between double-tap taps', betweenTaps.centerHidden === true, betweenTaps.centerHidden);
  await page.touchscreen.tap(Math.round(videoRect.x + videoRect.w - 18), midY);
  await page.waitForTimeout(80);
  const afterTaps = await videoState(page);
  check('mobile: centre hidden right after double tap', afterTaps.centerHidden === true && afterTaps.centerOpacity === '0', { hidden: afterTaps.centerHidden, opacity: afterTaps.centerOpacity });
  await page.waitForTimeout(350);
  const mobileRight = await videoState(page);
  check('mobile: t=2 right double tap -> 12 (playing)', mobileRight.time >= 11.9 && mobileRight.time <= 13.0, mobileRight.time);
  check('mobile: right double tap keeps playing', mobileRight.paused === false, mobileRight.paused);
  check('mobile: right double tap keeps centre hidden', mobileRight.centerHidden === true, mobileRight.centerHidden);
  check('mobile: double tap does not page-zoom', mobileRight.zoom === 1, mobileRight.zoom);

  // Auto-hide on touch playback: a clip tap only toggles the bars; keyboard
  // pause shows the centre, then the centre play resumes and the bars hide.
  await page.locator('.lightbox-video-stage').focus();
  await page.keyboard.press('k');
  await page.waitForTimeout(420);
  await waitForCenter(page, false);
  const tapPaused = await videoState(page);
  check('mobile: keyboard pause shows the centre', tapPaused.paused === true, tapPaused.paused);
  check('mobile: centre play appears on that pause', tapPaused.centerHidden === false, tapPaused.centerHidden);
  await page.touchscreen.tap(Math.round(buttonRect.x), Math.round(buttonRect.y));
  await page.waitForTimeout(420);
  const resumed = await videoState(page);
  check('mobile: centre play resumes', resumed.paused === false, resumed.paused);
  check('mobile: centre hides after centre-tap resume', resumed.centerHidden === true, resumed.centerHidden);
  await page.waitForTimeout(3300);
  const idle = await videoState(page);
  check('mobile: controls auto-hide while playing', idle.controlsHidden === true, idle.controlsHidden);
  check('mobile: centre stays hidden while idle playing', idle.centerHidden === true, idle.centerHidden);

  // A 5 s clip cannot double-tap seek; still no centre flash.
  await openVideo(page, SHORT);
  check('mobile: 5 s clip autoplays', (await videoState(page)).paused === false);
  await setTime(page, 2, false);
  await page.touchscreen.tap(Math.round(videoRect.x + videoRect.w - 18), midY);
  await page.waitForTimeout(80);
  await page.touchscreen.tap(Math.round(videoRect.x + videoRect.w - 18), midY);
  await page.waitForTimeout(420);
  const short = await videoState(page);
  check('mobile: 5 s clip double tap does not seek', short.time >= 2.0 && short.time <= 2.9, short.time);
  check('mobile: 5 s clip keeps centre hidden', short.centerHidden === true, short.centerHidden);

  const unexpected = consoleErrors.filter((t) => !fixtureNoise(t));
  check('mobile: no unexpected console errors', unexpected.length === 0, unexpected.slice(0, 5));
  check('mobile: no page errors', pageErrors.length === 0, pageErrors.slice(0, 5));
  await context.close();
}

(async () => {
  const browser = await chromium.launch({ headless: true, args: ['--autoplay-policy=no-user-gesture-required'] });
  await runDesktop(browser);
  await runMobile(browser);
  await browser.close();
  console.log(`\nPLAYER CENTRE: ${failures === 0 ? 'OK' : 'FAIL'} ${results.length - failures}/${results.length}`);
  process.exitCode = failures === 0 ? 0 : 1;
})().catch((e) => { console.error(e); process.exit(1); });
