#!/usr/bin/env node
// Reproducible scroll-performance probe for the Rust viewer chat timeline.
//
// It drives the real frontend in a real (headless) Chromium at 1280x800,
// scrolls the flex-col-reverse message pane upward with real wheel events,
// and measures what a reader feels:
//
//   * rAF frame gaps (p50 / p95 / max)
//   * Event Timing long tasks (count / total / max)
//   * /messages resource timings (duration / payload)
//   * DOM rows and window-trim removals (MESSAGE_WINDOW_LIMIT)
//   * anchor drift for a row that is visible when the page arrives / trims
//   * optional CDP CPU profile hotspots
//
// Each run does 3 rounds of 40 wheel steps (900 px every 180 ms), starting
// from a freshly opened chat, so the numbers are comparable before/after.
//
// Environment (all optional):
//   SCROLL_URL             default http://127.0.0.1:8972
//   SCROLL_BINARY          default <repo>/target/release/telegram-archive
//   SCROLL_MANAGE_VIEWER   default 1 (start the binary when nothing listens)
//   BACKUP_PATH            default <repo>/tmp/ta-data/backups
//   SCROLL_CHAT_TITLE      default "Profile Chat 1"
//   SCROLL_ROUNDS          default 3
//   SCROLL_WHEELS          default 40 (per round)
//   SCROLL_WHEEL_PX        default 900
//   SCROLL_WHEEL_INTERVAL  default 180 (ms)
//   SCROLL_LABEL           default "run" (used in the output file name)
//   SCROLL_OUT             output directory, default <repo>/tmp/scroll-perf
//   SCROLL_CPU_PROFILE     default 0; 1 profiles round 1 through CDP
//   SCROLL_OPEN_SAMPLE_MS  default 1200; open-probe ends this long after first row
//   SCROLL_OPEN_TARGET_ROWS default 140 (display only; the curve records rows)
//   SCROLL_DISABLE_RIC     default 0; 1 removes requestIdleCallback to test the setTimeout fallback
//   VIEWER_USERNAME / VIEWER_PASSWORD  default admin / testpass
//
// Exit code 0 when the probe collected every round; it prints a Markdown
// summary and writes JSON (plus the CPU profile) to SCROLL_OUT.

import { spawn } from 'node:child_process';
import { createWriteStream } from 'node:fs';
import { mkdir, writeFile } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(HERE, '../..');
const URL_BASE = (process.env.SCROLL_URL || 'http://127.0.0.1:8972').replace(/\/+$/, '');
const BINARY = process.env.SCROLL_BINARY || resolve(ROOT, 'target/release/telegram-archive');
const BACKUP_PATH = process.env.BACKUP_PATH || resolve(ROOT, 'tmp/ta-data/backups');
const CHAT_TITLE = process.env.SCROLL_CHAT_TITLE || 'Profile Chat 1';
const ROUNDS = Number(process.env.SCROLL_ROUNDS || 3);
const WHEELS = Number(process.env.SCROLL_WHEELS || 40);
const WHEEL_PX = Number(process.env.SCROLL_WHEEL_PX || 900);
const WHEEL_INTERVAL = Number(process.env.SCROLL_WHEEL_INTERVAL || 180);
const LABEL = process.env.SCROLL_LABEL || 'run';
const OUT_DIR = resolve(process.env.SCROLL_OUT || resolve(ROOT, 'tmp/scroll-perf'));
const CPU_PROFILE = (process.env.SCROLL_CPU_PROFILE ?? '0') !== '0';
const DISABLE_RIC = (process.env.SCROLL_DISABLE_RIC ?? '0') !== '0';
const OPEN_SAMPLE_MS = Number(process.env.SCROLL_OPEN_SAMPLE_MS || 1200);
const OPEN_TARGET_ROWS = Number(process.env.SCROLL_OPEN_TARGET_ROWS || 140);
const EXTRA_CSS = process.env.SCROLL_EXTRA_CSS || '';
const MANAGE_VIEWER = (process.env.SCROLL_MANAGE_VIEWER ?? '1') !== '0';
const USERNAME = process.env.VIEWER_USERNAME || 'admin';
const PASSWORD = process.env.VIEWER_PASSWORD || 'testpass';
const TIMEOUT = Number(process.env.SCROLL_TIMEOUT_MS || 60000);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

let viewerProcess = null;

async function health() {
  try {
    const res = await fetch(`${URL_BASE}/api/health`, { signal: AbortSignal.timeout(2000) });
    if (!res.ok) return null;
    const body = await res.json();
    return body?.status === 'ok' ? body : null;
  } catch {
    return null;
  }
}

async function waitForHealth(deadlineMs) {
  const until = Date.now() + deadlineMs;
  while (Date.now() < until) {
    const body = await health();
    if (body) return body;
    await sleep(250);
  }
  return null;
}

