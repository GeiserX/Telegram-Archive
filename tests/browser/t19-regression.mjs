#!/usr/bin/env node
// T19 regression: the long-chat history window stays bounded, contiguous,
// refills at both edges, and survives a search jump. Targets the deliberately
// long fixture (default Benchmark Group 8, 10 500 dense messages, video stills).
//
//   T19_URL=http://127.0.0.1:8981 node tests/browser/t19-regression.mjs
//
// The viewer may run with ALLOW_ANONYMOUS_VIEWER=true; the script never logs in
// and never writes to the archive.

import { chromium } from 'playwright';

const URL_BASE = (process.env.T19_URL || 'http://127.0.0.1:8981').replace(/\/+$/, '');
const CHAT_TITLE = process.env.T19_CHAT || 'Benchmark Group 8';
const SEARCH_QUERY = process.env.T19_SEARCH || 'room8 message 5000';
const TARGET_MESSAGE = Number(process.env.T19_TARGET_ID || 5000);
const CAP = Number(process.env.T19_CAP || 400);
const MAX_ID = Number(process.env.T19_MAX_ID || 10500);
const HISTORY_PAGES = Number(process.env.T19_REGRESSION_PAGES || 12);
const TIMEOUT = Number(process.env.T19_TIMEOUT || 60000);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const results = [];
const failures = [];
function check(name, ok, detail) {
  results.push({ name, ok, detail });
  if (!ok) failures.push(`${name}: ${detail}`);
}
function assert(name, ok, detail) {
  check(name, ok, detail);
  if (!ok) throw new Error(`${name}: ${detail}`);
}

const browser = await chromium.launch({
  headless: (process.env.T19_HEADLESS ?? '1') !== '0',
  args: ['--enable-precise-memory-info'],
});
const page = await browser.newPage({ viewport: { width: 1280, height: 900 }, locale: 'en-US' });
const consoleErrors = [];
page.on('console', (m) => { if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 200)); });
page.on('pageerror', (e) => consoleErrors.push('PAGE ' + e.message.slice(0, 200)));

const thumbRequests = [];
const thumbResponses = [];
page.on('request', (r) => { if (r.url().includes('/media/thumb/')) thumbRequests.push(r.url()); });
page.on('response', (r) => { if (r.url().includes('/media/thumb/')) thumbResponses.push({ url: r.url(), status: r.status() }); });

async function rowsState() {
  return page.evaluate(() => {
    const els = Array.from(document.querySelectorAll('.message-row[data-msg-id]'));
    const ids = els.map((el) => Number(el.dataset.msgId)).filter(Number.isFinite);
    const sorted = [...ids].sort((a, b) => a - b);
    let contiguous = sorted.length > 0;
    for (let i = 1; i < sorted.length; i++) if (sorted[i] !== sorted[i - 1] + 1) contiguous = false;
    const container = document.querySelector('.messages-scroll');
    return {
      rows: els.length,
      unique: new Set(ids).size,
      contiguous,
      minId: sorted[0] ?? null,
      maxId: sorted[sorted.length - 1] ?? null,
      scrollTop: container ? Math.round(container.scrollTop) : null,
      scrollHeight: container ? container.scrollHeight : null,
    };
  });
}

async function waitLastRowChange(prevLast, timeout = 5000) {
  return page.waitForFunction((prev) => {
    const els = document.querySelectorAll('.message-row[data-msg-id]');
    return els.length > 0 && els[els.length - 1].dataset.msgId !== prev;
  }, prevLast, { timeout, polling: 100 }).then(() => true).catch(() => false);
}

async function loadOlderPage() {
  const prevLast = await page.evaluate(() => {
    const els = document.querySelectorAll('.message-row[data-msg-id]');
    return els.length ? els[els.length - 1].dataset.msgId : null;
  });
  let anchorBefore = null;
  for (let attempt = 0; attempt < 6; attempt++) {
    const pre = await page.evaluate(async () => {
      const c = document.querySelector('.messages-scroll');
      c.scrollTop = -c.scrollHeight - 5000;
      c.dispatchEvent(new Event('scroll'));
      await new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done)));
      const box = c.getBoundingClientRect();
      const hit = document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2);
      const row = hit?.closest?.('.message-row[data-msg-id]');
      if (row && c.contains(row)) return { id: row.dataset.msgId, top: row.getBoundingClientRect().top };
      return null;
    });
    if (pre && !anchorBefore) anchorBefore = pre;
    if (await waitLastRowChange(prevLast)) {
      const anchorAfter = anchorBefore
        ? await page.evaluate((id) => {
          const row = document.querySelector(`.message-row[data-msg-id="${id}"]`);
          return row ? row.getBoundingClientRect().top : null;
        }, anchorBefore.id)
        : null;
      return { loaded: true, anchorBefore, anchorAfter };
    }
  }
  return { loaded: false, anchorBefore, anchorAfter: null };
}

async function assertWindow(label, maxRows = CAP) {
  const s = await rowsState();
  assert(`${label}: bounded`, s.rows <= maxRows, `${s.rows} rows (cap ${maxRows})`);
  assert(`${label}: no duplicate ids`, s.unique === s.rows, `${s.unique} unique of ${s.rows}`);
  assert(`${label}: contiguous ids`, s.contiguous, `ids ${s.minId}..${s.maxId}`);
  return s;
}

