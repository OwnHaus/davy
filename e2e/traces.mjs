// Traces end to end, on the release binary. `before` makes the project
// app, and an app with the Sentry Node SDK serves a request that reads an
// order from the database, which fails, with a log line inside: a root
// span, a database span with an error status and the error event in it. A
// second trace, sent over OTLP, ended two days ago. It checks get_trace
// (the tree, the error and the log), search_spans by status, slowest
// first, span_stats by name, issue_context's trace, davy trace and the trace
// page, then saves what get_trace answered of the old trace. run.sh then
// restarts the server with --hot-days 1, and `after` waits until the old
// day is cold and checks the same trace and search from the cold file.
//
//   node traces.mjs before|after <davy> <data> <url> <token> <saved>
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { Client } from '@modelcontextprotocol/sdk/client/index.js'
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js'

const [phase, bin, data, url, token, saved] = process.argv.slice(2)
const davy = (...args) => execFileSync(bin, [...args, '--data', data], { encoding: 'utf8' })
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
const DAY = 86_400_000
const RATE = '86400:replay;profile;profile_chunk;trace_metric:organization'

const OLD = '0e1d2c3b4a5968778695a4b3c2d1e0f1'
const OLD_ROOT = 'a1b2c3d4e5f60718'
const OLD_DB = 'b2c3d4e5f6071829'
const DB = 'SELECT * FROM orders WHERE id = ?'

async function mcp() {
  const transport = new StreamableHTTPClientTransport(new URL('/mcp', url), {
    requestInit: { headers: { Authorization: `Bearer ${token}` } },
  })
  const client = new Client({ name: 'davy-e2e-traces', version: '1.0.0' })
  await client.connect(transport)
  return client
}

async function call(client, name, args) {
  const r = await client.callTool({ name, arguments: args })
  assert.notEqual(r.isError, true, `${name}: ${r.content[0].text}`)
  return JSON.parse(r.content[0].text)
}

// Waits up to 20 s for `ready`, which returns the value once it holds.
async function until(what, ready) {
  const deadline = Date.now() + 20_000
  for (;;) {
    const got = ready()
    if (got) return got
    assert.ok(Date.now() < deadline, `${what} within 20 s`)
    await sleep(200)
  }
}

// The request: GET /orders/:id reads the order, the read fails, the app
// logs it and reports the error from inside the database span.
async function app(dsn) {
  const Sentry = await import('sentry-node-10')
  Sentry.init({ dsn, release: 'shop@3.1.0', environment: 'e2e', tracesSampleRate: 1, enableLogs: true, defaultIntegrations: false })
  let trace = ''
  await Sentry.startSpan({ name: 'GET /orders/:id', op: 'http.server', attributes: { 'http.route': '/orders/:id' } }, async (root) => {
    trace = root.spanContext().traceId
    await Sentry.startSpan({ name: DB, op: 'db.query', attributes: { 'db.system.name': 'postgresql' } }, async (span) => {
      await sleep(20)
      Sentry.logger.error('order 17 could not be read', { order: 17 })
      Sentry.captureException(new Error('order 17 has no customer'))
      span.setStatus({ code: 2, message: 'internal_error' })
    })
    root.setStatus({ code: 2, message: 'internal_error' })
  })
  assert.ok(await Sentry.flush(5000), 'the SDK did not flush within 5 s')
  return trace
}

// The old trace: a report request two days back whose query took 120 ms
// and failed, while the request itself answered.
async function old(dsn) {
  const end = BigInt(Date.now() - 2 * DAY) * 1_000_000n
  const ns = (ms) => (end - BigInt(ms) * 1_000_000n).toString()
  const span = (spanId, parent, name, kind, from, to, error) => ({
    traceId: OLD,
    spanId,
    ...(parent ? { parentSpanId: parent } : {}),
    name,
    kind,
    startTimeUnixNano: ns(from),
    endTimeUnixNano: ns(to),
    attributes: [{ key: 'db.system', value: { stringValue: 'postgresql' } }],
    status: error ? { code: 2, message: error } : { code: 1 },
  })
  const body = {
    resourceSpans: [
      {
        resource: { attributes: [{ key: 'service.name', value: { stringValue: 'reports' } }] },
        scopeSpans: [{ scope: { name: 'e2e' }, spans: [span(OLD_ROOT, '', 'GET /reports', 2, 200, 0), span(OLD_DB, OLD_ROOT, 'SELECT reports', 3, 180, 60, 'statement timeout')] }],
      },
    ],
  }
  const r = await fetch(new URL('/v1/traces', url), {
    method: 'POST',
    headers: { authorization: `Bearer ${new URL(dsn).username}`, 'content-type': 'application/json' },
    body: JSON.stringify(body),
  })
  assert.equal(r.status, 200, await r.text())
  return new Date(Number(end / 1_000_000n)).toISOString()
}