async function startViewerIfNeeded() {
  const already = await health();
  if (already) return { started: false, health: already };
  if (!MANAGE_VIEWER) throw new Error(`viewer is not answering at ${URL_BASE} and SCROLL_MANAGE_VIEWER=0`);

  await mkdir(OUT_DIR, { recursive: true });
  const logPath = resolve(OUT_DIR, `viewer-${LABEL}.log`);
  const log = createWriteStream(logPath, { flags: 'a' });
  const url = new URL(URL_BASE);
  const port = url.port || '80';
  const host = url.hostname;
  viewerProcess = spawn(BINARY, ['viewer', '--port', port, '--host', host], {
    cwd: ROOT,
    env: {
      ...process.env,
      BACKUP_PATH,
      TA_ASSETS_DIR: resolve(ROOT, 'web'),
      VIEWER_USERNAME: USERNAME,
      VIEWER_PASSWORD: PASSWORD,
      ALLOW_ANONYMOUS_VIEWER: 'false',
      SESSION_DIR: process.env.SESSION_DIR || resolve(OUT_DIR, 'session'),
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  viewerProcess.stdout.pipe(log);
  viewerProcess.stderr.pipe(log);
  const body = await waitForHealth(TIMEOUT);
  if (!body) throw new Error(`viewer did not become healthy at ${URL_BASE}; see ${logPath}`);
  return { started: true, health: body, logPath };
}

function stopViewer() {
  if (!viewerProcess) return;
  try {
    viewerProcess.kill('SIGTERM');
  } catch {
    // already gone
  }
  viewerProcess = null;
}

async function loginIfNeeded(page) {
  await page.goto(`${URL_BASE}/`, { waitUntil: 'domcontentloaded' });
  const login = page.locator('.login-page');
  try {
    await login.waitFor({ state: 'visible', timeout: 3000 });
  } catch {
    // already authenticated (session cookie)
  }
  if (await login.isVisible().catch(() => false)) {
    await page.locator('input[autocomplete="username"]').fill(USERNAME);
    await page.locator('input[autocomplete="current-password"]').fill(PASSWORD);
    await Promise.all([
      page.waitForResponse(
        (r) => r.url().includes('/api/login') && r.request().method() === 'POST',
        { timeout: TIMEOUT },
      ),
      page.locator('form button[type="submit"]').click(),
    ]);
    await login.waitFor({ state: 'hidden', timeout: TIMEOUT });
  }
}

async function applyExtraCss(page) {
  if (EXTRA_CSS) await page.addStyleTag({ content: EXTRA_CSS });
}

async function openChat(page) {
  const rows = page.locator('.chat-row');
  await rows.first().waitFor({ state: 'visible', timeout: TIMEOUT });
  const target = page.locator('.chat-row', { hasText: CHAT_TITLE }).first();
  await target.waitFor({ state: 'visible', timeout: TIMEOUT });

  // Open probe: long tasks and scrollHeight from the click until the first
  // rows have settled. This is the A/B signal for "scrollbar already final?"
  await page.evaluate(() => {
    const w = window;
    w.__openProbe = { clickAt: null, firstRowAt: null, samples: [], longtasks: [], trace: [] };
    w.__openProbeSample = (label) => {
      const c = document.querySelector('.messages-scroll');
      const sample = {
        label,
        t: performance.now(),
        rows: document.querySelectorAll('.message-row').length,
        scrollHeight: c?.scrollHeight ?? 0,
        clientHeight: c?.clientHeight ?? 0,
        scrollTop: c?.scrollTop ?? 0,
        thumb: c && c.scrollHeight ? c.clientHeight / c.scrollHeight : null,
      };
      w.__openProbe.samples.push(sample);
      return sample;
    };
    const observer = new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) {
        w.__openProbe.longtasks.push({ start: entry.startTime, duration: entry.duration, name: entry.name });
      }
    });
    observer.observe({ type: 'longtask', buffered: false });
    w.__openProbeObserver = observer;
  });
  const clickAt = await page.evaluate(() => {
    window.__openProbe.clickAt = performance.now();
    return window.__openProbe.clickAt;
  });
  await target.click();
  await page.waitForFunction(
    () => document.querySelectorAll('.message-row').length > 0,
    null,
    { timeout: TIMEOUT },
  );
  const first = await page.evaluate(() => {
    const sample = window.__openProbeSample('firstRow');
    window.__openProbe.firstRowAt = sample.t;
    const container = document.querySelector('.messages-scroll');
    if (container) {
      window.__openProbe.trace.push({
        label: 'firstRow', t: sample.t, rows: sample.rows,
        scrollHeight: sample.scrollHeight, thumb: sample.thumb,
      });
      let lastRows = sample.rows;
      const traceObserver = new MutationObserver(() => {
        const rows = document.querySelectorAll('.message-row').length;
        if (rows === lastRows) return;
        lastRows = rows;
        window.__openProbe.trace.push({
          label: 'rowsChanged',
          t: performance.now(),
          rows,
          scrollHeight: container.scrollHeight,
          thumb: container.scrollHeight ? container.clientHeight / container.scrollHeight : null,
        });
      });
      traceObserver.observe(container, { childList: true, subtree: true });
      window.__openProbeTraceObserver = traceObserver;
    }
    return sample;
  });
  for (const delay of [100, 300, 1000]) {
    const wait = first.t + delay - Number(await page.evaluate(() => performance.now()));
    if (wait > 0) await sleep(wait);
    await page.evaluate((label) => window.__openProbeSample(label), `+${delay}ms`);
  }
  const settle = Math.max(0, first.t + OPEN_SAMPLE_MS - Number(await page.evaluate(() => performance.now())));
  if (settle > 0) await sleep(settle);
  const open = await page.evaluate(() => {
    window.__openProbeObserver?.disconnect();
    window.__openProbeTraceObserver?.disconnect();
    const p = window.__openProbe;
    const click = p.clickAt;
    const longtasks = p.longtasks.filter((e) => e.start >= click);
    return {
      clickAt: click,
      firstRowAt: p.firstRowAt,
      samples: p.samples,
      trace: p.trace,
      longTasks: {
        count: longtasks.length,
        total: longtasks.reduce((a, e) => a + e.duration, 0),
        max: longtasks.length ? Math.max(...longtasks.map((e) => e.duration)) : 0,
        entries: longtasks.map((e) => ({ start: e.start - click, duration: e.duration })),
      },
    };
  });
  open.firstRowMs = open.firstRowAt - open.clickAt;
  const firstFull = open.trace.find((s) => s.rows >= OPEN_TARGET_ROWS);
  open.full = firstFull || null;
  open.fullAfterFirstMs = firstFull ? firstFull.t - open.firstRowAt : null;
  open.firstRowHeight = open.samples.find((s) => s.label === 'firstRow')?.scrollHeight ?? null;
  const byLabel = Object.fromEntries(open.samples.map((s) => [s.label, s]));
  open.at = {
    firstRow: byLabel.firstRow || null,
    '100': byLabel['+100ms'] || null,
    '300': byLabel['+300ms'] || null,
    '1000': byLabel['+1000ms'] || null,
  };
  await page.locator('.message-bubble').first().waitFor({ state: 'visible', timeout: TIMEOUT });
  await page.waitForFunction(
    () => document.querySelectorAll('.message-row').length >= 40,
    null,
    { timeout: TIMEOUT },
  );
  await sleep(800);
  return open;
}

