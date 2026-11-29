// On-demand stress checks for search terms, virtual scrolling, audition churn,
// and search latency.
//
//   node tools/check-stress.mjs [port] [--strict]
//
// Run when frontend/backend data structures or algorithms change. This is not
// part of the routine feature-check loop; it deliberately bursts requests at the
// real window and engine to catch stale results, stuck windows, and decode races.
//
// Every check prints how long it took. The `search latency` section at the end
// measures the real IPC round trip (count_matching / search) the way the table
// pays it, and prints p50/p95 per case. Those cases are **report-only** unless
// `--strict` is passed: a slow machine is not a broken feature, but a broad
// prefix that costs 20x a normal term is worth seeing.
//
// The budgets scale with the library size — a fixed millisecond number would
// fail a 19-file fixture and pass a 1M-row library. They are **not** calibrated
// on today's numbers: a budget set at the current cost can only ever pass, which
// is how the 1M regression stayed invisible. Each broad-prefix budget is set
// where the query should land once the two defects below are fixed, so this
// script reports SLOW on an unfixed build by design.
//
// The two defects it is watching for, measured on a 1,006,569-row library:
//
//   1. `count_search_mode` joins `sounds` only to count rows, and the FTS scan
//      already yields every rowid. `wav` counts in 18.0 s with the join, 0.22 s
//      without.
//   2. `build_search_sql_for` orders the page by `s.filename`, so SQLite
//      materialises every hit id and sorts it through a temp B-tree to return
//      500. `s` pages in 2.9 s that way, 1.2 s when the ORDER BY is dropped.
import { createRequire } from 'node:module'

const require = createRequire('C:/Users/Naimio/projects/slip-sound/package.json')
const { chromium } = require('playwright-core')

const argv = process.argv.slice(2)
const strict = argv.includes('--strict') || process.env.MIO_STRESS_STRICT === '1'
const port = argv.find((arg) => !arg.startsWith('--')) ?? '9223'
const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`)
const page = browser.contexts().flatMap((context) => context.pages())[0]
if (!page) {
  console.error('no page on the debugger')
  process.exit(1)
}

const pageErrors = []
page.on('pageerror', (error) => pageErrors.push(error.message))
await page.evaluate(() => {
  localStorage.setItem('mio:locale', 'en')
  localStorage.setItem('mio:settings', JSON.stringify({ autoPlay: true }))
})
await page.reload()
await page.waitForSelector('.row[data-path]', { timeout: 90_000 })
await page.waitForFunction(
  () => document.querySelector('.table')?.dataset.querying === 'false',
  undefined,
  { timeout: 30_000 }
)

const problems = []
const slow = []
const check = (ok, label, detail = '', ms = null) => {
  const timing = ms === null ? '' : ` [${Math.round(ms)} ms]`
  if (!ok) problems.push(`${label}${detail ? ` (${detail})` : ''}`)
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${label}${timing}${detail ? ` — ${detail}` : ''}`)
}
/** Run `body` and report its elapsed wall time next to the assertion. */
const timed = async (body) => {
  const started = Date.now()
  const value = await body()
  return { value, ms: Date.now() - started }
}
const waitSettled = () =>
  page.waitForFunction(
    () => {
      const table = document.querySelector('.table')
      return table?.dataset.querying === 'false' && table.dataset.epoch === table.dataset.segmentsEpoch
    },
    undefined,
    { timeout: 30_000 }
  )
/** Wait until the table has at least `min` real (non-skeleton) rows painted. */
const waitPainted = (min = 5) =>
  page.waitForFunction(
    (want) => document.querySelectorAll('.table-body .row:not(.skeleton)').length >= want,
    min,
    { timeout: 30_000 }
  )
const addTerm = (term) =>
  page.evaluate((value) => {
    const input = document.querySelector('#search-input')
    input.value = value
    input.dispatchEvent(new CustomEvent('valueChange', { detail: value, bubbles: true }))
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, composed: true }))
  }, term)
const matching = async () =>
  page.evaluate(() => {
    const text = document.querySelector('#match-count')?.textContent ?? ''
    return Number(text.replace(/\D/g, '')) || 0
  })
