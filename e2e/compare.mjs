// Comparing cohorts end to end: send-cohorts.mjs sends events, sessions and
// spans of two releases of a shop and of a second project through the SDK
// routes, then compare_cohorts, davy compare and the compare page answer
// each dimension over one fixed window, and every number agrees: the CLI's
// --json is the tool's answer, its table rows are those numbers, the page
// reads the same answer and its cards show them.
//
//   node compare.mjs send <shop DSN> <billing DSN> <kiosk DSN>
//   node compare.mjs check <davy binary> <data dir> <url> <admin token>
//
// run.sh waits between the two until davy compare counts what was sent.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { Client } from '@modelcontextprotocol/sdk/client/index.js'
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js'
import { chromium } from '@playwright/test'
import { NEW, OLD, send } from './send-cohorts.mjs'

/** The comparisons checked: each dimension, and release with its two newest picked. */
const ASKED = [
  { dimension: 'release', project: 'shop', values: [OLD, NEW] },
  { dimension: 'release', project: 'shop' },
  { dimension: 'environment', project: 'shop', values: ['production', 'staging'] },
  { dimension: 'project', values: ['shop', 'billing'] },
  { dimension: 'service', project: 'shop', values: ['storefront', 'orders-api'] },
  { dimension: 'attributes.resource.cloud.region', project: 'shop', values: ['eu-central-1', 'us-east-1'] },
]

async function check(bin, data, url, token) {
  // A fixed window of whole hours, so the three read the same hours.
  const until = new Date(Math.ceil(Date.now() / 3_600_000) * 3_600_000)
  const window = { since: new Date(until - 7 * 86_400_000).toISOString(), until: until.toISOString() }
  const transport = new StreamableHTTPClientTransport(new URL('/mcp', url), { requestInit: { headers: { Authorization: `Bearer ${token}` } } })
  const client = new Client({ name: 'davy-e2e-compare', version: '1.0.0' })
  await client.connect(transport)
  const browser = await chromium.launch()
  try {
    const page = await browser.newPage()
    await logIn(page, bin, data, url)
    for (const asked of ASKED) {
      const result = await client.callTool({ name: 'compare_cohorts', arguments: { ...asked, ...window, distribution: true } })
      assert.ok(!result.isError, result.content[0].text)
      const tool = JSON.parse(result.content[0].text)
      assert.ok(tool.cohorts.some((c) => c.errors?.events || c.spans?.count), `${asked.dimension}: nothing counted`)
      const cli = (json) => davy(bin, data, ['compare', asked.dimension, ...(asked.values ?? []), ...(asked.project ? ['--project', asked.project] : []), '--since', window.since, '--until', window.until, '--distribution', ...(json ? ['--json'] : [])])
      assert.deepEqual(JSON.parse(cli(true)), tool, `${asked.dimension}: davy compare --json`)
      table(cli(false), tool)
      await onThePage(page, url, asked, window, tool)
    }
  } finally {
    await browser.close()
    await client.close()
  }
  console.log(`compare: verified compare_cohorts, davy compare and the page agree on every number of ${ASKED.length} comparisons: two releases, the two newest picked, environments, projects, services and a region`)
}

const davy = (bin, data, args) => execFileSync(bin, [...args, '--data', data], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] })

/** The numbers each row of the table is named after, in the order it prints them. */
const NUMBERS = {
  seen: ['from', 'to'],
  errors: ['events', 'errors', 'per_hour', 'per_1k_sessions', 'issues'],
  sessions: ['started', 'errored', 'crashed', 'abnormal', 'crash_free', 'errored_share'],
  users: ['users', 'errored_users', 'crashed_users', 'crash_free_users'],
  spans: ['count', 'errors', 'error_rate', 'p50_ms', 'p95_ms', 'p99_ms', 'max_ms'],
}

