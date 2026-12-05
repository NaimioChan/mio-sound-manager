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
// where the query should land once the defects below are fixed, so this script
// reports SLOW on an unfixed build by design.
//
// The three defects it is watching for, measured on a 1,006,569-row library:
//
//   1. `count_search_mode` joins `sounds` only to count rows, and the FTS scan
//      already yields every rowid. `wav` counts in 18.0 s with the join, 0.22 s
//      without.
//   2. `build_search_sql_for` orders the page by `s.filename`, so SQLite
//      materialises every hit id and sorts it through a temp B-tree to return
//      500. `s` pages in 2.9 s that way, 1.2 s when the ORDER BY is dropped.
//   3. The hit-set page (`build_hit_set_sql`) pinned `INDEXED BY idx_filename`
//      whatever the sort column was, so a wide hit set sorted by anything else
//      walked the name index and then temp-sorted the candidates. The cost grew
//      with the offset, which was the reported hang: on the 289k reference
//      library, `s` sorted by duration cost 0.97 s at offset 0 and 15 s at
//      offset 144,477 (21.8 s at the tail). Fixed by joining the hit set to
//      `sounds` and giving every sortable column a composite sort index; the
//      same page is now ~0.07 s and the `ui - sort+drag` case paints in ~160 ms.
//      These cases now pass, and `--strict` is the gate that keeps them fixed.
//
// The sorted/deep-offset cases below were added while the defect was live and
// are now the regression gate for the fix: they pass on the composite-index
// shape and `--strict` turns any regression into a failure.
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
/**
 * One page call per run, with the offset it was sent at.
 *
 * A sort + deep offset is a single sample that the table pays on a scrollbar
 * drag, so `measure` would only time the same offset repeatedly and hide the
 * shape of the curve. Five offsets across the hit set show whether the cost
 * grows with the offset — which is what a walk over a foreign sort index does.
 */
