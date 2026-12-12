#!/usr/bin/env node
// T19 long-chat browser benchmark: repeated history pagination, DOM/heap
// growth, video-thumbnail request accounting and scroll responsiveness.
//
//   T19_URL=http://127.0.0.1:8981 \
//   T19_OUT=tmp/t19/before.json \
//   node tests/browser/t19-long-chat.mjs
//
// The fixture is expected to be a long chat whose message ids are dense and
// whose newest id is reported by T19_MAX_ID (default 10500). No writes.

import { chromium } from 'playwright';
import { writeFileSync, mkdirSync } from 'node:fs';
import { dirname, resolve } from 'node:path';

const URL_BASE = (process.env.T19_URL || 'http://127.0.0.1:8981').replace(/\/+$/, '');
const CHAT_TITLE = process.env.T19_CHAT || 'Benchmark Group 8';
const OUT = resolve(process.env.T19_OUT || 'tmp/t19/measure.json');
const TARGET_PAGES = Number(process.env.T19_PAGES || 40);
const MAX_ID = Number(process.env.T19_MAX_ID || 10500);
const HEADLESS = (process.env.T19_HEADLESS ?? '1') !== '0';
const VIEWPORT = { width: 1280, height: 900 };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const browser = await chromium.launch({
  headless: HEADLESS,
  args: ['--enable-precise-memory-info'],
});
const context = await browser.newContext({ viewport: VIEWPORT, locale: 'en-US' });
const page = await context.newPage();
const cdp = await context.newCDPSession(page);

const thumbRequests = [];
const thumbResponses = [];
const historyRequests = [];
const consoleErrors = [];
page.on('request', (req) => {
  const url = req.url();
  if (url.includes('/media/thumb/')) thumbRequests.push({ at: Date.now(), url });
  if (url.includes('/messages?') && (url.includes('before_date=') || url.includes('before_id='))) {
    historyRequests.push({ at: Date.now(), url });
  }
});
page.on('response', (res) => {
  const url = res.url();
  if (url.includes('/media/thumb/')) thumbResponses.push({ at: Date.now(), url, status: res.status() });
});
page.on('console', (msg) => {
  if (msg.type() === 'error') consoleErrors.push(msg.text().slice(0, 200));
});
page.on('pageerror', (err) => consoleErrors.push('PAGE ' + err.message.slice(0, 200)));

await page.addInitScript(() => {
  window.__t19LongTasks = [];
  try {
    new PerformanceObserver((list) => {
      for (const e of list.getEntries()) window.__t19LongTasks.push(e.duration);
    }).observe({ entryTypes: ['longtask'] });
  } catch {
    // longtask unsupported: leave empty
  }
});

async function heapBytes() {
  await cdp.send('HeapProfiler.collectGarbage');
  const usage = await cdp.send('Runtime.getHeapUsage');
  return usage.usedSize;
}

async function snapshot(label) {
  const data = await page.evaluate((lbl) => {
    const container = document.querySelector('.messages-scroll');
    const rowEls = Array.from(document.querySelectorAll('.message-row[data-msg-id]'));
    const ids = rowEls.map((el) => Number(el.dataset.msgId)).filter(Number.isFinite);
    const sorted = [...ids].sort((a, b) => a - b);
    let contiguous = sorted.length > 0;
    for (let i = 1; i < sorted.length; i++) if (sorted[i] !== sorted[i - 1] + 1) contiguous = false;
    const bubbles = Array.from(document.querySelectorAll('.message-bubble img'));
    const thumbImgs = bubbles.filter((img) => img.src.includes('/media/thumb/'));
    return {
      label: lbl,
      rows: rowEls.length,
      uniqueIds: new Set(ids).size,
      contiguousWindow: contiguous,
      minId: sorted[0] ?? null,
      maxId: sorted[sorted.length - 1] ?? null,
      nodes: document.querySelectorAll('*').length,
      dateSeparators: document.querySelectorAll('.date-separator').length,
      scrollTop: container ? Math.round(container.scrollTop) : null,
      scrollHeight: container ? container.scrollHeight : null,
      clientHeight: container ? container.clientHeight : null,
      thumbImgs: thumbImgs.length,
      thumbImgsLoaded: thumbImgs.filter((img) => img.complete && img.naturalWidth > 0).length,
      longTasks: (window.__t19LongTasks || []).length,
      longTaskTotalMs: Math.round((window.__t19LongTasks || []).reduce((a, b) => a + b, 0)),
      longTaskMaxMs: Math.round(Math.max(0, ...(window.__t19LongTasks || []))),
    };
  }, label);
  data.heapBytes = await heapBytes();
  data.atMs = Date.now() - T0;
  return data;
}

