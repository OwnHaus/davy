// Sends one checkout trace across two projects, as a storefront and the
// orders API it calls would: spans over OTLP/HTTP JSON, logs with the trace
// and span ids (one of a span that was never sent), and the error event of
// the failed insert. Then a wide trace of 505 spans, past the 500 the page
// shows. Times are a few minutes back from now, so every read of today
// finds them.
//
//   node send-trace.mjs <web DSN> <api DSN>
//
// Prints the checkout trace id and the wide trace id, on one line.

const [webDsn, apiDsn] = process.argv.slice(2)
if (!webDsn || !apiDsn) throw new Error('usage: node send-trace.mjs <web DSN> <api DSN>')

const TRACE = '4bf92f3577b34da6a3ce929d0e0e4736'
const WIDE = '5d0e4ab1c2f34e6f8a9b0c1d2e3f4a5b'
const T0 = BigInt(Date.now() - 3 * 60_000) * 1_000_000n
const at = (ms) => (T0 + BigInt(Math.round(ms * 1000)) * 1000n).toString()
const id = (n) => n.toString(16).padStart(16, '0').replace(/^0/, 'a')

const SERVER = 2, INTERNAL = 1, CLIENT = 3, PRODUCER = 4
const attrs = (o) => Object.entries(o).map(([key, v]) => ({ key, value: typeof v === 'number' ? { intValue: String(v) } : { stringValue: v } }))

function span(n, parent, name, kind, from, to, more = {}) {
  const { error, ...attributes } = more
  return {
    traceId: TRACE,
    spanId: id(n),
    ...(parent ? { parentSpanId: id(parent) } : {}),
    name,
    kind,
    startTimeUnixNano: at(from),
    endTimeUnixNano: at(to),
    attributes: attrs(attributes),
    status: error ? { code: 2, message: error } : { code: 1 },
  }
}

const SPANS = {
  web: [
    span(1, 0, 'POST /cart/checkout', SERVER, 0, 1840, { 'http.route': '/cart/checkout', 'http.response.status_code': 500, error: 'checkout failed' }),
    span(2, 1, 'render checkout', INTERNAL, 20, 60),
    span(3, 1, 'POST api/orders', CLIENT, 80, 1800, { 'http.request.method': 'POST', 'server.address': 'orders-api' }),
  ],
  api: [
    span(4, 3, 'POST /orders', SERVER, 110, 1790, { 'http.route': '/orders', 'http.response.status_code': 500 }),
    span(5, 4, 'auth.verify', INTERNAL, 120, 150),
    span(6, 4, 'SELECT carts', CLIENT, 160, 210, { 'db.system': 'postgresql', 'db.statement': 'SELECT * FROM carts WHERE id = $1' }),
    span(7, 4, 'BEGIN', CLIENT, 220, 230, { 'db.system': 'postgresql' }),
    span(8, 4, 'INSERT orders', CLIENT, 240, 1740, {
      'db.system': 'postgresql',
      'db.statement': 'INSERT INTO orders (cart_id, total) VALUES ($1, $2)',
      error: 'deadlock detected',
    }),
    span(9, 4, 'ROLLBACK', CLIENT, 1745, 1760, { 'db.system': 'postgresql' }),
    span(10, 4, 'publish order.failed', PRODUCER, 1765, 1785, { 'messaging.system': 'nats' }),
  ],
}
const INSERT = id(8)
/** A span id of the checkout that no span has: a log carries it. */
const UNSENT = 11

// Wide span i lasts i ms and ends 2 s into the trace, so the 500 that
// started first are the 500 longest and the slowest of the rest last 5 to 1 ms.
const wideId = (n) => 'b' + n.toString(16).padStart(15, '0')
const WIDE_SPANS = Array.from({ length: 505 }, (_, k) => {
  const n = k + 1
  return {
    traceId: WIDE,
    spanId: wideId(n),
    name: `step ${n}`,
    kind: INTERNAL,
    startTimeUnixNano: at(2000 - n),
    endTimeUnixNano: at(2000),
    attributes: [],
    status: { code: 1 },
  }
})

function parse(dsn) {
  const u = new URL(dsn)
  return { key: u.username, origin: `${u.protocol}//${u.host}`, project: u.pathname.replace(/\//g, '') }
}

async function send(dsn, path, body, headers = {}) {
  const { key, origin } = parse(dsn)
  const res = await fetch(`${origin}${path}`, {
    method: 'POST',
    headers: { authorization: `Bearer ${key}`, 'content-type': 'application/json', ...headers },
    body: JSON.stringify(body),
  })
  if (!res.ok) throw new Error(`${path} answered ${res.status}: ${await res.text()}`)
}

const resource = (service) => ({ attributes: attrs({ 'service.name': service, 'deployment.environment': 'test' }) })

async function spans(dsn, service, list) {
  await send(dsn, '/v1/traces', { resourceSpans: [{ resource: resource(service), scopeSpans: [{ scope: { name: 'e2e' }, spans: list }] }] })
}

async function logs(dsn, service, lines) {
  const logRecords = lines.map(([ms, severityNumber, severityText, body, span]) => ({
    timeUnixNano: at(ms),
    severityNumber,
    severityText,
    body: { stringValue: body },
    traceId: TRACE,
    spanId: id(span),
  }))
  await send(dsn, '/v1/logs', { resourceLogs: [{ resource: resource(service), scopeLogs: [{ scope: { name: 'e2e' }, logRecords }] }] })
}

async function event(dsn) {
  const { key, project } = parse(dsn)
  await send(
    dsn,
    `/api/${project}/store/`,
    {
      event_id: 'c0ffee00c0ffee00c0ffee00c0ffee00',
      timestamp: Number(BigInt(at(1741)) / 1_000_000n) / 1000,
      platform: 'node',
      level: 'error',
      environment: 'test',
      exception: { values: [{ type: 'DeadlockError', value: 'deadlock detected while inserting order' }] },
      contexts: { trace: { trace_id: TRACE, span_id: INSERT } },
    },
    { 'x-sentry-auth': `Sentry sentry_version=7, sentry_key=${key}` },
  )
}

await spans(webDsn, 'storefront', SPANS.web)
await spans(apiDsn, 'orders-api', SPANS.api)
await spans(apiDsn, 'orders-api', WIDE_SPANS)
await logs(apiDsn, 'orders-api', [
  [900, 13, 'WARN', 'lock wait on orders', 8],
  [1500, 9, 'INFO', 'order retry queued', UNSENT],
  [1742, 17, 'ERROR', 'order insert failed: deadlock detected', 8],
])
await logs(webDsn, 'storefront', [[1830, 17, 'ERROR', 'checkout failed with 500', 1]])
await event(apiDsn)
console.log(`${TRACE} ${WIDE}`)