/** The summary line of the table, from the answer. */
function summary(tool) {
  let line = `${tool.project ?? 'projects'}, ${tool.since} to ${tool.until}, ${tool.hours} ${tool.hours === 1 ? 'hour' : 'hours'}`
  if (tool.users_days) line += `, users of ${tool.users_days.from} to ${tool.users_days.to}`
  if (tool.sample_rate) {
    const { low, high } = tool.sample_rate
    line += low === high ? `, spans kept at a rate of ${low}` : `, spans kept at a rate of ${low} to ${high}`
  }
  return line
}

/**
 * The table holds the answer: its summary line, a row for each number any
 * cohort has and no other, the numbers of the answer in each, `-` where a
 * cohort has none, and the title of each issue listed.
 */
function table(text, tool) {
  const [first, header, ...lines] = text.trimEnd().split('\n')
  assert.equal(first, summary(tool), "the table's summary line")
  assert.deepEqual(header.split('\t'), [tool.dimension, ...tool.cohorts.map((c) => c.value)])
  const edges = tool.edges_ms ?? []
  const most = Math.max(0, ...tool.cohorts.map((c) => c.errors?.top_issues.length ?? 0))
  const labels = [
    ...Object.entries(NUMBERS).flatMap(([block, numbers]) => {
      const named = numbers.map((n) => `${block}.${n}`)
      if (block !== 'errors') return named
      return [...named, ...Array.from({ length: most }, (_, i) => `errors.top_issues.${i + 1}`)]
    }),
    ...edges.slice(1).map((e, i) => `bins ${edges[i]}..${e} ms`),
  ].filter((label) => tool.cohorts.some((c) => cell(label, c, edges) !== '-'))
  const rows = lines.filter((line) => !line.startsWith('issue '))
  assert.deepEqual(
    rows.map((line) => line.split('\t')[0]),
    labels,
    "the table's rows",
  )
  for (const line of rows) {
    const [label, ...cells] = line.split('\t')
    assert.deepEqual(cells, tool.cohorts.map((c) => cell(label, c, edges)), `the table's row ${label}`)
  }
  const issues = new Map(tool.cohorts.flatMap((c) => c.errors?.top_issues ?? []).map((i) => [i.id, `issue ${i.id}: ${i.title}`]))
  assert.deepEqual(
    lines.filter((line) => line.startsWith('issue ')),
    [...issues.values()],
    "the table's issues",
  )
}

/** What the table prints in row `label` for cohort `c`. */
function cell(label, c, edges) {
  const bin = label.match(/^bins (\S+)\.\.(\S+) ms$/)
  if (bin) {
    const n = edges.findIndex((e, i) => String(e) === bin[1] && String(edges[i + 1]) === bin[2])
    assert.ok(n >= 0, label)
    return c.bins?.[n] === undefined ? '-' : String(c.bins[n])
  }
  const top = label.match(/^errors\.top_issues\.(\d+)$/)
  if (top) {
    const i = c.errors?.top_issues[Number(top[1]) - 1]
    if (!i) return '-'
    const only = i.only_here === true ? ', only here' : i.only_here === false ? '' : ', only here: -'
    return `${i.id} (${i.events} ${i.events === 1 ? 'event' : 'events'}${only})`
  }
  const [block, number] = label.split('.')
  const v = c[block]?.[number]
  return v === undefined || v === null ? '-' : String(v)
}