async function scrollResponsiveness() {
  const result = await page.evaluate(async () => {
    const container = document.querySelector('.messages-scroll');
    if (!container) return null;
    const start = container.scrollTop;
    const room = Math.max(0, Math.abs(start) - 400);
    const travel = Math.min(room, 12000);
    const frames = 90;
    const deltas = [];
    let last = performance.now();
    let i = 0;
    await new Promise((done) => {
      const step = () => {
        const now = performance.now();
        if (i > 0) deltas.push(now - last);
        last = now;
        // Move DOWN from the reading position (towards scrollTop 0), away
        // from the older-history sentinel, so this measures pure scrolling
        // rather than a page load that happens to fire mid-run.
        container.scrollTop = start + travel * (i / frames);
        i++;
        if (i > frames) done();
        else requestAnimationFrame(step);
      };
      requestAnimationFrame(step);
    });
    const sorted = deltas.filter((d) => d > 0).sort((a, b) => a - b);
    const pct = (p) => sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))] ?? null;
    return {
      frames: sorted.length,
      p50: pct(0.5),
      p95: pct(0.95),
      max: Math.max(0, ...sorted),
      movedPx: travel,
    };
  });
  return result;
}

// ---------------------------------------------------------------------------
const T0 = Date.now();
await page.goto(URL_BASE + '/', { waitUntil: 'domcontentloaded', timeout: 30000 });
await page.waitForSelector('.chat-row', { timeout: 30000 });
const chatRow = page.locator('.chat-row', { hasText: CHAT_TITLE }).first();
await chatRow.click();
await page.waitForSelector('.message-row[data-msg-id]', { timeout: 30000 });
const firstThumb = await page
  .waitForFunction(
    () => Array.from(document.querySelectorAll('img')).some(
      (img) => img.src.includes('/media/thumb/') && img.complete && img.naturalWidth > 0,
    ),
    null,
    { timeout: 20000, polling: 50 },
  )
  .then(() => Date.now() - T0)
  .catch(() => null);

const initial = await snapshot('initial');
const milestones = [initial];
let lastRows = initial.rows;
let loadTimings = [];

for (let i = 1; i <= TARGET_PAGES; i++) {
  const beforeLast = await page.evaluate(() => {
    const els = document.querySelectorAll('.message-row[data-msg-id]');
    return els.length ? els[els.length - 1].dataset.msgId : null;
  });
  const beforeRows = await page.evaluate(() => document.querySelectorAll('.message-row[data-msg-id]').length);
  const start = Date.now();
  let changed = false;
  for (let attempt = 0; attempt < 6 && !changed; attempt++) {
    await page.evaluate(() => {
      const c = document.querySelector('.messages-scroll');
      c.scrollTop = -c.scrollHeight - 5000;
      c.dispatchEvent(new Event('scroll'));
    });
    changed = await page.waitForFunction(
      (prevLast) => {
        const els = document.querySelectorAll('.message-row[data-msg-id]');
        return els.length > 0 && els[els.length - 1].dataset.msgId !== prevLast;
      },
      beforeLast,
      { timeout: 5000, polling: 100 },
    ).then(() => true).catch(() => false);
  }
  if (!changed) throw new Error(`history page ${i} never rendered`);
  await sleep(50);
  const waitMs = Date.now() - start;
  const rows = await page.evaluate(() => document.querySelectorAll('.message-row[data-msg-id]').length);
  loadTimings.push({ page: i, pageMs: waitMs, rowsBefore: beforeRows, rowsAfter: rows });
  lastRows = rows;
  if (i % 5 === 0 || i === TARGET_PAGES) {
    const s = await snapshot('after+' + (i * 50) + 'msgs');
    milestones.push(s);
  }
}