// In-page collectors. They are installed once per page; a round resets their
// arrays and starts/stops the rAF sampler.
const installCollectors = async (page) => {
  await page.evaluate(() => {
    const w = window;
    w.__scrollProbe = {
      frames: [],
      longtasks: [],
      rafId: null,
      active: false,
      rowsBefore: 0,
      trimEvents: [],
      rowEvents: [],
      twUpdates: [],
    };
    const st = w.__scrollProbe;

    const frameTick = (t) => {
      if (!st.active) return;
      st.frames.push(t);
      st.rafId = requestAnimationFrame(frameTick);
    };
    w.__scrollProbeStart = () => {
      st.frames = [];
      st.active = true;
      st.rafId = requestAnimationFrame(frameTick);
    };
    w.__scrollProbeStop = () => {
      st.active = false;
      if (st.rafId != null) cancelAnimationFrame(st.rafId);
    };

    try {
      const lt = new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          st.longtasks.push({ start: entry.startTime, duration: entry.duration, name: entry.name });
        }
      });
      lt.observe({ type: 'longtask', buffered: false });
      w.__scrollProbeLongTaskObserver = lt;
    } catch (e) {
      w.__scrollProbeLongTaskError = String(e);
    }

    // Track row additions/removals independently of the net row count, so a
    // load(50)+trim(50) paging step is still visible as a trim.
    const container = document.querySelector('.messages-scroll');
    const rowObserver = new MutationObserver((records) => {
      for (const rec of records) {
        for (const node of rec.addedNodes) {
          if (node.nodeType === 1 && node.classList?.contains('message-row')) {
            st.rowEvents.push({ t: performance.now(), kind: 'add', id: node.dataset.msgId });
          }
        }
        for (const node of rec.removedNodes) {
          if (node.nodeType === 1 && node.classList?.contains('message-row')) {
            st.rowEvents.push({ t: performance.now(), kind: 'remove', id: node.dataset.msgId });
          }
        }
      }
    });
    if (container) rowObserver.observe(container, { childList: true });
    w.__scrollProbeRowObserver = rowObserver;

    // Tailwind Play rebuilds its generated stylesheet only when it sees a new
    // class; every rebuild replaces the whole stylesheet and forces a full
    // style recalc. Count those replacements to attribute the cost.
    const generatedStyle = [...document.querySelectorAll('head style')].find(
      (el) => !el.getAttribute('type') && el.textContent.includes('--tw-border-spacing-x'),
    );
    if (generatedStyle) {
      const twObserver = new MutationObserver(() => {
        st.twUpdates.push({ t: performance.now(), bytes: generatedStyle.textContent.length });
      });
      twObserver.observe(generatedStyle, { childList: true, characterData: true, subtree: true });
      w.__scrollProbeTwObserver = twObserver;
      w.__scrollProbeTwBytes = generatedStyle.textContent.length;
    }
  });
};

