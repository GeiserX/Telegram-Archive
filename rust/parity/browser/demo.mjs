// SPDX-License-Identifier: GPL-3.0-or-later
import assert from 'node:assert/strict'
import { chromium } from 'playwright'
import { join } from 'node:path'

const { BASE, OUTPUT, USERNAME, PASSWORD, CHROME_CHANNEL } = process.env
assert.equal(new URL(BASE).hostname, '127.0.0.1')
for (const [name, width, height] of [['desktop', 1440, 900], ['mobile', 390, 844]]) {
  const browser = await chromium.launch({ channel: CHROME_CHANNEL || undefined, args: ['--disable-gpu'] })
  try {
    const context = await browser.newContext({
      viewport: { width, height }, deviceScaleFactor: 2, colorScheme: 'dark',
      hasTouch: name === 'mobile', isMobile: name === 'mobile', locale: 'en-US',
      reducedMotion: 'reduce', timezoneId: 'UTC', serviceWorkers: 'block',
    })
    await context.route('**/*', route => {
      if (new URL(route.request().url()).origin === BASE) return route.continue()
      return route.abort()
    })
    const login = await context.request.post(BASE + '/api/login', { data: { username: USERNAME, password: PASSWORD } })
    assert.equal(login.status(), 200)
    const page = await context.newPage()
    const errors = []
    page.on('pageerror', error => errors.push(error.name))
    page.on('response', response => {
      if (response.status() >= 400) console.log('HTTP',response.status(),new URL(response.url()).pathname)
      if (response.status() >= 500) errors.push(response.status() + ' ' + new URL(response.url()).pathname)
    })
    await page.goto(BASE + '/?theme=night')
    const hikers = page.locator('.chat-row h3').filter({ hasText: 'Weekend Hikers' }).first()
    await hikers.waitFor({ state: 'visible' })
    const palette = await page.evaluate(() => {
      const root = document.documentElement
      const css = getComputedStyle(root)
      return [root.dataset.theme, css.colorScheme, ...['bg','header','other','own'].map(key => css.getPropertyValue('--tg-' + key).trim())]
    })
    assert.deepEqual(palette, ['night','dark','14 22 33','23 33 43','24 37 51','43 82 120'])
    const shot = async label => {
      await page.evaluate(() => document.fonts.ready)
      await page.screenshot({ path: join(OUTPUT, name + '-' + label + '.png'), animations: 'disabled' })
    }
    const count = await page.locator('.chat-row h3').count()
    console.log(name, count, 'chat headings')
    assert.ok(count >= 14)
    await page.locator('.chat-row .chat-avatar img[alt="Weekend Hikers"]').first().waitFor()
    await page.locator('.chat-row .chat-avatar img').evaluateAll(images =>
      Promise.all(images.map(img => img.decode())))
    await shot('chats')
    await page.getByRole('button', {name: 'Main menu', exact: true}).click()
    const pending = page.locator('[aria-labelledby="menu-hide-pending-media-label"]')
    const service = page.locator('[aria-labelledby="menu-hide-service-messages-label"]')
    for (const option of [pending, service]) assert.equal(await option.getAttribute('aria-checked'), 'false')
    await service.click()
    await pending.click()
    for (const option of [pending, service]) assert.equal(await option.getAttribute('aria-checked'), 'true')
    await shot('filters')
    await page.keyboard.press('Escape')
    const filtered = page.waitForResponse(response => {
      const url = new URL(response.url())
      return url.pathname.endsWith('/messages') && url.searchParams.get('hide_pending_media') === '1'
        && url.searchParams.get('hide_service') === '1'
    })
    await hikers.click()
    assert.equal((await filtered).headers()['x-viewer-pending-media-hidden'], '1')
    const notice = page.getByRole('status').filter({hasText:'Some messages are hidden'})
    await notice.waitFor({timeout:5000})
    await shot('notice')
    const unfiltered = page.waitForResponse(response => {
      const url = new URL(response.url())
      return url.pathname.endsWith('/messages') && !url.searchParams.has('hide_pending_media')
        && !url.searchParams.has('hide_service')
    })
    await notice.getByRole('button', {name: 'Show all messages'}).click()
    await unfiltered
    await notice.waitFor({state:'hidden'})
    await page.locator('.message-row').first().waitFor()
    const album = page.locator('.message-row').filter({has: page.locator('.album-grid')}).filter({hasText: 'A few shots from the ridge loop'}).first()
    await album.waitFor({state:'attached'})
    // Mobile layout can push the album out of the lazy-load viewport as
    // older messages finish rendering. Track this album through row remounts.
    await page.waitForFunction(() => {
      const row = [...document.querySelectorAll('.message-row')].find(el =>
        el.querySelector('.album-grid') && el.textContent.includes('A few shots from the ridge loop'))
      if (!row) return false
      const grid = row.querySelector('.album-grid')
      const box = grid.getBoundingClientRect()
      if (box.top < 80 || box.bottom > innerHeight) {
        grid.scrollIntoView({block: 'center', behavior: 'instant'})
        return false
      }
      const images = [...grid.querySelectorAll('.album-item img')]
      return images.length === 4 && images.every(i => i.complete && i.naturalWidth > 0)
    }, null, {polling: 150, timeout: 20000})
    // Lazy image dimensions can make the existing chat scroll anchor move.
    await album.evaluate(async row => {
      const images = [...row.querySelectorAll('.album-item img')]
      if (images.length !== 4) throw Error('album size')
      await Promise.all(images.map(i => i.decode()))
      await document.fonts.ready
      row.scrollIntoView({block:'center',behavior:'instant'})
    })
    // The chat can re-anchor to the last message during a screenshot.
    // Verify the same grid is still in frame after capture, then keep the shot.
    const grid = album.locator('.album-grid')
    let framed = false
    for (let attempt = 0; attempt < 4 && !framed; ++attempt) {
      await grid.evaluate(el => el.scrollIntoView({block: 'center', behavior: 'instant'}))
      const visible = () => grid.evaluate(el => {
        const box = el.getBoundingClientRect()
        return box.top > 80 && box.bottom < innerHeight && box.height > 100
          && el.querySelectorAll('.album-item img').length === 4
          && [...el.querySelectorAll('img')].every(img => img.complete && img.naturalWidth > 0)
      })
      await grid.scrollIntoViewIfNeeded()
      if (!await visible()) continue
      await shot('album')
      framed = await visible()
    }
    assert.ok(framed, 'album moved out of frame during capture')
    await album.locator('.album-grid').screenshot({
      path: join(OUTPUT, name + '-photos.png'), animations: 'disabled'
    })
    for (const [tag,url] of Object.entries(JSON.parse(process.env.MEDIA))) {
      const seconds = await page.evaluate(async ({tag,url}) => {
        const player = document.createElement(tag)
        player.muted = true
        player.src = url
        document.body.append(player)
        try {
          const initial = player.currentTime
          const progress = new Promise((resolve, reject) => {
            player.addEventListener('error', () => reject(Error('media decode failed')), { once: true })
            player.addEventListener('timeupdate', () => {
              if (player.currentTime > initial && (tag !== 'video' || player.videoWidth > 0)) resolve()
            })
          })
          await Promise.race([
            Promise.all([player.play(), progress]),
            new Promise((_,reject)=>setTimeout(()=>reject(Error('play timeout')),15000))
          ])
          if (!Number.isFinite(player.duration) || player.duration <= 0) throw Error('invalid duration')
          return player.duration
        } finally { player.pause(); player.remove() }
      },{tag,url})
      console.log(name,tag,seconds)
    }
    assert.deepEqual(errors, [])
    await context.close()
  } finally { await browser.close() }
}
