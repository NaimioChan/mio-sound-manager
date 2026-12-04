// Take the README screenshot from the demo library.
//
//   python tools/make-showcase-library.py "%TEMP%\\Mio Demo Library"
//   ./tools/run-app.sh --cdp 9223
//   node tools/shot-readme.mjs [out.png] [port]
//
// The window is resized to 1600×1000 before the shot so the README image is the
// layout at a normal desktop size, not this machine's remembered 125% zoom and
// whatever width the last session left behind. The row it selects is a loop with
// a stated tempo and cover art, because that is the row that shows the most
// columns at once.
import { createRequire } from 'node:module'
import path from 'node:path'

const require = createRequire('C:/Users/Naimio/projects/slip-sound/package.json')
const { chromium } = require('playwright-core')

const out = process.argv[2] ?? path.join(process.cwd(), 'docs', 'screenshot.png')
const port = process.argv[3] ?? '9223'

const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`)
const page = browser.contexts().flatMap((c) => c.pages())[0]
if (!page) {
  console.error('no page on the debugger')
  process.exit(1)
}

// A stable viewport for the shot. `setViewportSize` on a Tauri window resizes the
// webview's content box, which is what a screenshot sees.
await page.setViewportSize({ width: 1600, height: 1000 })
await page.evaluate(() => {
  // The README is read in English, and the English copy is the key set.
  localStorage.setItem('mio:locale', 'en')
  // The shipped default view: no UCS columns, no description, cover on, and no
  // remembered widths — a profile that has dragged a column keeps that width, so
  // a shot that did not clear it would be showing this machine's old layout.
  localStorage.setItem('mio:column-hidden', JSON.stringify(['ucsCategory', 'ucsSubcategory', 'description']))
  localStorage.removeItem('mio:column-widths')
  localStorage.removeItem('mio:column-order')
  // The inspector remembers its width too; a shot should show the designed one.
  localStorage.removeItem('mio:inspector-width')
  // A neutral zoom so the row height and the type size are the default ones.
  localStorage.removeItem('mio:zoom')
})
await page.reload()
await page.waitForSelector('.app', { timeout: 30_000 })
await page.waitForFunction(() => document.querySelectorAll('.row').length > 0, { timeout: 30_000 })
await page.waitForTimeout(900)

// The Details panel is the half of the app a screenshot has to show; open it and
// give it a width that fits its own content.
await page.evaluate(() => {
  const toggle = document.querySelector('.inspector-strip')
  if (toggle && !document.querySelector('.inspector')) toggle.click()
})
await page.waitForTimeout(400)

// Pick the loop: a row with tempo, a cover and a name that reads well at 24px.
const row = page.locator('.row', { hasText: 'Drumloop_124BPM' }).first()
if ((await row.count()) === 0) {
  console.error('the demo library is not the one open; run tools/make-showcase-library.py first')
  await browser.close()
  process.exit(1)
}
await row.click()
// Selecting a row loads the waveform; the canvas paints a frame later.
await page.waitForTimeout(1400)

await page.screenshot({ path: out })
console.log(`shot: ${out}`)

// Report what actually landed in the image, so a bad shot is not silently
// committed: an empty cover column or a blank waveform looks fine at a glance.
const facts = await page.evaluate(() => ({
  rows: document.querySelectorAll('.row').length,
  covers: document.querySelectorAll('.row img').length,
  inspector: Boolean(document.querySelector('.inspector')),
  waveform: Boolean(document.querySelector('.waveform canvas')),
  dockName: document.querySelector('.dock-name')?.textContent?.trim() ?? null,
  theme: document.documentElement.dataset.mioTheme,
  locale: localStorage.getItem('mio:locale')
}))
console.log(JSON.stringify(facts, null, 1))
await browser.close()
