#!/usr/bin/env node
// Video double-tap zoom regression, matching Android PhotoViewer.onDoubleTap:
// seek in the left/right thirds when it can apply; otherwise fall through to
// the zoom branch (animateTo(3.0f)). The transform belongs to the <video> only,
// so the controls, caption, arrows and centre play button never scale.
//
// Environment:
//   PLAYER_URL     default http://127.0.0.1:8943
//   PLAYER_CHAT    default x1FNRQEPLzFPcJRx-9a_Eg
//   PLAYER_MSG     default 118919 (120 s clip)
//   PLAYER_SHORT   default 118918 (5 s clip)
//   PLAYER_SHOTS   optional screenshot directory
//   PLAYER_TIMEOUT default 60000

import { mkdir } from 'node:fs/promises';
import { resolve } from 'node:path';
import { chromium } from 'playwright';

const BASE = (process.env.PLAYER_URL || 'http://127.0.0.1:8943').replace(/\/+$/, '');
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

async function state(page) {
  return page.evaluate(() => {
    const v = document.querySelector('.lightbox-video-stage video');
    const controls = document.querySelector('.lightbox-video-controls');
    const center = document.querySelector('.lightbox-video-center');
    const centerBtn = document.querySelector('.lightbox-video-center-btn');
    const caption = document.querySelector('.lightbox-caption');
    const prev = document.querySelector('.lightbox-arrow');
    const img = document.querySelector('.lightbox img');
    const b = centerBtn?.getBoundingClientRect();
    const c = controls?.getBoundingClientRect();
    const cap = caption?.getBoundingClientRect();
    const arrow = prev?.getBoundingClientRect();
    return {
      hasLightbox: !!document.querySelector('.lightbox'),
      hasVideo: !!v,
      src: v?.currentSrc || null,
      paused: v?.paused ?? null,
      time: v ? Math.round(v.currentTime * 1000) / 1000 : null,
      duration: v && Number.isFinite(v.duration) ? Math.round(v.duration * 1000) / 1000 : null,
      videoTransform: v?.style.transform || null,
      videoOrigin: v?.style.transformOrigin || null,
      videoWidth: v ? Math.round(v.getBoundingClientRect().width) : null,
      controlsHidden: controls?.classList.contains('is-hidden') ?? null,
      controlsTransform: controls ? getComputedStyle(controls).transform : null,
      controlsRect: c ? { left: c.left, top: c.top, right: c.right, bottom: c.bottom } : null,
      centerHidden: center?.classList.contains('is-hidden') ?? null,
      centerTransform: center ? getComputedStyle(center).transform : null,
      centerRect: b ? { left: b.left, top: b.top, right: b.right, bottom: b.bottom } : null,
      captionRect: cap ? { left: cap.left, top: cap.top, right: cap.right, bottom: cap.bottom } : null,
      arrowRect: arrow ? { left: arrow.left, top: arrow.top, width: arrow.width, height: arrow.height } : null,
      imageStyle: img?.style.transform || null,
      imageLabel: document.querySelector('.lightbox-zoom-control button:nth-child(2)')?.innerText || null,
      toast: document.querySelector('.lightbox-video-seek-toast')?.innerText || null,
      zoomPage: visualViewport?.scale ?? null,
      centerHit: b ? (() => {
        const x = b.left + b.width / 2;
        const y = b.top + b.height / 2;
        const el = document.elementFromPoint(x, y);
        return el ? (el.className?.baseVal || el.className || el.tagName) : null;
      })() : null,
    };
  });
}

async function waitFor(page, predicate, timeout = TIMEOUT, arg = null) {
  await page.waitForFunction(predicate, arg, { timeout });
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

async function zoomTo(page, scale, timeout = 5000) {
  // Wait for the computed transform too: the .22 s CSS transition must finish
  // before measuring the picture size or the next zoom origin.
  await waitFor(page, (expected) => {
    const v = document.querySelector('.lightbox-video-stage video');
    if (!v || v.style.transform !== `scale(${expected})`) return false;
    const matrix = getComputedStyle(v).transform;
    if (expected === 1) return matrix === 'none' || matrix === 'matrix(1, 0, 0, 1, 0, 0)';
    const values = (matrix.match(/matrix\(([^)]+)\)/) || [])[1];
    return !!values && Math.abs(parseFloat(values.split(',')[0]) - expected) < 0.01;
  }, timeout, scale);
  await page.waitForTimeout(120);
}