const rowCount = () => page.locator('.row[data-path]').count()
const invoke = (command, args = {}) =>
  page.evaluate(([name, payload]) => window.__TAURI_INTERNALS__.invoke(name, payload), [command, args])

// ---------------------------------------------------------------------------
// Search latency, measured through the same IPC the table uses.
//
// Each case is one warm-up call (not counted) plus five measured calls, timed
// inside the page so the CDP round trip is not part of the number. That covers
// serde, `spawn_blocking`, SQLite and the response serialisation — everything
// between a scroll frame asking for rows and the rows arriving.
// ---------------------------------------------------------------------------
const stats = (samples) => {
  const sorted = [...samples].sort((a, b) => a - b)
  const at = (fraction) => sorted[Math.min(sorted.length - 1, Math.floor(fraction * sorted.length))]
  return { min: sorted[0], p50: at(0.5), p95: at(0.95), max: sorted.at(-1) }
}
/** One aligned latency line; returns whether p95 blew its budget. */
const reportLatency = (label, s, budget) => {
  const over = s.p95 > budget
  console.log(
    `  ${label.padEnd(30)} p50 ${s.p50.toFixed(0).padStart(5)} ms  p95 ${s.p95
      .toFixed(0)
      .padStart(5)} ms  max ${s.max.toFixed(0).padStart(5)} ms  budget ${budget
      .toFixed(0)
      .padStart(5)} ms  ${over ? 'SLOW' : 'ok'}`
  )
  if (over) slow.push(`${label}: p95 ${s.p95.toFixed(0)} ms > budget ${budget.toFixed(0)} ms`)
  return over
}
const measure = (command, request, runs = 5) =>
  page.evaluate(
    async ([name, payload, count]) => {
      const call = () => window.__TAURI_INTERNALS__.invoke(name, payload)
      await call()
      const samples = []
      for (let i = 0; i < count; i++) {
        const started = performance.now()
        await call()
        samples.push(performance.now() - started)
      }
      return samples
    },
    [command, request, runs]
  )

// A budget that grows with the library: a fixed millisecond number would be
// meaningless on both a 19-file fixture and a 1M-row index.
const rows = await invoke('count_matching', { request: { query: '' } })
const budgetFor = (per100k, floor) => floor + (rows / 100_000) * per100k

const pageRequest = (query, extra = {}) => ({
  query,
  sortBy: 'filename',
  sortDir: 'asc',
  limit: 500,
  offset: 0,
  ...extra
})

// Counts first: the deep-offset case needs the hit count to know where the tail
// of the result set actually is.
//
// The `broad prefix` entries are the ones that catch the current defect. A
// prefix that matches most of the library (`s` hits 96% of a 1M index, `wav`
// 97%) costs the count 2-4 s and the page another 2-3 s. On the 289k reference
// library the same query is ~0.6 s, so the growth is superlinear and a 1M
// library is where it becomes a hang.
const countCases = [
  { label: 'count - selective "kick"', query: 'kick', per100k: 12, floor: 40 },
  { label: 'count - broad "loop"', query: 'loop', per100k: 70, floor: 60 },
  // Budgets for the two broad prefixes come from the achievable shape, not from
  // today's numbers: `SELECT COUNT(*) FROM sounds_fts WHERE sounds_fts MATCH ?`
  // with the pointless `JOIN sounds` removed costs 1.2 s for `s` and 0.2 s for
  // `wav` on the 1M library, against 2.6 s / 2.2 s with it. Today's run is
  // expected to report SLOW here until that join goes away.
  { label: 'count - broad prefix "s"', query: 's', per100k: 40, floor: 150 },
  { label: 'count - broad prefix "wav"', query: 'wav', per100k: 30, floor: 150 },
  { label: 'count - no hit', query: 'zzqvqq', per100k: 6, floor: 30 }
]
const counts = {}
console.log(`\nsearch latency (library: ${rows.toLocaleString()} rows, budget scales per 100k)`)
for (const entry of countCases) {
  const samples = await measure('count_matching', { request: { query: entry.query } })
  counts[entry.query] = await invoke('count_matching', { request: { query: entry.query } })
  reportLatency(entry.label, stats(samples), budgetFor(entry.per100k, entry.floor))
}