const resetCollectors = async (page) => {
  await page.evaluate(() => {
    const st = window.__scrollProbe;
    st.frames = [];
    st.longtasks = [];
    st.rowEvents = [];
    st.trimEvents = [];
    st.twUpdates = [];
    window.performance.clearResourceTimings();
    window.__scrollProbeStart();
  });
};

const stopCollectors = async (page) => {
  await page.evaluate(() => window.__scrollProbeStop());
};

// A row near the middle of the scrollport, measured as {id, top}. Using the
// middle (not the DOM's first row) means the row survives a newest-side trim.
const probeAnchor = async (page) =>
  page.evaluate(() => {
    const container = document.querySelector('.messages-scroll');
    if (!container) return null;
    const box = container.getBoundingClientRect();
    const cx = box.left + box.width / 2;
    const cy = box.top + box.height / 2;
    const hit = document.elementFromPoint(cx, cy)?.closest?.('.message-row[data-msg-id]');
    let row = hit && container.contains(hit) ? hit : null;
    if (!row) {
      let best = Infinity;
      for (const candidate of container.querySelectorAll('.message-row[data-msg-id]')) {
        const b = candidate.getBoundingClientRect();
        if (b.bottom <= box.top || b.top >= box.bottom) continue;
        const d = Math.abs((b.top + b.bottom) / 2 - cy);
        if (d < best) {
          best = d;
          row = candidate;
        }
      }
    }
    if (!row) return null;
    const b = row.getBoundingClientRect();
    return { id: row.dataset.msgId, top: b.top, bottom: b.bottom };
  });

// The loaded window must stay one contiguous slice of the chat: a trim that
// dropped a survivor's neighbour would show a gap. Fixture ids are 1..500.
const rowContinuity = async (page) =>
  page.evaluate(() => {
    const ids = [...document.querySelectorAll('.message-row[data-msg-id]')]
      .map((r) => Number(r.dataset.msgId))
      .filter((n) => Number.isFinite(n))
      .sort((a, b) => b - a);
    let gaps = 0;
    for (let i = 1; i < ids.length; i++) if (ids[i - 1] - ids[i] !== 1) gaps += 1;
    return { count: ids.length, unique: new Set(ids).size, newest: ids[0] ?? null, oldest: ids[ids.length - 1] ?? null, gaps };
  });

const domState = async (page) =>
  page.evaluate(() => {
    const c = document.querySelector('.messages-scroll');
    return {
      now: performance.now(),
      rows: document.querySelectorAll('.message-row').length,
      scrollTop: c?.scrollTop ?? 0,
      scrollHeight: c?.scrollHeight ?? 0,
      clientHeight: c?.clientHeight ?? 0,
      loading: !!document.querySelector('.loading-spinner'),
      rowCount: document.querySelectorAll('[data-msg-id]').length,
    };
  });

// Locate the SAME row measured before the page settled. The visible content
// must stay put while the page lands and the window trims; selecting a fresh
// centre row would silently hide a jump.
const probeAnchorById = async (page, id) =>
  page.evaluate((id) => {
    const row = document.querySelector(`.message-row[data-msg-id="${id}"]`);
    if (!row) return null;
    const b = row.getBoundingClientRect();
    return { id, top: b.top, bottom: b.bottom };
  }, id);

function percentile(values, p) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.ceil((p / 100) * sorted.length) - 1);
  return sorted[idx];
}

function frameStats(frames) {
  const gaps = [];
  for (let i = 1; i < frames.length; i++) gaps.push(frames[i] - frames[i - 1]);
  return {
    frames: frames.length,
    gaps: gaps.length,
    p50: percentile(gaps, 50),
    p95: percentile(gaps, 95),
    max: gaps.length ? Math.max(...gaps) : null,
    over33: gaps.filter((g) => g > 33).length,
    over50: gaps.filter((g) => g > 50).length,
    over100: gaps.filter((g) => g > 100).length,
  };
}