try {
  await page.goto(URL_BASE + '/', { waitUntil: 'domcontentloaded', timeout: TIMEOUT });
  await page.waitForSelector('.chat-row', { timeout: TIMEOUT });
  const t0 = Date.now();
  await page.locator('.chat-row', { hasText: CHAT_TITLE }).first().click();
  await page.waitForSelector('.message-row[data-msg-id]', { timeout: TIMEOUT });
  const firstThumbDecodedMs = await page.waitForFunction(
    () => Array.from(document.querySelectorAll('img')).some(
      (img) => img.src.includes('/media/thumb/') && img.complete && img.naturalWidth > 0,
    ),
    null,
    { timeout: 15000, polling: 50 },
  ).then(() => Date.now() - t0).catch(() => null);
  const initial = await rowsState();
  assert('initial page', initial.rows === 50, `${initial.rows} rows`);
  assert('initial reaches live tail', initial.maxId === MAX_ID, `max ${initial.maxId}`);

  for (let i = 1; i <= HISTORY_PAGES; i++) {
    const load = await loadOlderPage();
    assert(`history page ${i} loaded`, load.loaded, load.loaded ? '' : 'older page was not appended');
    const s = await assertWindow(`history page ${i}`);
    if (i >= 9) {
      assert(`history page ${i}: cap engaged`, s.rows === CAP, `${s.rows} rows`);
      const drift = load.anchorBefore && load.anchorAfter != null
        ? Math.abs(load.anchorAfter - load.anchorBefore.top)
        : null;
      assert(`history page ${i}: scroll anchor held`, drift != null && drift < 16,
        drift == null ? 'no anchor row' : `${drift.toFixed(1)}px drift`);
    }
    check(`history page ${i}: newest kept below cap`, s.maxId <= MAX_ID, `max ${s.maxId}`);
  }

  // Back to the live bottom: the dropped tail must reload through after_id.
  const bottomStart = Date.now();
  let bottom = await rowsState();
  let lastProgress = Date.now();
  let cutoff = bottom.maxId;
  while (Date.now() - bottomStart < 120000) {
    await page.evaluate(() => {
      const c = document.querySelector('.messages-scroll');
      c.scrollTop = 0;
      c.dispatchEvent(new Event('scroll'));
    });
    await sleep(400);
    bottom = await rowsState();
    if (bottom.maxId >= MAX_ID) break;
    if (bottom.maxId > cutoff) {
      cutoff = bottom.maxId;
      lastProgress = Date.now();
    } else if (Date.now() - lastProgress > 12000) {
      break;
    }
  }
  assert('bottom refill reaches live tail', bottom.maxId === MAX_ID, `max ${bottom.maxId} after ${Date.now() - bottomStart}ms`);
  await assertWindow('bottom refill');

  // Back up: the oldest edge must continue from the trimmed cursor, no gap.
  const beforeUp = await rowsState();
  const upLoad = await loadOlderPage();
  assert('scroll up reloads older', upLoad.loaded, upLoad.loaded ? '' : 'older page was not appended');
  const afterUp = await assertWindow('scroll up after refill');
  assert('scroll up moves to older ids', afterUp.minId < beforeUp.minId, `min ${beforeUp.minId} -> ${afterUp.minId}`);
  assert('scroll up leaves no hole', afterUp.maxId >= beforeUp.minId, `window ${afterUp.minId}..${afterUp.maxId}`);

  // Search jump: a detached 50+50 window is still built by loadMessagesAroundId.
  const search = page.getByRole('combobox', { name: 'Search chats and messages' });
  await search.fill(SEARCH_QUERY);
  await page.locator('#search-results').waitFor({ state: 'visible', timeout: TIMEOUT });
  await page.waitForFunction(
    () => document.querySelectorAll('#search-results [role="option"]').length > 0,
    null,
    { timeout: TIMEOUT, polling: 100 },
  );
  await page.locator('#search-results [role="option"]').first().click();
  await page.waitForSelector(`.message-row[data-msg-id="${TARGET_MESSAGE}"]`, { timeout: TIMEOUT });
  const jump = await assertWindow('search jump', CAP + 100);
  assert('search jump window contains target',
    jump.minId <= TARGET_MESSAGE && jump.maxId >= TARGET_MESSAGE,
    `window ${jump.minId}..${jump.maxId}`);
  assert('search jump has a jump target', await page.evaluate(() => !!document.querySelector('.jump-target')), '');
  const jumpLoad = await loadOlderPage();
  assert('search jump loads older history', jumpLoad.loaded, jumpLoad.loaded ? '' : 'older page was not appended after a jump');
  await assertWindow('search jump + older page', CAP + 150);

  // Thumbnail laziness: no eager bulk download, only successful stills.
  const thumbStatuses = thumbResponses.reduce((acc, r) => { acc[r.status] = (acc[r.status] || 0) + 1; return acc; }, {});
  assert('thumbnail requests are lazy', thumbRequests.length < 150,
    `${thumbRequests.length} requests for ${HISTORY_PAGES + 1} pages`);
  assert('thumbnail responses all 200', Object.keys(thumbStatuses).every((s) => s === '200'),
    JSON.stringify(thumbStatuses));
  assert('first video still decoded promptly', firstThumbDecodedMs !== null && firstThumbDecodedMs < 5000,
    `${firstThumbDecodedMs}ms`);

  assert('no console/page errors', consoleErrors.length === 0, consoleErrors.slice(0, 3).join(' | '));
} catch (error) {
  check('run completed', false, error.message);
}

for (const r of results) {
  console.log(`${r.ok ? 'PASS' : 'FAIL'}  ${r.name}${r.detail ? '  — ' + r.detail : ''}`);
}
console.log('');
if (failures.length) {
  console.log(`T19 REGRESSION: FAIL ${failures.length} check(s)`);
  process.exitCode = 1;
} else {
  console.log(`T19 REGRESSION: OK ${results.length}/${results.length}`);
}
await browser.close();
