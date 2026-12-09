#!/usr/bin/env node
// Browser smoke test for the Rust viewer serving the existing Vue frontend.
//
// It starts the Rust viewer if it is not already listening, signs in through
// the real login form, then exercises the chat list, a chat's messages,
// scrolling/pagination, the global search, the photo lightbox, a voice
// message, and Export chat. Every console error, page error, failed request
// and unexpected 4xx/5xx response fails the run.
//
// Exit code 0 only when every executed step passed.
//
// Environment (all optional):
//   SMOKE_URL          default http://127.0.0.1:8971
//   BACKUP_PATH        default <repo>/tmp/align-data/backups
//   SMOKE_CHAT_TITLE   default "Alignment Group"
//   SMOKE_MANAGE_VIEWER default 1 (start the binary when nothing is listening)
//   SMOKE_HEADLESS     default 1 (set 0 for a visible browser)
//   SMOKE_TIMEOUT_MS   default 60000 (per wait)
//   VIEWER_USERNAME    default admin
//   VIEWER_PASSWORD    default testpass

import { spawn } from 'node:child_process';
import { createWriteStream } from 'node:fs';
import { mkdir, stat } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(HERE, '../..');
const URL_BASE = (process.env.SMOKE_URL || 'http://127.0.0.1:8971').replace(/\/+$/, '');
const BACKUP_PATH = process.env.BACKUP_PATH || resolve(ROOT, 'tmp/align-data/backups');
const CHAT_TITLE = process.env.SMOKE_CHAT_TITLE || 'Alignment Group';
const SEARCH_QUERY = process.env.SMOKE_SEARCH_QUERY || 'alignment';
const MANAGE_VIEWER = (process.env.SMOKE_MANAGE_VIEWER ?? '1') !== '0';
const HEADLESS = (process.env.SMOKE_HEADLESS ?? '1') !== '0';
const REQUIRE_VOICE = (process.env.SMOKE_REQUIRE_VOICE ?? '1') !== '0';
const TIMEOUT = Number(process.env.SMOKE_TIMEOUT_MS || 60000);
const USERNAME = process.env.VIEWER_USERNAME || 'admin';
const PASSWORD = process.env.VIEWER_PASSWORD || 'testpass';
const BINARY = process.env.SMOKE_BINARY || resolve(ROOT, 'target/release/telegram-archive');
const LOG_DIR = resolve(ROOT, 'tmp/agent-m');

const results = [];
const consoleErrors = [];
const pageErrors = [];
const failedRequests = [];
const badResponses = [];
const mediaResponses = [];
const notes = [];

