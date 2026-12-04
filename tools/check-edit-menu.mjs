// The two behaviours this release adds, driven over CDP against the real build:
//
//   node tools/check-edit-menu.mjs [port]
//
// 1. A right-click in a text field opens the hand-drawn Cut/Copy/Paste menu
//    (the native one is switched off at startup, so this is the only way to
//    paste into the search box), and Paste really moves clipboard text.
// 2. The version label is a button that re-checks on click and turns into an
//    install prompt when the API reports a newer release.
//
// The update check is faked by intercepting `invoke('check_update')` in the
// page: the shipped build is always the newest release at the time it ships, so
// a real call returns null and the highlight path would never be exercised.
import { createRequire } from 'node:module'

const require = createRequire('C:/Users/Naimio/projects/slip-sound/package.json')
const { chromium } = require('playwright-core')

const port = process.argv[2] ?? '9223'
const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`)
const page = browser.contexts().flatMap((c) => c.pages())[0]
if (!page) {
  console.error('no page on the debugger')
  process.exit(1)
}

const problems = []
const check = (ok, label, detail = '') => {
  if (!ok) problems.push(`${label}${detail ? ` (${detail})` : ''}`)
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${label}${detail ? ` — ${detail}` : ''}`)
}

await page.evaluate(() => localStorage.setItem('mio:locale', 'en'))
await page.reload()
await page.waitForSelector('.app', { timeout: 30_000 })
await page.waitForTimeout(1200)

// --- the version label ------------------------------------------------------

const version = await page.evaluate(() => {
  const el = document.querySelector('.status-version')
  return el
    ? { text: el.textContent?.trim() ?? '', tag: el.tagName, update: el.dataset.update ?? null }
    : null
})
check(version !== null, 'the status bar carries a version label')
check(version?.tag === 'BUTTON', 'the version label is clickable', version?.tag ?? '')
check(
  (version?.text ?? '').startsWith('v'),
  'the label still reads as a version',
  version?.text ?? ''
)
check(version?.update === null, 'a current build shows no update', String(version?.update))

// --- the update highlight, with the check faked ------------------------------

// The mount-time check has to settle first: while it is in flight the label is
// disabled, and a click on a disabled button is not a click.
await page.waitForFunction(
  () => {
    const el = document.querySelector('.status-version')
    return el instanceof HTMLButtonElement && !el.disabled
  },
  { timeout: 30_000 }
)

// `window.__TAURI_INTERNALS__.invoke` is non-writable, so the fake goes through
// the hook `update.ts` exposes for exactly this (the same pattern as
// `__mioApplyZoom`). A shipped build is always the newest release, so a real
// check returns null and the highlight would never run.
await page.evaluate(() => {
  window.__mioUpdate?.reset()
  window.__mioUpdate?.fake({
    version: '9.9.9',
    pageUrl: 'https://example.invalid/release',
    assetUrl: 'https://example.invalid/setup.exe',
    assetName: 'setup.exe'
  })
})

await page.locator('.status-version').click()
await page.waitForTimeout(300)

const highlighted = await page.evaluate(() => {
  const el = document.querySelector('.status-version')
  return el
    ? {
        hasUpdate: el.classList.contains('has-update'),
        update: el.dataset.update ?? null,
        title: el.getAttribute('title') ?? '',
        calls: window.__mioUpdate?.checks ?? 0
      }
    : null
})
check(highlighted?.calls === 1, 'clicking the label runs the check', String(highlighted?.calls))
check(highlighted?.hasUpdate === true, 'an available update highlights the label')
check(highlighted?.update === '9.9.9', 'the label carries the new version', String(highlighted?.update))
check(
  (highlighted?.title ?? '').includes('9.9.9'),
  'the tooltip names the new version',
  highlighted?.title ?? ''
)

// Put the version back so the rest of the session is not stuck on a fake update.
await page.reload()
await page.waitForSelector('.app', { timeout: 30_000 })
await page.waitForTimeout(1000)

// --- the text field's edit menu ---------------------------------------------

// Seed the clipboard through the same command the menu uses, so the test does
// not depend on the OS clipboard's previous contents.
await page.evaluate(async () => {
  await window.__TAURI_INTERNALS__.invoke('clipboard_write', { text: 'pasted-marker' })
})

const input = page.locator('#search-input')
await input.click()
// The search box is an `ix-input`: the real `<input>` is inside its shadow root,
// which `querySelector` on the host does not cross. Playwright's own locator does.
await page.locator('#search-input input').focus()

await page.evaluate(() => {
  const host = document.querySelector('#search-input')
  const inner = host?.shadowRoot?.querySelector('input')
  inner?.dispatchEvent(
    new MouseEvent('contextmenu', { bubbles: true, composed: true, clientX: 320, clientY: 150 })
  )
})
await page.waitForTimeout(200)

const items = await page.evaluate(() =>
  [...document.querySelectorAll('.menu .menu-item')].map((el) => el.dataset.menuId)
)
check(
  items.join(',') === 'cut,copy,paste,select-all',
  'a right-click in the search box opens the edit menu',
  items.join(',')
)

const pasteDisabled = await page.evaluate(
  () => document.querySelector('.menu-item[data-menu-id="paste"]')?.disabled ?? null
)
check(pasteDisabled === false, 'Paste is offered in a writable field')

await page.locator('.menu-item[data-menu-id="paste"]').click()
await page.waitForTimeout(400)

const afterPaste = await page.evaluate(() => {
  const host = document.querySelector('#search-input')
  return { hostValue: host?.value ?? null, innerValue: host?.shadowRoot?.querySelector('input')?.value ?? null }
})
check(
  afterPaste.innerValue === 'pasted-marker',
  'Paste puts the clipboard text into the field',
  JSON.stringify(afterPaste)
)
check(
  afterPaste.hostValue === 'pasted-marker',
  'the iX host mirrors the pasted value',
  JSON.stringify(afterPaste)
)

// A right-click that lands on no text field must not open the edit menu; the
// window has no other use for it.
await page.evaluate(() => {
  document.querySelector('.main-head')?.dispatchEvent(
    new MouseEvent('contextmenu', { bubbles: true, composed: true, clientX: 200, clientY: 60 })
  )
})
await page.waitForTimeout(200)
const strayMenu = await page.evaluate(() => document.querySelectorAll('.menu').length)
check(strayMenu === 0, 'a right-click outside a field opens nothing', String(strayMenu))

// Clear the pasted marker so the next session starts clean.
await page.evaluate(() => {
  const host = document.querySelector('#search-input')
  const inner = host?.shadowRoot?.querySelector('input')
  if (inner) {
    inner.value = ''
    inner.dispatchEvent(new Event('input', { bubbles: true, composed: true }))
  }
})

await browser.close()
if (problems.length === 0) {
  console.log('\nedit menu: OK')
  process.exit(0)
}
console.log('\nedit menu problems:')
for (const p of problems) console.log(`  - ${p}`)
process.exit(1)