const final = await snapshot('final');
const thumbRequestsAtFinal = thumbRequests.length;
const thumbResponsesAtFinal = thumbResponses.length;
const scrollPerf = await scrollResponsiveness();
await sleep(150);
const afterScroll = await snapshot('after-scroll-test');

// End-to-end direction check: back to the live bottom, then up again.
const bottomBefore = await page.evaluate(() => {
  const c = document.querySelector('.messages-scroll');
  c.scrollTop = 0;
  c.dispatchEvent(new Event('scroll'));
  return Array.from(document.querySelectorAll('.message-row[data-msg-id]'))
    .map((el) => Number(el.dataset.msgId)).sort((a, b) => a - b).pop();
});
let bottomWaitMs = null;
let bottomMaxId = bottomBefore;
if (bottomBefore < MAX_ID) {
  const start = Date.now();
  const deadline = start + 120000;
  let lastProgressAt = start;
  let cutoff = bottomBefore;
  while (Date.now() < deadline) {
    await page.evaluate(() => {
      const c = document.querySelector('.messages-scroll');
      c.scrollTop = 0;
      c.dispatchEvent(new Event('scroll'));
    });
    await sleep(500);
    bottomMaxId = await page.evaluate(() => Math.max(
      0,
      ...Array.from(document.querySelectorAll('.message-row[data-msg-id]'))
        .map((el) => Number(el.dataset.msgId)),
    ));
    if (bottomMaxId >= MAX_ID) break;
    if (bottomMaxId > cutoff) {
      cutoff = bottomMaxId;
      lastProgressAt = Date.now();
    } else if (Date.now() - lastProgressAt > 12000) {
      break;
    }
  }
  bottomWaitMs = Date.now() - start;
}
const bottomSnap = await snapshot('bottom');
await page.evaluate(() => {
  const c = document.querySelector('.messages-scroll');
  c.scrollTop = -c.scrollHeight - 5000;
  c.dispatchEvent(new Event('scroll'));
});
await sleep(1200);
const backUpSnap = await snapshot('back-up');

const firstThumbRequestMs = thumbRequests.length ? thumbRequests[0].at - T0 : null;
const firstThumbResponseMs = thumbResponses.length ? thumbResponses[0].at - T0 : null;
const thumbStatuses = thumbResponses.reduce((acc, r) => {
  acc[r.status] = (acc[r.status] || 0) + 1;
  return acc;
}, {});

const result = {
  url: URL_BASE,
  chatTitle: CHAT_TITLE,
  targetPages: TARGET_PAGES,
  loadedHistoryPages: loadTimings.length,
  firstVisibleThumbDecodedMs: firstThumb,
  firstThumbRequestMs,
  firstThumbResponseMs,
  thumbRequests: thumbRequests.length,
  thumbResponses: thumbResponses.length,
  thumbRequestsAtFinal,
  thumbResponsesAtFinal,
  thumbStatuses,
  thumbUniqueUrls: new Set(thumbRequests.map((r) => r.url)).size,
  historyRequestCount: historyRequests.length,
  initial,
  milestones,
  final,
  scrollPerf,
  afterScroll,
  bottom: { maxId: bottomMaxId, reachedLiveTail: bottomMaxId >= MAX_ID, waitMs: bottomWaitMs, snap: bottomSnap },
  backUp: backUpSnap,
  loadTimings,
  consoleErrors,
  finishedAt: new Date().toISOString(),
};

mkdirSync(dirname(OUT), { recursive: true });
writeFileSync(OUT, JSON.stringify(result, null, 2));
console.log(JSON.stringify({
  out: OUT,
  pages: loadTimings.length,
  rows: final.rows,
  nodes: final.nodes,
  heapMB: +(final.heapBytes / 1048576).toFixed(1),
  pageMsLast: loadTimings.at(-1)?.pageMs,
  pageMsFirst: loadTimings[0]?.pageMs,
  scrollP95: scrollPerf?.p95,
  thumbRequests: thumbRequests.length,
  firstThumbDecodedMs: firstThumb,
  reachedLiveTail: bottomMaxId >= MAX_ID,
  consoleErrors: consoleErrors.length,
}, null, 2));

await browser.close();