function summarizeRound(round) {
  const lt = round.longTasks;
  const msgs = round.messages;
  const drifts = round.anchor.samples.filter((s) => s.drift != null).map((s) => s.drift);
  return {
    round: round.round,
    frameP50: round.frames.p50,
    frameP95: round.frames.p95,
    frameMax: round.frames.max,
    longTasks: lt.count,
    longTaskTotal: lt.total,
    longTaskMax: lt.max,
    messages: msgs.count,
    messageDurationP50: msgs.p50Duration,
    messageDurationMax: msgs.maxDuration,
    messageBytes: msgs.bytes,
    rowsFinal: round.dom.final.rows,
    continuityGaps: round.dom.continuity.gaps,
    oldestId: round.dom.continuity.oldest,
    trims: round.dom.trims,
    trimRemovedRows: round.dom.trimRemovedRows,
    anchorSamples: round.anchor.samples.length,
    anchorMaxDrift: drifts.length ? Math.max(...drifts) : null,
    anchorViolations: drifts.filter((d) => d > 2).length,
    tailwindUpdates: round.tailwind.updates,
    tailwindMs: round.tailwind.totalDuration,
    openFirstRowMs: round.open.firstRowMs,
    openRowsFirst: round.open.at.firstRow?.rows ?? null,
    openRows100: round.open.at['100']?.rows ?? null,
    openRows300: round.open.at['300']?.rows ?? null,
    openRows1000: round.open.at['1000']?.rows ?? null,
    openHeightFirst: round.open.at.firstRow?.scrollHeight ?? null,
    openHeight100: round.open.at['100']?.scrollHeight ?? null,
    openHeight300: round.open.at['300']?.scrollHeight ?? null,
    openHeight1000: round.open.at['1000']?.scrollHeight ?? null,
    openThumbFirst: round.open.at.firstRow?.thumb ?? null,
    openThumb100: round.open.at['100']?.thumb ?? null,
    openThumb300: round.open.at['300']?.thumb ?? null,
    openThumb1000: round.open.at['1000']?.thumb ?? null,
    openLongTasks: round.open.longTasks.count,
    openLongTaskTotal: round.open.longTasks.total,
    openLongTaskMax: round.open.longTasks.max,
    openFullAfterFirstMs: round.open.fullAfterFirstMs,
    openFullHeight: round.open.full?.scrollHeight ?? null,
    openFirstRowHeight: round.open.firstRowHeight,
    openScrollJumpPx: round.open.full && round.open.firstRowHeight != null
      ? round.open.full.scrollHeight - round.open.firstRowHeight : null,
    wheelRowsMin: round.wheel.rowsMin,
    wheelRowsMax: round.wheel.rowsMax,
    wheelHeightMin: round.wheel.scrollHeightMin,
    wheelHeightMax: round.wheel.scrollHeightMax,
    wheelThumbMin: round.wheel.thumbMin,
    wheelThumbMax: round.wheel.thumbMax,
    layoutMs: round.metrics?.layoutMs ?? null,
    styleMs: round.metrics?.styleMs ?? null,
    scriptMs: round.metrics?.scriptMs ?? null,
    taskMs: round.metrics?.taskMs ?? null,
    layouts: round.metrics?.layouts ?? null,
    styleRecalcs: round.metrics?.styleRecalcs ?? null,
  };
}