const kickHits = counts.kick ?? 0
const deepOffset = Math.max(0, kickHits - 600)
const pageCases = [
  {
    label: 'page - first 500 "kick"',
    request: pageRequest('kick'),
    per100k: 25,
    floor: 50
  },
  {
    label: `page - deep offset ${deepOffset.toLocaleString()}`,
    request: pageRequest('kick', { offset: deepOffset }),
    per100k: 80,
    floor: 100
  },
  {
    label: 'page - broad "loop"',
    request: pageRequest('loop'),
    per100k: 90,
    floor: 60
  },
  {
    label: 'page - broad prefix "s"',
    request: pageRequest('s'),
    // 1M measured 2.9 s: the page branch materialises all 964k hit ids and sorts
    // them through a temp B-tree just to return 500. A budget set at today's
    // cost would only ever pass, so this one is set where the query should land
    // once the sort stops being over the whole hit set.
    per100k: 60,
    floor: 150
  },
  {
    label: 'page - sorted by duration',
    request: pageRequest('kick', { sortBy: 'duration' }),
    per100k: 50,
    floor: 50
  }
]
for (const entry of pageCases) {
  const samples = await measure('search', { request: entry.request })
  reportLatency(entry.label, stats(samples), budgetFor(entry.per100k, entry.floor))
}

// The number a user actually feels: commit a term, and time until the table has
// both recounted and painted real rows. The path has no percentile — it runs
// once — so it compares its single measurement against the same kind of budget.
// `s` is included because a one-letter query is not a contrived input: typing
// while the search box commits on Enter, and any word the user is part-way
// through passes through a broad prefix. It measured 8.4 s on a 1M library.
for (const term of ['kick', 's']) {
  const commit = await timed(async () => {
    await addTerm(term)
    await waitSettled()
    await waitPainted()
  })
  reportLatency(
    `ui - commit "${term}" -> rows`,
    { min: commit.ms, p50: commit.ms, p95: commit.ms, max: commit.ms },
    // The commit path pays count + page + paint. The broad prefix gets its own
    // floor because it is the case that hurts: 8.4 s on a 1M library, 2.1 s on
    // the 289k reference, both against a fixed 120 ms baseline for a normal term.
    term === 's' ? budgetFor(60, 400) : budgetFor(60, 120)
  )
  await page.locator('#search-input').evaluate((input) =>
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, composed: true }))
  )
  await waitSettled()
}

// Burst Enter commits. These conditions intentionally produce an arbitrary final
// result count; compare the UI with an independent count from the same IPC contract.
const terms = ['kick', 'snare', 'hat', 'tom', 'clap', 'kikc', 'zzqv-no-hit', 'AND OR *']
const burst = await timed(async () => {
  await page.evaluate((values) => {
    const input = document.querySelector('#search-input')
    for (const value of values) {
      input.value = value
      input.dispatchEvent(new CustomEvent('valueChange', { detail: value, bubbles: true }))
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, composed: true }))
    }
  }, terms)
  await waitSettled()
})
check((await page.locator('.query-chip').count()) === terms.length, 'rapid term commits retain every chip', '', burst.ms)
const termQuery = terms.join(' ')
const independentCount = await invoke('count_matching', { request: { query: termQuery } })
check((await matching()) === independentCount, 'burst results agree with backend count', `${await matching()} / ${independentCount}`)

// Remove most terms without waiting between clicks, then leave one known hit.
const removals = await timed(async () => {
  for (const term of terms.slice(1)) await page.locator('.query-chip').filter({ hasText: term }).click()
  await waitSettled()
})
check((await page.locator('.query-chip').count()) === 1, 'rapid chip removal leaves only the retained term', '', removals.ms)
check((await rowCount()) > 0, 'removing false-positive filters restores rows')