async function logIn(page, bin, data, url) {
  const link = davy(bin, data, ['user', 'add', 'numbers@example.com', '--public-url', url]).match(/http\S*\/ui\/welcome#\S+/)?.[0]
  assert.ok(link, 'davy user add prints a welcome link')
  await page.goto(link)
  await page.fill('#password', 'correct horse battery staple')
  await page.fill('#again', 'correct horse battery staple')
  await page.click('button[type=submit]')
  await page.waitForURL(`${url}/ui/issues`)
}

/** The page reads the tool's answer and its cards show each number of it. */
async function onThePage(page, url, asked, window, tool) {
  const q = new URLSearchParams({ dimension: asked.dimension, since: window.since, until: window.until })
  if (asked.project) q.set('project', asked.project)
  for (const v of asked.values ?? []) q.append('value', v)
  const [response] = await Promise.all([page.waitForResponse((r) => r.url().includes('/ui/api/compare?')), page.goto(`${url}/ui/compare?${q}`)])
  const { users_cut: usersCut, none_kept: noneKept, ...read } = await response.json()
  assert.deepEqual([usersCut, noneKept], [false, false])
  assert.deepEqual(read, tool, `${asked.dimension}: the page's read`)
  const cards = page.locator('section.cmp-card')
  await cards.nth(tool.cohorts.length - 1).waitFor()
  const shown = await cards.evaluateAll((all) =>
    all.map((card) => {
      const both = (el) => [el?.querySelector('.cmp-n')?.textContent ?? null, el?.querySelector('.cmp-d')?.textContent ?? null]
      return {
        heading: card.querySelector('h2')?.textContent,
        sub: card.querySelector('.cmp-sub')?.textContent,
        rows: Object.fromEntries([...card.querySelectorAll('dt')].map((dt) => [dt.textContent, both(dt.nextElementSibling)])),
        big: card.querySelector('.cmp-big') ? both(card.querySelector('.cmp-big')) : null,
        issues: [...card.querySelectorAll('.cmp-issues li')].map((li) => [li.querySelector('a')?.getAttribute('href'), li.querySelector('.cmp-meta')?.textContent]),
        latency: [...card.querySelectorAll('.cmp-block h3')].find((h) => h.textContent.startsWith('Latency'))?.textContent ?? null,
      }
    }),
  )
  // The gate names the baseline when there is one, else the first card is it.
  const baseline = tool.cohorts.find((c) => c.value === tool.gate?.baseline) ?? tool.cohorts[0]
  const full = !asked.dimension.startsWith('attributes.') && asked.dimension !== 'service'
  assert.deepEqual(shown, tool.cohorts.map((c) => card(c, full, c === baseline ? undefined : baseline)), `${asked.dimension}: the cards`)
}

const count = (n) => n.toLocaleString('en-US')
const decimal = (n) => n.toLocaleString('en-US', { maximumFractionDigits: 2 })
const percent = (n) => `${decimal(n)}%`
/** `Dec 14 09:00` of an RFC 3339 hour. */
const hour = (iso) => `${new Date(iso).toLocaleString('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' })} ${iso.slice(11, 16)}`

/** A duration as the page writes it. */
function took(ms) {
  const small = Number(ms.toFixed(ms < 1 ? 2 : 1))
  if (small < 10) return `${small} ms`
  if (Math.round(ms) < 1000) return `${Math.round(ms)} ms`
  const s = Number((ms / 1000).toFixed(ms < 10_000 ? 2 : 1))
  return s < 60 ? `${s} s` : `${Math.floor(Math.round(ms / 1000) / 60)}m ${Math.round(ms / 1000) % 60}s`
}

/** `+20`, `−0.5`, as the page signs a change. */
function signed(n, digits) {
  const fixed = Math.abs(n).toFixed(digits)
  return `${n > 0 ? '+' : '−'}${fixed.includes('.') ? fixed.replace(/\.?0+$/, '') : fixed}`
}

/** The change of `now` against the baseline's `then` in percent, '' on the baseline itself. */
function relative(now, then, base) {
  if (!base || now === undefined || then === undefined) return ''
  if (then === 0) return now === 0 ? `same as ${base.value}` : `none in ${base.value}`
  const change = ((now - then) / then) * 100
  const digits = Math.abs(change) < 10 ? 1 : 0
  return Number(Math.abs(change).toFixed(digits)) === 0 ? `same as ${base.value}` : `${signed(change, digits)}% vs ${base.value}`
}

/** The change of a percentage in points, '' on the baseline itself. */
function points(now, then, base) {
  if (!base || now === undefined || then === undefined) return ''
  const change = now - then
  return Number(Math.abs(change).toFixed(2)) === 0 ? `same as ${base.value}` : `${signed(change, 2)} pt vs ${base.value}`
}

/** Events per 1,000 sessions, unrounded, as the page compares them. */
const per1k = (c) => (c?.errors?.per_1k_sessions === undefined || !c.sessions?.started ? undefined : c.errors.events / c.sessions.started)

/** What a card shows of cohort `c`, and its change against `base`, from the numbers of the answer. */
function card(c, full, base) {
  const rows = {}
  let big = null
  let issues = []
  const seen = c.seen ? `Seen ${hour(c.seen.from)} to ${hour(c.seen.to)} UTC` : full ? 'Not seen in errors or sessions' : ''
  if (full) {
    const e = c.errors
    Object.assign(rows, {
      Events: [e ? count(e.events) : 'none', ''],
      Errors: [e ? count(e.errors) : 'none', ''],
      'Per hour': [e ? decimal(e.per_hour) : 'none', relative(e?.events, base?.errors?.events, base)],
      'Per 1,000 sessions': [e?.per_1k_sessions === undefined ? 'no sessions' : decimal(e.per_1k_sessions), relative(per1k(c), per1k(base), base)],
      Issues: [e ? count(e.issues) : 'none', ''],
    })
    issues = (e?.top_issues ?? []).slice(0, 3).map((i) => [`/ui/issues/${i.id}`, `${count(i.events)} ${i.events === 1 ? 'event' : 'events'}${i.only_here ? ', only here' : ''}`])
    const s = c.sessions
    const u = c.users
    big = [s?.crash_free === undefined ? 'No sessions' : percent(s.crash_free), points(s?.crash_free, base?.sessions?.crash_free, base)]
    Object.assign(rows, {
      Errored: [s?.errored_share === undefined ? 'none' : percent(s.errored_share), points(s?.errored_share, base?.sessions?.errored_share, base)],
      Started: [s ? count(s.started) : 'none', ''],
      Users: [u ? count(u.users) : 'none sent', ''],
      'Errored users': [u ? count(u.errored_users) : 'none sent', ''],
      'Crashed users': [u ? count(u.crashed_users) : 'none sent', ''],
      'Crash-free users': [u ? percent(u.crash_free_users) : 'none sent', points(u?.crash_free_users, base?.users?.crash_free_users, base)],
    })
  }
  const s = c.spans
  const b = base?.spans
  let latency = 'Latency no entry spans'
  if (s && s.count > 0) {
    latency = `Latency ${count(s.count)} ${s.count === 1 ? 'entry span' : 'entry spans'}`
    Object.assign(rows, {
      p50: [s.p50_ms === undefined ? 'none' : took(s.p50_ms), relative(s.p50_ms, b?.p50_ms, base)],
      p95: [s.p95_ms === undefined ? 'fewer than 20 spans' : took(s.p95_ms), relative(s.p95_ms, b?.p95_ms, base)],
      p99: [s.p99_ms === undefined ? 'fewer than 100 spans' : took(s.p99_ms), relative(s.p99_ms, b?.p99_ms, base)],
      'Error rate': [percent(s.error_rate * 100), points(s.error_rate * 100, b && b.error_rate * 100, base)],
    })
  }
  return { heading: c.value, sub: `${base ? '' : 'Baseline. '}${seen}`, rows, big, issues, latency }
}

const [phase, ...args] = process.argv.slice(2)
if (phase === 'send') {
  await send(args[0], args[1], args[2])
  console.log('compare: sent 2 releases of shop, billing@2.0.0 and an issue of kiosk through the SDK routes')
} else if (phase === 'check') {
  await check(...args)
} else {
  throw new Error('usage: node compare.mjs send <shop DSN> <billing DSN> <kiosk DSN> | check <bin> <data> <url> <token>')
}