function median(values) {
  const clean = values.filter((v) => v != null);
  if (!clean.length) return null;
  const sorted = [...clean].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

function aggregate(summaries) {
  const keys = [
    'frameP50', 'frameP95', 'frameMax',
    'longTasks', 'longTaskTotal', 'longTaskMax',
    'messages', 'messageDurationP50', 'messageDurationMax', 'messageBytes',
    'rowsFinal', 'continuityGaps', 'oldestId', 'trims', 'trimRemovedRows', 'anchorMaxDrift', 'anchorViolations',
    'tailwindUpdates', 'tailwindMs',
    'layoutMs', 'styleMs', 'scriptMs', 'taskMs', 'layouts', 'styleRecalcs',
    'openFirstRowMs', 'openRowsFirst', 'openRows100', 'openRows300', 'openRows1000',
    'openHeightFirst', 'openHeight100', 'openHeight300', 'openHeight1000',
    'openThumbFirst', 'openThumb100', 'openThumb300', 'openThumb1000',
    'openLongTasks', 'openLongTaskTotal', 'openLongTaskMax',
    'openFullAfterFirstMs', 'openFullHeight', 'openFirstRowHeight', 'openScrollJumpPx',
    'wheelRowsMin', 'wheelRowsMax', 'wheelHeightMin', 'wheelHeightMax',
    'wheelThumbMin', 'wheelThumbMax',
  ];
  const out = {};
  for (const key of keys) out[key] = median(summaries.map((s) => s[key]));
  return out;
}

function fmt(value, digits = 1) {
  if (value == null || Number.isNaN(value)) return '—';
  return typeof value === 'number' && !Number.isInteger(value) ? value.toFixed(digits) : String(value);
}

async function runRound(page, roundNo) {
  await loginIfNeeded(page);
  const open = await openChat(page);
  await applyExtraCss(page);
  await installCollectors(page);

  // Warm up two wheel steps so the first measured page is not the app's
  // first-ever page (which includes one-time Tailwind compilation).
  for (let i = 0; i < 2; i++) {
    await page.mouse.wheel(0, -WHEEL_PX);
    await sleep(WHEEL_INTERVAL);
  }
  await sleep(400);

  // DevTools Performance metrics separate JS (ScriptDuration) from real
  // layout/style work (LayoutDuration / RecalcStyleDuration), which a JS
  // CPU profile alone cannot attribute.
  const cdp = await page.context().newCDPSession(page);
  await cdp.send('Performance.enable');
  let metricsStart = null;
  try {
    ({ metrics: metricsStart } = await cdp.send('Performance.getMetrics'));
  } catch {
    metricsStart = null;
  }
  let profileStarted = false;
  if (CPU_PROFILE && roundNo === 1) {
    await cdp.send('Profiler.enable');
    await cdp.send('Profiler.setSamplingInterval', { interval: 1000 });
    await cdp.send('Profiler.start');
    profileStarted = true;
  }

  await resetCollectors(page);
  const startDom = await domState(page);
  const box = await page.locator('.messages-scroll').boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);

  const samples = [];
  let lastDom = startDom;
  for (let i = 0; i < WHEELS; i++) {
    // Measure the anchor BEFORE the wheel, so the expected visual movement is
    // exactly the scrollTop delta the browser applied. Any extra movement is
    // a page-load / window-trim jump.
    const anchorBefore = await probeAnchor(page);
    const domBeforeWheel = await domState(page);
    const wheelAt = Date.now();
    await page.mouse.wheel(0, -WHEEL_PX);
    await sleep(WHEEL_INTERVAL);
    const anchorAfter = anchorBefore ? await probeAnchorById(page, anchorBefore.id) : null;
    const now = await domState(page);

    // A wheel step may be clamped at the very top of the loaded history. The
    // expected visual movement is therefore the scroll distance the browser
    // could actually apply before the page landed; the app's own trim
    // compensation must NOT move the row any further.
    const maxUp = Math.max(0, domBeforeWheel.scrollHeight - domBeforeWheel.clientHeight);
    const upAvailable = Math.max(0, maxUp + domBeforeWheel.scrollTop);
    const expectedWheelMove = Math.min(WHEEL_PX, upAvailable);
    const expectedTop = anchorBefore ? anchorBefore.top + expectedWheelMove : null;
    const anchorDrift = anchorBefore && anchorAfter
      ? Math.abs(anchorAfter.top - expectedTop)
      : null;
    samples.push({
      step: i,
      wheelAt,
      anchorId: anchorBefore?.id ?? null,
      anchorTopBefore: anchorBefore?.top ?? null,
      anchorTopAfter: anchorAfter?.top ?? null,
      expectedTop,
      drift: anchorDrift,
      rowsBefore: domBeforeWheel.rows,
      rowsAfter: now.rows,
      scrollTopBefore: domBeforeWheel.scrollTop,
      scrollTopAfter: now.scrollTop,
      scrollHeightBefore: domBeforeWheel.scrollHeight,
      scrollHeightAfter: now.scrollHeight,
      clientHeightBefore: domBeforeWheel.clientHeight,
      clientHeightAfter: now.clientHeight,
      // A load that ends at the cap leaves the row count unchanged; the row
      // mutation log below counts the trim removals.
      perfAt: now.now,
      loading: now.loading,
    });
    lastDom = now;
  }

  await sleep(500);
  await stopCollectors(page);
  const finalDom = await domState(page);
  const continuity = await rowContinuity(page);

  let metricsEnd = null;
  try {
    ({ metrics: metricsEnd } = await cdp.send('Performance.getMetrics'));
    await cdp.send('Performance.disable');
  } catch {
    metricsEnd = null;
  }
  if (profileStarted) {
    const { profile } = await cdp.send('Profiler.stop');
    await cdp.send('Profiler.disable');
    await writeFile(resolve(OUT_DIR, `cpu-profile-${LABEL}.json`), JSON.stringify(profile));
    lastProfile = profile;
  }
  const metricValue = (metrics, name) => metrics?.find((m) => m.name === name)?.value ?? 0;
  const metrics = metricsStart && metricsEnd
    ? {
        layoutMs: (metricValue(metricsEnd, 'LayoutDuration') - metricValue(metricsStart, 'LayoutDuration')) * 1000,
        styleMs: (metricValue(metricsEnd, 'RecalcStyleDuration') - metricValue(metricsStart, 'RecalcStyleDuration')) * 1000,
        scriptMs: (metricValue(metricsEnd, 'ScriptDuration') - metricValue(metricsStart, 'ScriptDuration')) * 1000,
        taskMs: (metricValue(metricsEnd, 'TaskDuration') - metricValue(metricsStart, 'TaskDuration')) * 1000,
        layouts: metricValue(metricsEnd, 'LayoutCount') - metricValue(metricsStart, 'LayoutCount'),
        styleRecalcs: metricValue(metricsEnd, 'RecalcStyleCount') - metricValue(metricsStart, 'RecalcStyleCount'),
      }
    : null;

  const collected = await page.evaluate(() => {
    const st = window.__scrollProbe;
    const entries = performance.getEntriesByType('resource')
      .filter((e) => e.name.includes('/messages?') && e.startTime >= 0)
      .map((e) => ({
        url: e.name,
        start: e.startTime,
        duration: e.duration,
        transferSize: e.transferSize,
        encodedBodySize: e.encodedBodySize,
        decodedBodySize: e.decodedBodySize,
      }));
    // Group row mutations into batches (consecutive records within 50ms).
    const rowEvents = st.rowEvents.slice();
    const groups = [];
    let current = null;
    for (const ev of rowEvents) {
      if (!current || ev.t - current.end > 50) {
        current = { start: ev.t, end: ev.t, add: 0, remove: 0 };
        groups.push(current);
      }
      current.end = ev.t;
      if (ev.kind === 'add') current.add += 1;
      else current.remove += 1;
    }
    const trims = groups.filter((g) => g.remove >= 40);
    const tw = st.twUpdates.slice();
    const twDurations = [];
    for (let i = 1; i < tw.length; i++) twDurations.push(tw[i].t - tw[i - 1].t);
    return {
      frames: st.frames,
      longtasks: st.longtasks,
      resources: entries,
      rowGroups: groups,
      trims,
      tw,
      twDurations,
      twBytes: window.__scrollProbeTwBytes ?? 0,
    };
  });

  const frames = frameStats(collected.frames);
  const longTasks = {
    count: collected.longtasks.length,
    total: collected.longtasks.reduce((a, e) => a + e.duration, 0),
    max: collected.longtasks.length ? Math.max(...collected.longtasks.map((e) => e.duration)) : 0,
    entries: collected.longtasks,
  };
  const messageTimes = collected.resources.map((r) => r.duration);
  const messages = {
    count: collected.resources.length,
    p50Duration: percentile(messageTimes, 50),
    maxDuration: messageTimes.length ? Math.max(...messageTimes) : null,
    bytes: collected.resources.reduce((a, r) => a + (r.decodedBodySize || r.encodedBodySize || r.transferSize || 0), 0),
    entries: collected.resources,
  };
  const dofv = {
    final: finalDom,
    start: startDom,
    trims: collected.trims.length,
    trimRemovedRows: collected.trims.reduce((a, t) => a + t.remove, 0),
    continuity,
  };
  const anchorDrifts = samples.map((s) => s.drift).filter((d) => d != null);
  const anchor = {
    samples,
    maxDrift: anchorDrifts.length ? Math.max(...anchorDrifts) : null,
    violations: anchorDrifts.filter((d) => d > 2).length,
  };
  const tailwind = {
    updates: collected.tw.length,
    totalDuration: collected.twDurations.reduce((a, d) => a + d, 0),
    bytes: collected.twBytes,
    entries: collected.tw,
  };

  const wheelSamples = samples.filter((s) => s.scrollHeightAfter > 0 && s.rowsAfter > 0);
  const wheelRowsMin = wheelSamples.length ? Math.min(...wheelSamples.map((s) => s.rowsAfter)) : null;
  const wheelRowsMax = wheelSamples.length ? Math.max(...wheelSamples.map((s) => s.rowsAfter)) : null;
  const wheelHeightMin = wheelSamples.length ? Math.min(...wheelSamples.map((s) => s.scrollHeightAfter)) : null;
  const wheelHeightMax = wheelSamples.length ? Math.max(...wheelSamples.map((s) => s.scrollHeightAfter)) : null;
  const wheelThumbMin = wheelSamples.length ? Math.min(...wheelSamples.map((s) => (s.clientHeightAfter || 1) / s.scrollHeightAfter)) : null;
  const wheelThumbMax = wheelSamples.length ? Math.max(...wheelSamples.map((s) => (s.clientHeightAfter || 1) / s.scrollHeightAfter)) : null;
  const round = { round: roundNo, open, frames, longTasks, messages, dom: dofv, anchor, tailwind, metrics, rowGroups: collected.rowGroups,
    wheel: { rowsMin: wheelRowsMin, rowsMax: wheelRowsMax, scrollHeightMin: wheelHeightMin, scrollHeightMax: wheelHeightMax, thumbMin: wheelThumbMin, thumbMax: wheelThumbMax } };
  round.summary = summarizeRound(round);
  return round;
}

