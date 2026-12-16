// Sends what the compare page compares: two releases of a shop with error
// events, sessions and entry spans of two services in two regions and two
// environments, and a second project with a little of each. Release 1.4.2's
// sessions started two days ago, so 1.5.0 is the newer release; everything
// else is a few minutes old, each event a second after the one sent before
// it, so 1.5.0's last event is newer too. Durations come from a fixed
// sequence, so every run draws the same cards. A third project, kiosk, has
// one issue in one release and in the empty release, the newer, for the
// issue page's link. compare.mjs imports `send`.
//
//   node send-cohorts.mjs <shop DSN> <billing DSN> <kiosk DSN>

import { pathToFileURL } from 'node:url'

const NOW = Date.now()
const MIN = 60_000
const HOUR = 60 * MIN

function parse(dsn) {
  const u = new URL(dsn)
  return { key: u.username, origin: `${u.protocol}//${u.host}`, project: u.pathname.replace(/\//g, '') }
}

async function post(dsn, path, body, headers) {
  const { origin } = parse(dsn)
  const res = await fetch(`${origin}${path}`, { method: 'POST', headers, body })
  if (!res.ok) throw new Error(`${path} answered ${res.status}: ${await res.text()}`)
}

const sentry = (dsn) => ({ 'x-sentry-auth': `Sentry sentry_version=7, sentry_key=${parse(dsn).key}` })

let serial = 0
/** When the next event happened: ten minutes ago, a second later each. */
let at = NOW - 10 * MIN
const hex = (n, width) => n.toString(16).padStart(width, '0')

/** `count` error events of one exception in one release and environment. */
async function events(dsn, count, release, environment, type, value) {
  const { project } = parse(dsn)
  for (let i = 0; i < count; i++) {
    serial += 1
    at += 1000
    const body = {
      event_id: hex(serial, 32),
      timestamp: at / 1000,
      platform: 'javascript',
      level: 'error',
      release,
      environment,
      exception: { values: [{ type, value }] },
    }
    await post(dsn, `/api/${project}/store/`, JSON.stringify(body), { 'content-type': 'application/json', ...sentry(dsn) })
  }
}

/**
 * Sessions of one release and environment as a browser SDK ends them, one
 * per user and envelope. `crashed` and `errored` of them did so; the rest
 * exited.
 */
async function sessions(dsn, release, environment, { total, crashed, errored, ago }) {
  const { project } = parse(dsn)
  for (let i = 0; i < total; i++) {
    serial += 1
    const status = i < crashed ? 'crashed' : 'exited'
    const errors = i < crashed + errored ? 1 : 0
    const sid = `${hex(serial, 8)}-0000-4000-8000-${hex(serial, 12)}`
    const payload = { sid, did: `user-${i % 12}`, started: new Date(NOW - ago - i * 1000).toISOString(), status, errors, attrs: { release, environment } }
    const body = [JSON.stringify({ sent_at: new Date(NOW).toISOString() }), JSON.stringify({ type: 'session' }), JSON.stringify(payload)].join('\n') + '\n'
    await post(dsn, `/api/${project}/envelope/`, body, { 'content-type': 'application/x-sentry-envelope', ...sentry(dsn) })
  }
}

const attrs = (o) => Object.entries(o).map(([key, v]) => ({ key, value: typeof v === 'number' ? { intValue: String(v) } : { stringValue: v } }))

/** A fixed spread of durations around `median` ms, with a long tail. */
function durations(count, median) {
  let x = 7
  return Array.from({ length: count }, () => {
    x = (x * 48271) % 2147483647
    const u = x / 2147483647
    return Math.round(median * Math.exp(1.2 * (u - 0.5) + (u > 0.94 ? 1.6 : 0)))
  })
}

/**
 * Entry spans of one service, release, environment and region over OTLP,
 * each the only span of its trace. The first `failed` of them failed.
 */
async function spans(dsn, service, release, environment, region, { count, median, failed }) {
  const list = durations(count, median).map((ms, i) => {
    serial += 1
    const end = BigInt(NOW - 4 * MIN - i * 200) * 1_000_000n
    return {
      traceId: hex(serial, 32),
      spanId: hex(serial, 16),
      name: 'GET /cart',
      kind: 2,
      startTimeUnixNano: (end - BigInt(ms) * 1_000_000n).toString(),
      endTimeUnixNano: end.toString(),
      attributes: attrs({ 'http.route': '/cart' }),
      status: i < failed ? { code: 2, message: 'failed' } : { code: 1 },
    }
  })
  const resource = {
    attributes: attrs({ 'service.name': service, 'service.version': release, 'deployment.environment.name': environment, 'cloud.region': region }),
  }
  const body = { resourceSpans: [{ resource, scopeSpans: [{ scope: { name: 'e2e' }, spans: list }] }] }
  await post(dsn, '/v1/traces', JSON.stringify(body), { authorization: `Bearer ${parse(dsn).key}`, 'content-type': 'application/json' })
}

export const OLD = 'shop@1.4.2'
export const NEW = 'shop@1.5.0'

/** Sends every cohort, of shop to `shopDsn`, of billing to `billingDsn` and of kiosk to `kioskDsn`. */
export async function send(shopDsn, billingDsn, kioskDsn) {
  await events(shopDsn, 6, OLD, 'production', 'TypeError', 'cart is undefined')
  await events(shopDsn, 2, OLD, 'staging', 'TypeError', 'cart is undefined')
  await events(shopDsn, 4, NEW, 'production', 'TypeError', 'cart is undefined')
  await events(shopDsn, 5, NEW, 'production', 'RangeError', 'total out of range')
  await sessions(shopDsn, OLD, 'production', { total: 24, crashed: 1, errored: 2, ago: 2 * 24 * HOUR })
  await sessions(shopDsn, OLD, 'staging', { total: 6, crashed: 0, errored: 1, ago: 2 * 24 * HOUR })
  await sessions(shopDsn, NEW, 'production', { total: 20, crashed: 3, errored: 2, ago: 10 * MIN })
  await spans(shopDsn, 'storefront', OLD, 'production', 'eu-central-1', { count: 120, median: 80, failed: 2 })
  await spans(shopDsn, 'storefront', NEW, 'production', 'eu-central-1', { count: 40, median: 120, failed: 3 })
  await spans(shopDsn, 'orders-api', OLD, 'production', 'us-east-1', { count: 30, median: 40, failed: 0 })
  await spans(shopDsn, 'orders-api', NEW, 'staging', 'us-east-1', { count: 30, median: 45, failed: 1 })
  await events(billingDsn, 3, 'billing@2.0.0', 'production', 'Error', 'invoice not found')
  await sessions(billingDsn, 'billing@2.0.0', 'production', { total: 10, crashed: 0, errored: 1, ago: 20 * MIN })
  await spans(billingDsn, 'billing-api', 'billing@2.0.0', 'production', 'eu-central-1', { count: 25, median: 200, failed: 0 })
  await events(kioskDsn, 2, 'kiosk@1.0.0', 'production', 'Error', 'screen went dark')
  await events(kioskDsn, 1, '', 'production', 'Error', 'screen went dark')
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [shopDsn, billingDsn, kioskDsn] = process.argv.slice(2)
  if (!shopDsn || !billingDsn || !kioskDsn) throw new Error('usage: node send-cohorts.mjs <shop DSN> <billing DSN> <kiosk DSN>')
  await send(shopDsn, billingDsn, kioskDsn)
  console.log('send-cohorts: sent 2 releases of shop, billing@2.0.0 and an issue of kiosk, with events, sessions and entry spans')
}