let viewerProcess = null;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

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
  if (!MANAGE_VIEWER) throw new Error(`viewer is not answering at ${URL_BASE} and SMOKE_MANAGE_VIEWER=0`);

  await mkdir(LOG_DIR, { recursive: true });
  const logPath = resolve(LOG_DIR, 'viewer-smoke.log');
  const log = createWriteStream(logPath, { flags: 'a' });
  const url = new URL(URL_BASE);
  const port = url.port || '80';
  const host = url.hostname;

  viewerProcess = spawn(BINARY, ['viewer', '--port', port, '--host', host], {
    cwd: ROOT,
    env: {
      ...process.env,
      BACKUP_PATH,
      VIEWER_USERNAME: USERNAME,
      VIEWER_PASSWORD: PASSWORD,
      ALLOW_ANONYMOUS_VIEWER: 'false',
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  viewerProcess.stdout.pipe(log);
  viewerProcess.stderr.pipe(log);
  viewerProcess.on('exit', (code) => {
    if (viewerProcess && code !== 0 && code !== null) {
      notes.push(`viewer exited with code ${code}; see ${logPath}`);
    }
  });

  const body = await waitForHealth(TIMEOUT);
  if (!body) {
    throw new Error(`viewer did not become healthy at ${URL_BASE}; see ${logPath}`);
  }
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

function record(step, ok, detail) {
  results.push({ step, status: ok ? 'PASS' : 'FAIL', detail: detail || '' });
}

function skip(step, detail) {
  results.push({ step, status: 'SKIP', detail: detail || '' });
}

async function step(name, fn, { optional = false } = {}) {
  if (process.env.SMOKE_DEBUG) console.error(`[step] ${name}`);
  try {
    const detail = await fn();
    record(name, true, detail || '');
    return true;
  } catch (error) {
    if (optional) {
      skip(name, error.message);
      return false;
    }
    record(name, false, error.message);
    return false;
  }
}

function assert(condition, message) {
  if (!condition) throw new Error(message);
}

function expectedConsoleError(text) {
  // The page opens the realtime socket before sign-in. It is refused with 401
  // until the login cookie exists; the app reconnects after login. Chromium
  // reports that expected probe as a console error.
  return /WebSocket connection to .*\/ws\/updates.* failed: HTTP Authentication failed/i.test(text);
}

function expectedFailedRequest(entry) {
  // Export chat probes the response headers, aborts that fetch on purpose, then
  // downloads the file through a normal link. Chromium reports the abort.
  if (entry.url.includes('/api/chats/') &&
    entry.url.includes('/export') &&
    /ERR_ABORTED/i.test(entry.errorText || '')) return true;
  // A media element may abort the tail of its request after the range response
  // arrived (Chromium does this for an OGG voice note it cannot decode here).
  // The route answered 200/206 for the same URL, so the load itself succeeded.
  if (/ERR_ABORTED/i.test(entry.errorText || '') && /\/media\//.test(entry.url)) {
    return mediaResponses.some((m) => m.url === entry.url && (m.status === 200 || m.status === 206));
  }
  return false;
}

function expectedBadResponse(entry) {
  // Signed-out realtime probes and the explicit auth check are allowed to 401.
  if (entry.status === 401 && /\/ws\/updates|\/api\/auth\/check/.test(entry.url)) return true;
  // Optional static probes that browsers make on their own.
  if (entry.status === 404 && /\/favicon\.ico$/.test(entry.url)) return true;
  return false;
}

async function main() {
  // ---- 1. Viewer up and healthy -------------------------------------------
  let started = false;
  let healthBody = await health();
  await step('viewer health', async () => {
    if (!healthBody) {
      const startedInfo = await startViewerIfNeeded();
      started = startedInfo.started;
      healthBody = startedInfo.health;
      if (started) notes.push(`started viewer with BACKUP_PATH=${BACKUP_PATH}`);
    }
    assert(healthBody?.status === 'ok', `health was ${JSON.stringify(healthBody)}`);
    assert(healthBody.database === 'connected', `database was ${JSON.stringify(healthBody.database)}`);
    return `${URL_BASE}/api/health -> ok (database connected)`;
  });

  if (!healthBody) {
    printReport();
    process.exit(1);
  }

  const browser = await chromium.launch({
    headless: HEADLESS,
    args: ['--autoplay-policy=no-user-gesture-required'],
  });
  const context = await browser.newContext({
    viewport: { width: 1280, height: 900 },
    acceptDownloads: true,
    // The assertions below are written in English. The viewer follows the
    // browser locale for its UI, so pin it instead of inheriting the host's
    // LANG (which made the same suite pass or fail by machine).
    locale: 'en-US',
  });
  const page = await context.newPage();

  page.on('console', (msg) => {
    if (msg.type() === 'error') consoleErrors.push({ text: msg.text(), location: msg.location() });
  });
  page.on('pageerror', (error) => pageErrors.push({ text: error.message }));
  page.on('requestfailed', (request) => {
    failedRequests.push({ url: request.url(), errorText: request.failure()?.errorText || '' });
  });
  page.on('response', (response) => {
    if (response.status() >= 400) {
      badResponses.push({ status: response.status(), url: response.url() });
    }
    try {
      if (/\/media\/[^/]+\/[^/]+$/.test(new URL(response.url()).pathname)) {
        mediaResponses.push({ status: response.status(), url: response.url() });
      }
    } catch {
      // data:/blob: responses are not media routes
    }
  });

  try {
    // ---- 2. Login through the real form -----------------------------------
    await step('login form', async () => {
      await page.goto(`${URL_BASE}/`, { waitUntil: 'domcontentloaded' });
      await page.locator('.login-page').waitFor({ state: 'visible', timeout: TIMEOUT });
      const username = page.locator('input[autocomplete="username"]');
      const password = page.locator('input[autocomplete="current-password"]');
      assert(await username.isVisible(), 'username field is not visible');
      assert(await password.isVisible(), 'password field is not visible');
      await username.fill(USERNAME);
      await password.fill(PASSWORD);
      const loginResponse = page.waitForResponse(
        (r) => r.url().includes('/api/login') && r.request().method() === 'POST',
        { timeout: TIMEOUT },
      );
      await page.locator('form button[type="submit"]').click();
      const res = await loginResponse;
      assert(res.status() === 200, `POST /api/login returned ${res.status()}`);
      const body = await res.json().catch(() => ({}));
      assert(body.success === true, `POST /api/login body was ${JSON.stringify(body)}`);
      await page.locator('.login-page').waitFor({ state: 'hidden', timeout: TIMEOUT });
      return `POST /api/login 200 (${body.role || 'role?'}) and the login card closed`;
    });

    // ---- 3. Chat list renders ---------------------------------------------
    await step('chat list', async () => {
      const rows = page.locator('.chat-row');
      await rows.first().waitFor({ state: 'visible', timeout: TIMEOUT });
      const count = await rows.count();
      assert(count > 0, 'no .chat-row elements rendered');
      const target = page.locator('.chat-row', { hasText: CHAT_TITLE }).first();
      await target.waitFor({ state: 'visible', timeout: TIMEOUT });
      const text = (await page.locator('.chat-list-pane').innerText()).slice(0, 400);
      return `${count} chat row(s); "${CHAT_TITLE}" visible; sidebar starts "${text.replace(/\s+/g, ' ').slice(0, 90)}…"`;
    });

    // ---- 4. Search --------------------------------------------------------
    // Run while the chat list owns the pane: the global search shows its
    // chat + message sections in the sidebar list.
    await step('search results', async () => {
      const search = page.getByRole('combobox', { name: 'Search chats and messages' });
      await search.fill(SEARCH_QUERY);
      await page.locator('#search-results').waitFor({ state: 'visible', timeout: TIMEOUT });
      await page.waitForFunction(
        () => document.querySelectorAll('#search-results [role="option"]').length > 0,
        null,
        { timeout: TIMEOUT },
      );
      const options = await page.locator('#search-results [role="option"]').count();
      const text = await page.locator('#search-results').innerText();
      assert(options > 0, 'search returned no options');
      assert(text.toLowerCase().includes(SEARCH_QUERY.toLowerCase()), `search results do not contain the query: ${text.slice(0, 200)}`);
      const hasMessageHit = /MESSAGES/i.test(text);
      await page.locator('button[aria-label="Clear search"]').click();
      await page.waitForTimeout(300);
      return `${options} result option(s), ${hasMessageHit ? 'chat + message hits' : 'chat hits only'}`;
    });

    // ---- 5. Open chat, assert sender/text/date separator ------------------
    let messagesVisible = false;
    await step('messages render', async () => {
      const target = page.locator('.chat-row', { hasText: CHAT_TITLE }).first();
      await target.click();

      // A forum opens its topic list first; pick the first topic.
      await sleep(600);
      const topic = page.locator('.chat-row').filter({ hasText: /^General/ }).first();
      if (await topic.count() && await topic.isVisible()) {
        await topic.click();
      }

      await page.locator('.message-bubble').first().waitFor({ state: 'visible', timeout: TIMEOUT });
      const bubbles = await page.locator('.message-bubble').count();
      const senders = await page.locator('.sender-name').count();
      const dates = await page.locator('.date-separator').count();
      const text = await page.locator('.messages-scroll').innerText();
      assert(bubbles > 0, 'no message bubbles rendered');
      assert(senders > 0, 'no .sender-name rendered');
      assert(dates > 0, 'no .date-separator rendered');
      assert(text.trim().length > 0, 'message pane is empty');
      messagesVisible = true;
      return `${bubbles} bubble(s), ${senders} sender name(s), ${dates} date separator(s)`;
    });

    // ---- 5. Scroll / paginate once ---------------------------------------
    if (messagesVisible) {
      await step('scroll/paginate', async () => {
        const scroll = page.locator('.messages-scroll');
        const before = await page.locator('.message-row').count();
        const metrics = await scroll.evaluate((el) => ({
          scrollHeight: el.scrollHeight,
          clientHeight: el.clientHeight,
          scrollTop: el.scrollTop,
        }));

        // flex-col-reverse: older messages live at negative scrollTop.
        await scroll.evaluate((el) => {
          el.scrollTop = -el.scrollHeight;
          el.dispatchEvent(new Event('scroll', { bubbles: true }));
        });

        const grew = await page
          .waitForFunction(
            (n) => document.querySelectorAll('.message-row').length > n,
            before,
            { timeout: Math.min(TIMEOUT, 12000) },
          )
          .then(() => true)
          .catch(() => false);

        const after = await page.locator('.message-row').count();
        const noOlder = await page.getByText('Nothing older in the archive').count();
        if (grew && after > before) {
          return `loaded an older page: ${before} -> ${after} message rows`;
        }
        if (noOlder > 0) {
          notes.push('scroll/paginate: fixture has no older page (the "Nothing older in the archive" marker is shown)');
          return `scroll examined (${before} rows; fixture has no older page)`;
        }
        // Some fixtures do not scroll yet because every message fits; verify the
        // container accepted a scroll position rather than silently doing nothing.
        const moved = await scroll.evaluate((el) => {
          const beforeTop = el.scrollTop;
          el.scrollTop = el.scrollHeight;
          const moved = el.scrollTop !== beforeTop;
          return { moved, canScroll: el.scrollHeight > el.clientHeight, metrics: { beforeTop, afterTop: el.scrollTop } };
        });
        assert(moved.moved || !moved.canScroll, `scroll container did not move and has overflow: ${JSON.stringify(moved)}`);
        notes.push('scroll/paginate: no additional page was loaded (fixture has no older rows)');
        return `scroll container checked (${before} rows, overflow ${metrics.scrollHeight > metrics.clientHeight ? 'yes' : 'no'})`;
      });
    } else {
      skip('scroll/paginate', 'messages did not render');
    }

    // ---- 7. Photo lightbox ------------------------------------------------
    await step('photo media', async () => {
      const photo = page.locator('button[aria-label^="Open photo"]').first();
      const count = await photo.count();
      assert(count > 0, 'no photo button in the chat');
      await photo.click();
      await page.locator('.lightbox').waitFor({ state: 'visible', timeout: TIMEOUT });
      const img = page.locator('.lightbox img').first();
      try {
        await img.waitFor({ state: 'visible', timeout: TIMEOUT });
        await page.waitForFunction(
          () => {
            const image = document.querySelector('.lightbox img');
            return image && image.complete && image.naturalWidth > 0;
          },
          null,
          { timeout: TIMEOUT },
        );
        const dims = await img.evaluate((i) => `${i.naturalWidth}x${i.naturalHeight}`);
        const src = await img.getAttribute('src');
        const media = mediaResponses.find((m) => src && new URL(m.url).pathname === src);
        assert(media, `no successful response recorded for ${src}`);
        assert(media.status === 200 || media.status === 206, `photo media GET returned ${media.status}`);
        return `GET ${new URL(media.url).pathname} ${media.status}, natural ${dims}, lightbox img loaded`;
      } finally {
        await page.locator('.lightbox button[aria-label="Close"]').click().catch(() => {});
        await page.locator('.lightbox').waitFor({ state: 'hidden', timeout: 5000 }).catch(() => {});
      }
    });

    // ---- 8. Voice message -------------------------------------------------
    if (REQUIRE_VOICE || (await page.locator('.audio-play').count()) > 0) {
    await step('voice media', async () => {
      const play = page.locator('.audio-play').first();
      const count = await play.count();
      assert(count > 0, 'no voice play button in the chat');
      const label = await play.getAttribute('aria-label');
      const seen = new Set(mediaResponses.map((m) => m.url));
      await play.click();
      const deadline = Date.now() + Math.min(TIMEOUT, 15000);
      let media = null;
      while (Date.now() < deadline) {
        media = mediaResponses.find((m) => !seen.has(m.url) && /\/media\//.test(m.url));
        if (media) break;
        await sleep(100);
      }
      assert(media, 'clicking play issued no media request');
      assert(media.status === 200 || media.status === 206, `voice media GET returned ${media.status}`);
      await page.locator('.audio-playbar').waitFor({ state: 'visible', timeout: TIMEOUT });
      const bar = (await page.locator('.audio-playbar').innerText()).replace(/\s+/g, ' ').slice(0, 80);
      return `${label || 'Play'} -> GET ${new URL(media.url).pathname} ${media.status}; player "${bar}"`;
    });
    } else {
      skip('voice media', 'chat has no voice message (SMOKE_REQUIRE_VOICE=0)');
    }

    // ---- 9. Export chat ---------------------------------------------------
    await step('export chat', async () => {
      await page.locator('button[aria-label="More actions"]').click();
      await page.locator('button', { hasText: 'Export chat' }).first().click();
      await page.locator('#export-modal-title').waitFor({ state: 'visible', timeout: TIMEOUT });
      const exportResponse = page
        .waitForResponse((r) => r.url().includes('/export') && r.request().method() === 'GET', { timeout: TIMEOUT })
        .catch(() => null);
      const downloadPromise = page.waitForEvent('download', { timeout: TIMEOUT }).catch(() => null);
      await page.locator('.tg-dialog-actions button', { hasText: 'Export' }).click();
      const [res, download] = await Promise.all([exportResponse, downloadPromise]);
      assert(res, 'no response to the Export chat request');
      assert(res.status() === 200, `GET export returned ${res.status()}`);
      const contentType = res.headers()['content-type'] || '';
      assert(/json/i.test(contentType), `export content-type was ${contentType || '(missing)'}`);
      assert(download, 'Export chat did not start a download');
      const name = download.suggestedFilename();
      assert(/\.json$/i.test(name), `download was not a JSON file: ${name}`);
      const path = await download.path();
      assert(path, 'download has no local path');
      const info = await stat(path);
      assert(info.size > 0, 'downloaded export file was empty');
      await page.getByText('Export started').waitFor({ state: 'visible', timeout: TIMEOUT }).catch(() => {});
      return `GET ${new URL(res.url()).pathname} 200 (${contentType}), download "${name}" ${info.size} bytes`;
    });
  } finally {
    // Let late console/network events land before judging them.
    await sleep(750);

    // ---- 10. Console / network cleanliness --------------------------------
    const realConsole = consoleErrors.filter((e) => !expectedConsoleError(e.text));
    const expectedConsole = consoleErrors.length - realConsole.length;
    const realPageErrors = pageErrors;
    const realFailed = failedRequests.filter((e) => !expectedFailedRequest(e));
    const expectedFailed = failedRequests.length - realFailed.length;
    const realBad = badResponses.filter((e) => !expectedBadResponse(e));
    const expectedBad = badResponses.length - realBad.length;

    const details = [];
    if (realConsole.length) details.push(`${realConsole.length} console error(s)`);
    if (realPageErrors.length) details.push(`${realPageErrors.length} page error(s)`);
    if (realFailed.length) details.push(`${realFailed.length} failed request(s)`);
    if (realBad.length) details.push(`${realBad.length} 4xx/5xx response(s)`);
    if (expectedConsole) details.push(`${expectedConsole} expected console error(s) ignored`);
    if (expectedFailed) details.push(`${expectedFailed} expected abort(s)`);
    if (expectedBad) details.push(`${expectedBad} expected 401/404 probe(s)`);
    record('console/network clean', details.every((d) => /ignored|intentional|expected/.test(d)), details.join('; ') || 'no errors');

    await context.close().catch(() => {});
    await browser.close().catch(() => {});
  }

  printReport();
}

function printReport() {
  const width = Math.max(20, ...results.map((r) => r.step.length)) + 2;
  console.log('');
  console.log('='.repeat(width + 60));
  console.log('BROWSER SMOKE TEST');
  console.log('='.repeat(width + 60));
  for (const r of results) {
    console.log(`${r.step.padEnd(width)} ${r.status.padEnd(5)} ${r.detail}`);
  }
  console.log('='.repeat(width + 60));

  if (consoleErrors.length) {
    console.log('\nConsole errors:');
    for (const e of consoleErrors) {
      const expected = expectedConsoleError(e.text);
      console.log(`  ${expected ? '[expected]' : '[UNEXPECTED]'} ${e.text}`);
    }
  }
  if (pageErrors.length) {
    console.log('\nPage errors:');
    for (const e of pageErrors) console.log(`  [UNEXPECTED] ${e.text}`);
  }
  if (failedRequests.length) {
    console.log('\nFailed requests:');
    for (const e of failedRequests) {
      const expected = expectedFailedRequest(e);
      console.log(`  ${expected ? '[expected]' : '[UNEXPECTED]'} ${e.url} (${e.errorText})`);
    }
  }
  if (badResponses.length) {
    console.log('\n4xx/5xx responses:');
    for (const e of badResponses) {
      const expected = expectedBadResponse(e);
      console.log(`  ${expected ? '[expected]' : '[UNEXPECTED]'} ${e.status} ${e.url}`);
    }
  }
  if (notes.length) {
    console.log('\nNotes:');
    for (const n of notes) console.log(`  - ${n}`);
  }

  const executed = results.filter((r) => r.status !== 'SKIP');
  const passed = results.filter((r) => r.status === 'PASS').length;
  const failed = results.filter((r) => r.status === 'FAIL').length;
  const skipped = results.filter((r) => r.status === 'SKIP').length;
  if (failed === 0) {
    console.log(`\nBROWSER SMOKE: OK ${passed}/${executed.length}${skipped ? ` (${skipped} skipped)` : ''}`);
  } else {
    console.log(`\nBROWSER SMOKE: FAIL ${failed} of ${executed.length} step(s) failed`);
  }
  process.exitCode = failed === 0 ? 0 : 1;
}

process.on('SIGINT', () => {
  stopViewer();
  process.exit(130);
});
process.on('SIGTERM', () => {
  stopViewer();
  process.exit(143);
});

try {
  await main();
} catch (error) {
  console.error('\nBROWSER SMOKE: FAIL — harness error');
  console.error(error);
  process.exitCode = 1;
} finally {
  stopViewer();
}