function assertScale(s, scale, label) {
  check(`${label}: scale ${scale}`, s.videoTransform === `scale(${scale})`, s.videoTransform);
}

async function openPhoto(page) {
  const photo = page.locator('button[aria-label^="Open photo"]').first();
  await photo.waitFor({ state: 'visible', timeout: TIMEOUT });
  await photo.click();
  await page.locator('.lightbox img').waitFor({ state: 'visible', timeout: TIMEOUT });
  await page.waitForTimeout(400);
}

async function runDesktop(browser) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, locale: 'en-US' });
  const page = await context.newPage();
  const consoleErrors = [];
  const pageErrors = [];
  page.on('console', (m) => { if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 400)); });
  page.on('pageerror', (e) => pageErrors.push(String(e.message).slice(0, 400)));

  await openVideo(page);
  const base = await state(page);
  check('desktop: opens playing', base.paused === false, base.paused);
  assertScale(base, 1, 'desktop open');
  check('desktop: controls visible', base.controlsHidden === false, base.controlsHidden);
  check('desktop: centre hidden while playing', base.centerHidden === true, base.centerHidden);

  // Middle double tap: 3x around the tapped point, still playing.
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 3);
  const zoomed = await state(page);
  assertScale(zoomed, 3, 'desktop middle double tap');
  check('desktop: middle zoom keeps playing', zoomed.paused === false, zoomed.paused);
  check('desktop: middle zoom advances playback', zoomed.time > base.time, { before: base.time, after: zoomed.time });
  check('desktop: middle zoom is centred on the tap point', zoomed.videoOrigin === '50% 50%', zoomed.videoOrigin);
  check('desktop: middle zoom leaves controls visible', zoomed.controlsHidden === false, zoomed.controlsHidden);
  check('desktop: middle zoom hides the centre disc', zoomed.centerHidden === true, zoomed.centerHidden);
  check('desktop: video is really scaled 3x', zoomed.videoWidth >= base.videoWidth * 2.9, { before: base.videoWidth, after: zoomed.videoWidth });
  check('desktop: controls are not scaled', zoomed.controlsTransform === base.controlsTransform && JSON.stringify(zoomed.controlsRect) === JSON.stringify(base.controlsRect), { transform: zoomed.controlsTransform, before: base.controlsRect, after: zoomed.controlsRect });
  check('desktop: centre disc is not scaled', zoomed.centerTransform === base.centerTransform && JSON.stringify(zoomed.centerRect) === JSON.stringify(base.centerRect), { transform: zoomed.centerTransform, before: base.centerRect, after: zoomed.centerRect });
  check('desktop: caption is not scaled', JSON.stringify(zoomed.captionRect) === JSON.stringify(base.captionRect), { before: base.captionRect, after: zoomed.captionRect });
  check('desktop: arrows are not scaled', JSON.stringify(zoomed.arrowRect) === JSON.stringify(base.arrowRect), { before: base.arrowRect, after: zoomed.arrowRect });
  await screenshot(page, 'after-desktop-video-zoom.png');

  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);
  const reset = await state(page);
  assertScale(reset, 1, 'desktop second middle double tap');
  check('desktop: reset keeps playing', reset.paused === false, reset.paused);
  check('desktop: reset restores the picture size', reset.videoWidth === base.videoWidth, { before: base.videoWidth, after: reset.videoWidth });
  await screenshot(page, 'after-desktop-video-zoom-reset.png');

  // Origin follows a non-centred middle tap (still inside the middle third).
  await page.mouse.dblclick(500, 350);
  await zoomTo(page, 3);
  const off = await state(page);
  assertScale(off, 3, 'desktop off-centre middle double tap');
  const [originX, originY] = (off.videoOrigin || '').split(' ').map((value) => parseFloat(value));
  check('desktop: zoom origin x follows the tap', Math.abs(originX - 37.85) < 0.5, off.videoOrigin);
  check('desktop: zoom origin y follows the tap', Math.abs(originY - 42.28) < 0.5, off.videoOrigin);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);

  // Seek thirds still seek and never zoom.
  await setTime(page, 100, false);
  await page.mouse.dblclick(200, 400);
  await page.waitForTimeout(320);
  const left = await state(page);
  assertScale(left, 1, 'desktop left double tap');
  check('desktop: left double tap seeks -10 s', left.time >= 89.9 && left.time <= 91.8, left.time);
  check('desktop: left double tap keeps playing', left.paused === false, left.paused);
  check('desktop: left double tap shows its flash', left.toast === '−10s', left.toast);

  await setTime(page, 2, false);
  await page.mouse.dblclick(1100, 400);
  await page.waitForTimeout(320);
  const right = await state(page);
  assertScale(right, 1, 'desktop right double tap');
  check('desktop: right double tap seeks +10 s', right.time >= 11.9 && right.time <= 13.5, right.time);
  check('desktop: right double tap keeps playing', right.paused === false, right.paused);
  check('desktop: right double tap shows its flash', right.toast === '+10s', right.toast);

  // Last 10 s cannot seek: official falls through to zoom, no clamp.
  await setTime(page, 115, false);
  await page.mouse.dblclick(1100, 400);
  await zoomTo(page, 3);
  const nearEnd = await state(page);
  check('desktop: last-10s right tap does not seek', nearEnd.time >= 114.9 && nearEnd.time <= 116.3, nearEnd.time);
  check('desktop: last-10s right tap falls through to zoom', nearEnd.videoTransform === 'scale(3)', nearEnd.videoTransform);
  check('desktop: last-10s zoom shows no seek flash', nearEnd.toast === null, nearEnd.toast);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);

  // The first-second backward guard is consumed by the official seek branch,
  // so it neither seeks nor zooms.
  await setTime(page, 0.5, false);
  await page.mouse.dblclick(200, 400);
  await page.waitForTimeout(320);
  const nearStart = await state(page);
  assertScale(nearStart, 1, 'desktop first-1s guard');
  check('desktop: first-1s left tap does not seek', nearStart.time >= 0.5 && nearStart.time <= 1.4, nearStart.time);
  check('desktop: first-1s guard does not zoom', nearStart.videoTransform === 'scale(1)', nearStart.videoTransform);

  // Hidden controls cannot seek; the same double tap zooms.
  await setTime(page, 60, false);
  await page.waitForTimeout(3300);
  const idle = await state(page);
  check('desktop: controls auto-hide before the hidden-bar tap', idle.controlsHidden === true, idle.controlsHidden);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 3);
  const hiddenZoom = await state(page);
  check('desktop: hidden-bar double tap zooms', hiddenZoom.videoTransform === 'scale(3)', hiddenZoom.videoTransform);
  check('desktop: hidden-bar double tap keeps playing', hiddenZoom.paused === false, hiddenZoom.paused);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);

  // A paused, zoomed clip still shows its fixed centre play button and the
  // controls; clicking those resumes without touching the zoom.
  await setTime(page, 60, true);
  await page.mouse.dblclick(700, 300);
  await zoomTo(page, 3);
  await page.mouse.move(1100, 760);
  await page.waitForTimeout(200);
  const pausedZoom = await state(page);
  check('desktop: paused middle double tap zooms', pausedZoom.videoTransform === 'scale(3)', pausedZoom.videoTransform);
  check('desktop: paused zoom stays paused', pausedZoom.paused === true, pausedZoom.paused);
  check('desktop: paused zoom keeps centre play visible', pausedZoom.centerHidden === false, pausedZoom.centerHidden);
  check('desktop: paused zoom keeps centre play unscaled', JSON.stringify(pausedZoom.centerRect) === JSON.stringify(base.centerRect), { before: base.centerRect, after: pausedZoom.centerRect });
  await page.locator('.lightbox-video-center-btn').click();
  await page.waitForTimeout(350);
  const afterCenter = await state(page);
  check('desktop: centre play resumes inside zoom', afterCenter.paused === false, afterCenter.paused);
  check('desktop: centre click leaves zoom untouched', afterCenter.videoTransform === 'scale(3)', afterCenter.videoTransform);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);

  // Switching to the next/previous media resets the transform too.
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 3);
  await page.locator('.lightbox-arrow').last().click();
  await page.waitForTimeout(900);
  const switched = await state(page);
  check('desktop: switching media resets video zoom', switched.videoTransform !== 'scale(3)', switched.videoTransform);
  check('desktop: switching media leaves its replacement unscaled', !switched.hasVideo || switched.videoTransform === 'scale(1)', switched.videoTransform);
  await page.locator('.lightbox-arrow').first().click();
  await page.waitForTimeout(900);
  const switchedBack = await state(page);
  check('desktop: switching back reopens the video at 1x', switchedBack.videoTransform === 'scale(1)' || !switchedBack.hasVideo, switchedBack.videoTransform);
  if (!switchedBack.hasVideo) {
    // A neighbouring picture came back instead; ensure it is not left zoomed.
    check('desktop: no media is left zoomed after switching back', !switchedBack.imageStyle?.includes('scale(3)'), switchedBack.imageStyle);
  }

  // Closing and reopening resets the zoom.
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 3);
  await page.locator('.lightbox button[aria-label="Close"]').click();
  await page.locator('.lightbox').waitFor({ state: 'hidden', timeout: 5000 });
  await openVideo(page);
  const reopened = await state(page);
  assertScale(reopened, 1, 'desktop reopen');
  check('desktop: reopening resets video zoom', reopened.videoTransform === 'scale(1)', reopened.videoTransform);

  // Short clips cannot seek and zoom instead.
  await openVideo(page, SHORT);
  check('desktop: 5 s clip opens playing', (await state(page)).paused === false);
  await setTime(page, 2, false);
  await page.mouse.dblclick(1100, 400);
  await zoomTo(page, 3);
  const short = await state(page);
  check('desktop: 5 s clip right tap does not seek', short.time >= 2.0 && short.time <= 3.2, short.time);
  check('desktop: 5 s clip falls through to zoom', short.videoTransform === 'scale(3)', short.videoTransform);
  await page.mouse.dblclick(640, 400);
  await zoomTo(page, 1);

  // Pictures still double-tap zoom (official 3x) and reset.
  await openVideo(page);
  await page.locator('.lightbox button[aria-label="Close"]').click();
  await page.locator('.lightbox').waitFor({ state: 'hidden', timeout: 5000 });
  await openPhoto(page);
  const imgBefore = await state(page);
  check('desktop: picture starts at 1x', imgBefore.imageStyle === 'translate3d(0px, 0px, 0px) scale(1)', imgBefore.imageStyle);
  await page.mouse.dblclick(640, 400);
  await page.waitForTimeout(350);
  const imgZoom = await state(page);
  check('desktop: picture double tap zooms 3x', imgZoom.imageStyle === 'translate3d(0px, 0px, 0px) scale(3)', imgZoom.imageStyle);
  check('desktop: picture zoom label reads 300%', imgZoom.imageLabel === '300%', imgZoom.imageLabel);
  await page.mouse.dblclick(640, 400);
  await page.waitForTimeout(350);
  const imgReset = await state(page);
  check('desktop: picture double tap resets', imgReset.imageStyle === 'translate3d(0px, 0px, 0px) scale(1)', imgReset.imageStyle);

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
  const base = await state(page);
  check('mobile: opens playing', base.paused === false, base.paused);
  check('mobile: starts at 1x', base.videoTransform === 'scale(1)', base.videoTransform);
  const rect = await page.evaluate(() => {
    const b = document.querySelector('.lightbox-video-stage video').getBoundingClientRect();
    return { x: b.x, y: b.y, w: b.width, h: b.height };
  });
  const midX = Math.round(rect.x + rect.w / 2);
  const midY = Math.round(rect.y + rect.h / 2);

  await page.touchscreen.tap(midX, midY);
  await page.waitForTimeout(80);
  await page.touchscreen.tap(midX, midY);
  await zoomTo(page, 3);
  const zoomed = await state(page);
  check('mobile: double tap zooms to 3x', zoomed.videoTransform === 'scale(3)', zoomed.videoTransform);
  check('mobile: zoom keeps playing', zoomed.paused === false, zoomed.paused);
  check('mobile: zoom does not page-zoom', zoomed.zoomPage === 1, zoomed.zoomPage);
  check('mobile: zoom hides the centre disc', zoomed.centerHidden === true, zoomed.centerHidden);
  check('mobile: zoom leaves controls unscaled', zoomed.controlsTransform === base.controlsTransform && JSON.stringify(zoomed.controlsRect) === JSON.stringify(base.controlsRect), { transform: zoomed.controlsTransform, before: base.controlsRect, after: zoomed.controlsRect });
  check('mobile: zoom leaves the caption unscaled', JSON.stringify(zoomed.captionRect) === JSON.stringify(base.captionRect), { before: base.captionRect, after: zoomed.captionRect });
  await screenshot(page, 'after-mobile-video-zoom.png');

  await page.touchscreen.tap(midX, midY);
  await page.waitForTimeout(80);
  await page.touchscreen.tap(midX, midY);
  await zoomTo(page, 1);
  check('mobile: second double tap resets', (await state(page)).videoTransform === 'scale(1)');

  await setTime(page, 2, false);
  await page.touchscreen.tap(Math.round(rect.x + rect.w - 18), midY);
  await page.waitForTimeout(80);
  await page.touchscreen.tap(Math.round(rect.x + rect.w - 18), midY);
  await page.waitForTimeout(380);
  const right = await state(page);
  check('mobile: right double tap seeks +10 s', right.time >= 11.9 && right.time <= 13.5, right.time);
  check('mobile: right double tap does not zoom', right.videoTransform === 'scale(1)', right.videoTransform);

  await openVideo(page, SHORT);
  await page.touchscreen.tap(midX, midY);
  await page.waitForTimeout(80);
  await page.touchscreen.tap(midX, midY);
  await zoomTo(page, 3);
  const short = await state(page);
  check('mobile: 5 s clip middle double tap zooms', short.videoTransform === 'scale(3)', short.videoTransform);
  check('mobile: 5 s clip zoom keeps playing', short.paused === false, short.paused);
  // A horizontal swipe while the video is 3x still changes media, and the
  // newly opened clip starts at 1x.
  const beforeSwipe = await state(page);
  const client = await context.newCDPSession(page);
  await client.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x: 320, y: midY }] });
  for (const x of [280, 240, 200, 160, 120, 80]) {
    await client.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x, y: midY }] });
    await page.waitForTimeout(16);
  }
  await client.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
  await page.waitForTimeout(900);
  const afterSwipe = await state(page);
  check('mobile: a swipe while zoomed changes media', afterSwipe.src !== beforeSwipe.src || !afterSwipe.hasVideo, { before: beforeSwipe.src, after: afterSwipe.src });
  check('mobile: a swipe while zoomed keeps the lightbox open', afterSwipe.hasLightbox === true, afterSwipe.hasLightbox);
  check('mobile: the swiped-to media is not left zoomed', afterSwipe.videoTransform !== 'scale(3)', afterSwipe.videoTransform);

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
  console.log(`\nVIDEO DOUBLE TAP ZOOM: ${failures === 0 ? 'OK' : 'FAIL'} ${results.length - failures}/${results.length}`);
  process.exitCode = failures === 0 ? 0 : 1;
})().catch((e) => { console.error(e); process.exit(1); });