// An envelope of a transaction answers the rate limit that no longer names
// transactions or spans, so SDKs send them.
async function rateLimit(dsn) {
  const { username, pathname } = new URL(dsn)
  const now = Date.now() / 1000
  const ctx = { trace_id: '7'.repeat(32), span_id: '7'.repeat(16), op: 'http.server' }
  const item = JSON.stringify({ type: 'transaction', transaction: 'GET /health', start_timestamp: now - 0.01, timestamp: now, contexts: { trace: ctx } })
  const body = `{}\n{"type":"transaction","length":${Buffer.byteLength(item)}}\n${item}\n`
  const r = await fetch(new URL(`/api${pathname}/envelope/`, url), {
    method: 'POST',
    headers: { 'x-sentry-auth': `Sentry sentry_version=7, sentry_key=${username}`, 'content-type': 'application/x-sentry-envelope' },
    body,
  })
  assert.equal(r.status, 200, await r.text())
  assert.equal(r.headers.get('x-sentry-rate-limits'), RATE)
}

const json = (...args) => JSON.parse(davy(...args, '--json'))

async function before() {
  const dsn = execFileSync(bin, ['project', 'create', 'app', '--data', data, '--public-url', url], { encoding: 'utf8' }).trim()
  await rateLimit(dsn)
  const trace = await app(dsn)
  const oldAt = await old(dsn)
  const t = await until('the trace, its error and its log were not stored', () => {
    const got = json('trace', trace)
    return got.total === 2 && got.errors.length === 1 && got.logs.length === 1 && got;
  })
  await until('the old trace was not stored', () => json('trace', OLD, '--at', oldAt).total === 2)

  const client = await mcp()
  const got = await call(client, 'get_trace', { trace_id: trace })
  assert.deepEqual(got.spans, t.spans, 'get_trace and davy trace give the same tree')
  assert.deepEqual(got.spans.map((s) => [s.name, s.depth, s.status]), [['GET /orders/:id', 0, 'error'], [DB, 1, 'error']])
  const [root, db] = got.spans
  assert.equal(db.parent, root.id)
  assert.equal(got.errors[0].title, 'Error: order 17 has no customer')
  assert.equal(got.errors[0].span, db.id, 'the error names the span it happened in')
  assert.equal(got.logs[0].message, 'order 17 could not be read')

  const failed = await call(client, 'search_spans', { project: 'app', status: 'error', since: '3d', order: 'slowest' })
  assert.deepEqual(failed.spans.map((s) => s.name), ['SELECT reports', 'GET /orders/:id', DB], 'slowest first')
  assert.ok(failed.spans.every((s) => s.status === 'error'))

  const stats = await call(client, 'span_stats', { by: 'name', project: 'app', segment: false, since: '3d', sort: 'count' })
  const group = stats.groups.find((g) => g.value === DB)
  assert.ok(group, JSON.stringify(stats))
  assert.equal(group.count, 1, JSON.stringify(group))

  const issue = json('issues', '--project', 'app')[0].id
  const context = await call(client, 'issue_context', { issue_id: issue })
  assert.equal(context.trace.spans, 2, JSON.stringify(context.trace))
  assert.deepEqual(context.trace.path, ['GET /orders/:id', DB])

  const page = await fetch(new URL(`/ui/traces/${trace}`, url))
  assert.equal(page.status, 200)
  assert.match(page.headers.get('content-type'), /^text\/html/)
  assert.match(await page.text(), /<div id="root"><\/div>/)

  const hot = await call(client, 'get_trace', { trace_id: OLD, at: oldAt })
  const search = await call(client, 'search_spans', { project: 'app', name: 'SELECT reports', since: '3d' })
  await client.close()
  assert.equal(hot.cold, undefined, 'the old day is hot yet')
  assert.deepEqual(hot.spans.map((s) => s.id), [OLD_ROOT, OLD_DB])
  assert.equal(search.spans.length, 1)
  writeFileSync(saved, JSON.stringify({ oldAt, hot, search: search.spans }))
  console.log(`traces: a Sentry SDK trace of 2 spans, its error in the database span and its log, read by get_trace, search_spans, span_stats, issue_context, davy trace and the page; the rate limit names no transactions or spans`)
}

async function after() {
  const { oldAt, hot, search } = JSON.parse(readFileSync(saved, 'utf8'))
  const day = oldAt.slice(0, 10)
  const traces = join(data, 'traces')
  await until(`${day} did not turn cold`, () => !existsSync(join(traces, day)) && existsSync(join(traces, 'cold', day, '1')))
  const client = await mcp()
  const cold = await call(client, 'get_trace', { trace_id: OLD, at: oldAt })
  const found = await call(client, 'search_spans', { project: 'app', name: 'SELECT reports', since: '3d' })
  await client.close()
  assert.deepEqual(cold.spans, hot.spans, 'the cold trace is the hot one')
  assert.ok(cold.cold, 'get_trace says it read a cold day')
  assert.deepEqual(found.spans, search)
  assert.ok(found.cold, 'search_spans says it read a cold day')
  assert.deepEqual(json('trace', OLD, '--at', oldAt).spans, hot.spans)
  console.log(`traces: ${day} turned cold with --hot-days 1, and get_trace, search_spans and davy trace read the same spans from the cold file`)
}

await { before, after }[phase]()