// A typo/no-hit term narrows the result to empty; removing just that term recovers.
const typo = await timed(async () => {
  await addTerm('kikc')
  await waitSettled()
})
check((await rowCount()) === 0, 'misspelled term produces an empty result', '', typo.ms)
check((await page.locator('.table-empty').count()) === 1, 'empty result state remains visible')
const recovery = await timed(async () => {
  await page.locator('.query-chip').filter({ hasText: 'kikc' }).click()
  await waitSettled()
  await page.waitForSelector('.row[data-path]', { timeout: 10_000 })
})
check((await rowCount()) > 0, 'removing typo recovers the valid search', '', recovery.ms)

// Rapidly clear the remaining search condition with Escape.
const cleared = await timed(async () => {
  await page.locator('#search-input').evaluate((input) =>
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, composed: true }))
  )
  await waitSettled()
})
check((await page.locator('.query-chip').count()) === 0, 'Escape clears committed search terms', '', cleared.ms)

// Alternate deep scrollbar jumps faster than requests can finish. The final
// viewport must resolve to real rows rather than remaining on skeletons.
const totalMatches = await matching()
const jumps = Array.from({ length: 36 }, (_, i) =>
  Math.round(Math.max(0, totalMatches - 30) * (i % 2 === 0 ? 0.92 : 0.03))
)
const scrolling = await timed(async () => {
  for (const index of jumps) {
    await page.evaluate((target) => {
      const body = document.querySelector('.table-body')
      body.scrollTop = target * 28
      body.dispatchEvent(new Event('scroll'))
    }, index)
  }
  const finalScroll = jumps.at(-1)
  await page.waitForFunction(
    (target) =>
      [...document.querySelectorAll('.table-body .row:not(.skeleton)')].some(
        (row) => Math.abs(Number(row.dataset.index) - target) < 40
      ),
    finalScroll,
    { timeout: 20_000 }
  )
})
check((await page.locator('.table-body .row:not(.skeleton)').count()) >= 5, 'rapid scroll repaints a populated viewport', '', scrolling.ms)
check((await rowCount()) < 100, 'virtualized DOM remains bounded during scroll')

// Rapid audition burst stresses overlapping decode/publish requests. Clicking a
// row activates it synchronously; after all clicks, the last target must win.
await page.evaluate(() => {
  const body = document.querySelector('.table-body')
  body.scrollTop = 0
  body.dispatchEvent(new Event('scroll'))
})
await page.waitForFunction(() => document.querySelectorAll('.row[data-path]').length >= 12, undefined, { timeout: 15_000 })
const auditionRows = page.locator('.row[data-path]')
const auditionCount = Math.min(20, await auditionRows.count())
let lastName = ''
const audition = await timed(async () => {
  for (let i = 0; i < auditionCount; i++) {
    const row = auditionRows.nth(i)
    // The name cell may append a shared-description count (for example `x428`),
    // while the dock intentionally shows only the real filename.
    const path = await row.getAttribute('data-path')
    lastName = path?.split(/[\\/]/).pop()?.trim() ?? ''
    await row.click()
  }
  await page.waitForFunction((name) => document.querySelector('.dock-name')?.textContent?.trim() === name, lastName, { timeout: 20_000 })
})
check((await page.locator('.row.active[data-path]').count()) === 1, 'rapid audition leaves one active row', '', audition.ms)
check((await page.locator('.wave-overlay.bad').count()) === 0, 'rapid audition leaves no decode error')
const playback = await invoke('get_playback_position')
check(typeof playback.playing === 'boolean', 'playback IPC still responds after audition burst')

check(pageErrors.length === 0, 'no uncaught frontend errors', pageErrors.slice(0, 3).join(' | '))

if (slow.length > 0) {
  console.log(`\nsearch latency over budget (${strict ? 'failing' : 'report only, pass --strict to fail'}):`)
  for (const entry of slow) console.log(`  - ${entry}`)
}
// Latency overruns are a separate list from the correctness problems; in strict
// mode they are the only thing that decides the exit code, so printing them
// under `stress problems` as well would say the same thing twice.
if (problems.length === 0 && !(strict && slow.length > 0)) console.log('\nstress: OK')
else if (problems.length > 0) {
  console.log('\nstress problems:')
  for (const problem of problems) console.log(`  - ${problem}`)
}
await browser.close()
process.exit(problems.length === 0 && !(strict && slow.length > 0) ? 0 : 1)
