// SPDX-License-Identifier: GPL-3.0-or-later
import assert from 'node:assert/strict'
import { chromium } from 'playwright'
import { join } from 'node:path'

const { BASE, OUTPUT, USERNAME, PASSWORD, CHROME_CHANNEL } = process.env
const CI_TIMEOUT = 60_000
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
    await page.goto(BASE + '/?theme=night', { waitUntil: 'networkidle', timeout: CI_TIMEOUT })
    const hikers = page.locator('.chat-row h3').filter({ hasText: 'Weekend Hikers' }).first()
    await hikers.waitFor({ state: 'visible', timeout: CI_TIMEOUT })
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
    await shot('chats')
    // Only the lists scroll. Hidden text in a row below the first screen must
    // not make the page itself scroll and push the header out of the window.
    const layout = await page.evaluate(() => {
      const app = document.querySelector('#app')
      const names = [...document.querySelectorAll('.chat-row-chips .sr-only')]
      return { overflow: app.scrollHeight - app.clientHeight,
        below: names.filter(el => el.closest('.chat-row').getBoundingClientRect().top > innerHeight).length }
    })
    assert.ok(layout.below > 0, 'the demo has a chat of several accounts below the first screen')
    assert.equal(layout.overflow, 0, name + ': the page scrolls')
    await hikers.click()
    await page.locator('.message-row').first().waitFor({ timeout: CI_TIMEOUT })
    const album = page.locator('.message-row').filter({has: page.locator('.album-grid')}).filter({hasText: 'A few shots from the ridge loop'}).first()
    await album.waitFor({state:'attached', timeout:CI_TIMEOUT})
    await album.scrollIntoViewIfNeeded()
    await album.evaluate(el => el.scrollIntoView({block:'center'}))
    await album.locator('.album-item img').first().waitFor({ state:'attached', timeout:CI_TIMEOUT })
    await page.waitForFunction(() => {
      const images = [...document.querySelectorAll('.album-grid img')]
      return images.length === 4 && images.every(image => image.complete && image.naturalWidth > 0)
    }, null, {timeout:CI_TIMEOUT})
    // Lazy image dimensions can make the existing chat scroll anchor move.
    await album.evaluate(async row => {
      const images = [...row.querySelectorAll('.album-item img')]
      if (images.length !== 4) throw Error('album size')
      await Promise.all(images.map(i => i.decode()))
      await document.fonts.ready
      row.scrollIntoView({block:'center',behavior:'instant'})
    })
    await page.waitForFunction(() => {
      const rows=[...document.querySelectorAll('.message-row')].filter(el => el.querySelector('.album-grid') && el.textContent.includes('A few shots from the ridge loop'))
      return rows.some(row => {
        const box=row.querySelector('.album-grid').getBoundingClientRect()
        return box.top > 80 && box.bottom < innerHeight && box.height > 100
      })
    }, null, {timeout:CI_TIMEOUT})
    await shot('album')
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
          await Promise.race([player.play(), new Promise((_,reject)=>setTimeout(()=>reject(Error('play timeout')),15000))])
          const duration = player.duration
          await new Promise(resolve => setTimeout(resolve, 350))
          if (player.currentTime <= 0 || !Number.isFinite(duration)) throw Error('no playback')
          return duration
        } finally { player.pause(); player.remove() }
      },{tag,url})
      console.log(name,tag,seconds)
    }
    assert.deepEqual(errors, [])
    await context.close()
  } finally { await browser.close() }
}