let lastProfile = null;

function hotspots(profile, limit = 15) {
  if (!profile) return null;
  const nodes = new Map(profile.nodes.map((n) => [n.id, n]));
  const self = new Map();
  for (const id of profile.samples || []) self.set(id, (self.get(id) || 0) + 1);
  const byName = new Map();
  for (const [id, ticks] of self) {
    const node = nodes.get(id);
    if (!node) continue;
    const cf = node.callFrame || {};
    const name = cf.functionName || '(anonymous)';
    const url = cf.url || '';
    const key = `${name} @ ${url || '(native)'}:${cf.lineNumber ?? 0}`;
    byName.set(key, (byName.get(key) || 0) + ticks);
  }
  const total = [...self.values()].reduce((a, b) => a + b, 0) || 1;
  const interval = 1000; // Profiler.setSamplingInterval
  return [...byName.entries()]
    .sort((a, b) => b[1] - a[1])
    .slice(0, limit)
    .map(([name, ticks]) => ({
      name,
      samples: ticks,
      ms: (ticks * interval) / 1000,
      pct: (ticks / total) * 100,
    }));
}

async function main() {
  await mkdir(OUT_DIR, { recursive: true });
  const viewer = await startViewerIfNeeded();
  const browser = await chromium.launch({ headless: true });
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  if (DISABLE_RIC) {
    await page.addInitScript(() => {
      try { delete window.requestIdleCallback; } catch (e) { window.requestIdleCallback = undefined; }
      try { delete window.cancelIdleCallback; } catch (e) { window.cancelIdleCallback = undefined; }
    });
  }
  page.on('pageerror', (e) => console.error('[pageerror]', e.message));
  page.on('console', (m) => {
    if (m.type() === 'error') console.error('[console.error]', m.text().slice(0, 300));
  });

  const rounds = [];
  try {
    for (let i = 1; i <= ROUNDS; i++) {
      console.log(`[scroll-perf] round ${i}/${ROUNDS}`);
      rounds.push(await runRound(page, i));
    }
  } finally {
    await browser.close();
    stopViewer();
  }

  const summaries = rounds.map((r) => r.summary);
  const summary = aggregate(summaries);
  const result = {
    label: LABEL,
    capturedAt: new Date().toISOString(),
    url: URL_BASE,
    chat: CHAT_TITLE,
    viewerStarted: viewer.started,
    config: { rounds: ROUNDS, wheels: WHEELS, wheelPx: WHEEL_PX, wheelIntervalMs: WHEEL_INTERVAL, viewport: '1280x800' },
    summary,
    rounds,
    cpuHotspots: hotspots(lastProfile),
  };
  const outPath = resolve(OUT_DIR, `scroll-perf-${LABEL}.json`);
  await writeFile(outPath, JSON.stringify(result, null, 2));

  console.log('');
  console.log(`| metric | ${summaries.map((s) => `R${s.round}`).join(' | ')} | median |`);
  console.log(`| --- | ${summaries.map(() => '---:').join(' | ')} | ---: |`);
  const rowsToPrint = [
    ['open first row (ms)', 'openFirstRowMs'],
    ['open rows @first', 'openRowsFirst'],
    ['open rows @100ms', 'openRows100'],
    ['open rows @300ms', 'openRows300'],
    ['open rows @1000ms', 'openRows1000'],
    ['open scrollHeight @first', 'openHeightFirst'],
    ['open scrollHeight @100ms', 'openHeight100'],
    ['open scrollHeight @300ms', 'openHeight300'],
    ['open scrollHeight @1000ms', 'openHeight1000'],
    ['open 140 rows after first row (ms)', 'openFullAfterFirstMs'],
    ['open height first / full', 'openFirstRowHeight'],
    ['open height full', 'openFullHeight'],
    ['open height jump (px)', 'openScrollJumpPx'],
    ['open long tasks', 'openLongTasks'],
    ['open long task max (ms)', 'openLongTaskMax'],
    ['wheel rows min/max', 'wheelRowsMin'],
    ['wheel rows max', 'wheelRowsMax'],
    ['wheel scrollHeight min', 'wheelHeightMin'],
    ['wheel scrollHeight max', 'wheelHeightMax'],
    ['wheel thumb min', 'wheelThumbMin'],
    ['wheel thumb max', 'wheelThumbMax'],
    ['frame p50 (ms)', 'frameP50'],
    ['frame p95 (ms)', 'frameP95'],
    ['frame max (ms)', 'frameMax'],
    ['long tasks', 'longTasks'],
    ['long task total (ms)', 'longTaskTotal'],
    ['long task max (ms)', 'longTaskMax'],
    ['/messages count', 'messages'],
    ['/messages p50 (ms)', 'messageDurationP50'],
    ['/messages max (ms)', 'messageDurationMax'],
    ['/messages bytes', 'messageBytes'],
    ['DOM rows final', 'rowsFinal'],
    ['window continuity gaps', 'continuityGaps'],
    ['oldest id in window', 'oldestId'],
    ['window trims', 'trims'],
    ['trim removed rows', 'trimRemovedRows'],
    ['anchor max drift (px)', 'anchorMaxDrift'],
    ['anchor >2px', 'anchorViolations'],
    ['tailwind rebuilds', 'tailwindUpdates'],
    ['tailwind rebuild span (ms)', 'tailwindMs'],
    ['layout (ms)', 'layoutMs'],
    ['style recalc (ms)', 'styleMs'],
    ['script (ms)', 'scriptMs'],
    ['task total (ms)', 'taskMs'],
    ['layout count', 'layouts'],
    ['style recalc count', 'styleRecalcs'],
  ];
  for (const [title, key] of rowsToPrint) {
    console.log(`| ${title} | ${summaries.map((s) => fmt(s[key])).join(' | ')} | ${fmt(summary[key])} |`);
  }
  if (result.cpuHotspots) {
    console.log('');
    console.log('CPU hotspots (self time, rounded):');
    for (const h of result.cpuHotspots) {
      console.log(`  ${h.ms.toFixed(0)}ms ${h.pct.toFixed(1)}%  ${h.name}`);
    }
  }
  console.log('');
  console.log(`JSON: ${outPath}`);

  const minRows = Number(process.env.SCROLL_MIN_ROWS || 120);
  const ok = rounds.every((r) => r.dom.final.rows >= minRows && r.dom.continuity.gaps === 0);
  if (!ok) {
    console.error(`[scroll-perf] warning: row count below ${minRows} or a gap in the loaded window`);
    process.exitCode = 1;
  }
}

main().catch((e) => {
  console.error(e);
  stopViewer();
  process.exitCode = 1;
});