const measureOffsets = (request, offsets, runs = 2) =>
  page.evaluate(
    async ([payload, offsets, count]) => {
      const out = []
      for (const offset of offsets) {
        const call = () => window.__TAURI_INTERNALS__.invoke('search', { request: { ...payload, offset } })
        await call()
        const samples = []
        for (let i = 0; i < count; i++) {
          const started = performance.now()
          await call()
          samples.push(performance.now() - started)
        }
        out.push({ offset, samples })
      }
      return out
    },
    [request, offsets, runs]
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

// ---------------------------------------------------------------------------
// A broad search, a user-chosen sort, and a scrollbar drag into the middle of
// the list.
//
// This is the reported freeze. The broad hit set is what takes the temp-table
// route (`build_paged_sql`), and that route's page is
// `sounds s INDEXED BY idx_filename ... ORDER BY <sort>`. `idx_filename` cannot
// serve a sort by any other column, so the statement walks the name index and
// temp-sorts every candidate it touches — and a deep `OFFSET` is paid inside
// that sort, not after it. On the 289k reference library with `s` (all rows
// match) sorted by duration, offset 0 costs ~1 s and offset 144,477 costs
// ~15 s; the same page read as ids first and joined back costs ~2.4 s.
//
// The offsets are a fixed set rather than a curve: the table fetches 500-row
// segments, so a drag lands on `n * 500`. Fractions of the hit count keep the
// case meaningful on a small fixture too, where the last offset would otherwise
// be past the end of the result set.
// ---------------------------------------------------------------------------
const sortCases = [
  { label: 'broad sort - duration', sortBy: 'duration', full: true },
  { label: 'broad sort - bpm', sortBy: 'bpm', full: false },
  { label: 'broad sort - filesize', sortBy: 'filesize', full: false }
]
// Every sort column the table can send, so a new column cannot quietly take a
// shape no case covers. `filename` is excluded: it is the one sort that the walk
// can serve, and the first-page cases above already cover it.
const sortedColumns = [
  'favorite',
  'category',
  'ucs_category',
  'ucs_subcategory',
  'duration',
  'bpm',
  'channels',
  'sample_rate',
  'filesize',
  'description',
  'cover'
]
const broadHits = Math.max(counts.loop ?? 0, counts.kick ?? 0)
// Three points on the curve, not five: the head, the middle and the tail are the
// ones a scrollbar drag passes through, and each one costs a real page on the
// unfixed shape. `bpm` and `filesize` are sampled at the middle only — they are
// there to prove the defect is about "any sort that is not filename", not about
// one column, and a full curve each would make a broken build take minutes to
// report what one offset already shows.
const deepOffsets = [0, 0.5, 0.95].map((fraction) =>
  Math.max(0, Math.min(Math.round(broadHits * fraction), Math.max(0, broadHits - 500)))
)
for (const entry of sortCases) {
  const offsets = entry.full ? deepOffsets : [deepOffsets[1]]
  const rowsByOffset = await measureOffsets(
    pageRequest('loop', { sortBy: entry.sortBy, sortDir: 'asc' }),
    offsets,
    1
  )
  const worst = rowsByOffset.reduce(
    (acc, sample) => {
      const s = stats(sample.samples)
      return s.p95 > acc.s.p95 ? { offset: sample.offset, s } : acc
    },
    { offset: offsets[0], s: stats(rowsByOffset[0].samples) }
  )
  // The budget is set where the page should land once the sort is served by an
  // index instead of a temp B-tree: the reference library's `loop` sorted by
  // duration costs 0.3 s at the tail that way, and a 1M library is ~3.5x the
  // rows. It is deliberately not set at today's 4 s.
  reportLatency(
    `${entry.label} @ ${worst.offset.toLocaleString()}`,
    worst.s,
    budgetFor(60, 400)
  )
}

// What a scrollbar drag actually does: several viewport fetches in flight at
// once, all against the same `Arc<Mutex<IndexDb>>`. They serialise, so four
// multi-second pages are not "a slow page", they are a table that stays on its
// skeletons for the whole sum — the reported "stuck" window. This measures the
// burst as one number, which is the number the user feels.
{
  const offsets = [0.2, 0.4, 0.6, 0.8].map((fraction) =>
    Math.max(0, Math.round(broadHits * fraction))
  )
  const burst = await page.evaluate(
    async ([request, offsets]) => {
      const started = performance.now()
      await Promise.all(
        offsets.map((offset) =>
          window.__TAURI_INTERNALS__.invoke('search', { request: { ...request, offset } })
        )
      )
      return performance.now() - started
    },
    [pageRequest('loop', { sortBy: 'duration', sortDir: 'asc' }), offsets]
  )
  reportLatency(
    'ui - 4 concurrent drag pages',
    { min: burst, p50: burst, p95: burst, max: burst },
    // Four pages, each allowed the single-page budget. A serialised burst of the
    // unfixed shape is ~4x this by construction.
    budgetFor(60, 400) * 4
  )
}

// Correctness of the same path: a sorted broad page must be a prefix of the
// sorted hit set, in order, with no duplicates. A shape that silently drops or
// repeats rows at a deep offset would pass every timing check above.
{
  const order = pageRequest('loop', { sortBy: 'duration', sortDir: 'desc', limit: 200 })
  const at = (offset) =>
    invoke('search', { request: { ...order, offset } }).then((rows) =>
      rows.map((row) => row.path)
    )
  const first = await at(0)
  const second = await at(200)
  const page = [...first, ...second]
  check(new Set(page).size === page.length, 'sorted broad pages do not overlap')
  // The same rows, in the same order, as one 400-row page. Two 200-row pages
  // must concatenate to exactly what one 400-row page returns.
  const whole = await invoke('search', { request: { ...order, limit: 400 } })
  const wholePaths = whole.map((row) => row.path)
  check(
    page.length === wholePaths.length && page.every((path, i) => path === wholePaths[i]),
    'sorted broad pages concatenate to one page',
    `${page.length} / ${wholePaths.length}`
  )
}

// Every sort column the table can send must still be accepted by the index: a
// wire name that drifted (`durationS` instead of `duration`) fails the search
// outright, and the failure is sticky because the bad sort stays in every later
// request. One page per column at offset 0 — the wide-hit-set route is taken for
// any sort on a broad query, so this does not need a deep offset to exercise it.
for (const sortBy of sortedColumns) {
  let detail = ''
  let ok = true
  try {
    const rows = await invoke('search', {
      request: pageRequest('loop', { sortBy, limit: 50 })
    })
    detail = `${rows.length} rows`
  } catch (error) {
    ok = false
    detail = String(error).slice(0, 120)
  }
  check(ok, `sort column "${sortBy}" pages`, detail)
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

// ---------------------------------------------------------------------------
// The reported freeze, end to end: a user-chosen sort, a broad search, and a
// scrollbar drag into the middle of the list.
//
// The latency cases above measure `search` directly. This one goes through the
// table so it also covers what the window does with a slow page: the header
// click has to commit, the deep jump has to land on real rows, and the window
// has to keep answering IPC while it happens. A shape that blocks the command
// thread shows up here as a viewport stuck on skeletons past the deadline.
// ---------------------------------------------------------------------------
const sortedJumpTarget = async () => {
  const matches = await matching()
  return Math.max(0, Math.round(matches * 0.5) - 20)
}
let sortedScrollMs = null
let sortedScrollError = ''
let sortedJump = 0
let repainted = false
try {
  await page.locator('.head-cell[data-sort-key="durationS"]').click()
  await waitSettled()
  await addTerm('s')
  await waitSettled()
  await waitPainted()
  sortedJump = await sortedJumpTarget()
  const sortedScroll = await timed(async () => {
    await page.evaluate((target) => {
      const body = document.querySelector('.table-body')
      body.scrollTop = target * 28
      body.dispatchEvent(new Event('scroll'))
    }, sortedJump)
    await page.waitForFunction(
      (target) =>
        [...document.querySelectorAll('.table-body .row:not(.skeleton)')].some(
          (row) => Math.abs(Number(row.dataset.index) - target) < 40
        ),
      sortedJump,
  // The deadline is the point of the check: the reference library measures
  // ~5.9 s for this drag, and the unfixed shape grows with the offset, so a
  // deadline that lets the broken shape pass would prove nothing. The budget
  // below is where an index-served sort lands.
  { timeout: 20_000 }
    )
  })
  sortedScrollMs = sortedScroll.ms
  repainted = true
} catch (error) {
  // `check` below reports the failure; this only keeps the detail, since the
  // message from a 20 s wait is "Timeout 20000ms exceeded" and the reason is the
  // shape, not the deadline.
  sortedScrollError = String(error).slice(0, 120)
} finally {
  // Leave the table in the default order with no query, whatever happened: the
  // audition burst below reads the first rows and must not inherit a sorted
  // broad result set.
  await page.locator('.head-cell[data-sort-key="filename"]').click().catch(() => {})
  await page.locator('#search-input').evaluate((input) =>
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, composed: true }))
  ).catch(() => {})
  await waitSettled().catch(() => {})
}
check(repainted, 'sorted broad search repaints after a deep drag', sortedScrollError, sortedScrollMs)
if (sortedScrollMs !== null) {
  reportLatency(
    `ui - sort+drag @ ${sortedJump.toLocaleString()}`,
    { min: sortedScrollMs, p50: sortedScrollMs, p95: sortedScrollMs, max: sortedScrollMs },
    budgetFor(60, 400)
  )
}
// The window must still take input after the drag, not just paint: a scrollbar
// jump that leaves the command thread busy would paint and then ignore the next
// click.
const afterDrag = await timed(async () => {
  await page.locator('.head-cell[data-sort-key="filesize"]').click()
  await waitSettled()
})
check(
  (await page.locator('.head-cell[data-sort-key="filesize"] .sort-arrow').count()) === 1,
  'sort header still responds after a deep drag',
  '',
  afterDrag.ms
)
// Back to the default order for the audition burst, which reads the first rows.
await page.locator('.head-cell[data-sort-key="filename"]').click()
await waitSettled()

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
