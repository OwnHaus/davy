// Captures what real clients send for spans into e2e/fixtures/<name>/, as
// capture-logs.mjs does for logs. One fixture per run, because a Sentry SDK
// is set up once per process:
//
//   node capture-traces.mjs sentry-node-10-traces   transaction items
//   node capture-traces.mjs sentry-browser-10-span  a single span item
//   node capture-traces.mjs sentry-node-10-stream   v2 span containers
//   node capture-traces.mjs otlp-traces-proto       OTLP/HTTP protobuf
//   node capture-traces.mjs otlp-traces-json        OTLP/HTTP JSON
//
// The two OTLP runs use fixed ids and times, so both encodings carry the
// same spans and a test can compare them.
import http from 'node:http'
import fs from 'node:fs'
import zlib from 'node:zlib'
import os from 'node:os'

const name = process.argv[2]
const out = new URL(`./fixtures/${name}/`, import.meta.url)
fs.rmSync(out, { recursive: true, force: true })
fs.mkdirSync(out, { recursive: true })
let n = 0
let page = ''
const server = http.createServer((req, res) => {
  if (req.method === 'GET') {
    res.writeHead(200, { 'content-type': req.url === '/' ? 'text/html' : 'text/javascript' })
    res.end(req.url === '/' ? '<!doctype html><script src="/page.js"></script>' : page)
    return
  }
  const chunks = []
  req.on('data', (c) => chunks.push(c))
  req.on('end', () => {
    let body = Buffer.concat(chunks)
    if (req.headers['content-encoding'] === 'gzip') body = zlib.gunzipSync(body)
    if (body.includes(os.homedir()) || body.includes(os.hostname()) || body.includes(os.userInfo().username)) {
      console.error('captured body contains a local path, host or user name', body.toString().slice(0, 3000))
      process.exit(1)
    }
    n += 1
    const headers = { ...req.headers, authorization: req.headers.authorization ? 'Bearer <token>' : undefined }
    delete headers['content-encoding']
    fs.writeFileSync(new URL(`${n}.meta.json`, out), JSON.stringify({ method: req.method, url: req.url, headers }, null, 2))
    fs.writeFileSync(new URL(`${n}.body`, out), body)
    const otlp = req.url === '/v1/traces'
    res.writeHead(200, { 'content-type': otlp ? req.headers['content-type'] : 'application/json' })
    res.end(otlp ? (req.headers['content-type'] === 'application/json' ? '{}' : '') : '{"id":"0"}')
  })
})

// A request that reads a cart, calls a payment provider that fails, and
// answers 502: a root, a database call, an HTTP call with an error status.
async function checkout(Sentry) {
  Sentry.setUser({ id: 'u-17' })
  Sentry.setTag('region', 'eu-1')
  await Sentry.startSpan({ name: 'POST /checkout', op: 'http.server', attributes: { 'http.request.method': 'POST' } }, async (root) => {
    await Sentry.startSpan({ name: 'SELECT * FROM carts WHERE id = ?', op: 'db.query', attributes: { 'db.system.name': 'postgresql', 'db.rows': 3 } }, async () => {})
    await Sentry.startSpan({ name: 'POST https://pay.example/charge', op: 'http.client', attributes: { 'http.response.status_code': 503, retry: true, tags: ['pay', 'eu'] } }, async (span) => {
      span.setStatus({ code: 2, message: 'internal_error' })
    })
    Sentry.setMeasurement('cart.items', 3, 'none')
    root.setAttribute('http.response.status_code', 502)
    root.setStatus({ code: 2, message: 'internal_error' })
  })
}

async function sentry(port, options) {
  const Sentry = await import('sentry-node-10')
  Sentry.init({ dsn: `http://tok123@127.0.0.1:${port}/1`, release: 'shop@2.4.0', environment: 'test', tracesSampleRate: 1, serverName: 'dev-host', ...options })
  return Sentry
}

async function sentryTraces(port) {
  const Sentry = await sentry(port, {})
  await checkout(Sentry)
  await Sentry.flush(5000)
}

// The browser SDK sends a standalone span, such as an INP or CLS span, as
// one span item. The Node SDK sends it as a transaction instead.
async function sentrySpan(port) {
  const esbuild = await import('esbuild')
  const { chromium } = await import('@playwright/test')
  const source = `
    import * as Sentry from 'sentry-browser-10'
    Sentry.init({ dsn: 'http://tok123@127.0.0.1:${port}/1', release: 'shop@2.4.0', environment: 'test', tracesSampleRate: 1, defaultIntegrations: false })
    const span = Sentry.startInactiveSpan({ name: 'button.buy', op: 'ui.interaction.click', attributes: { 'ui.component_name': 'BuyButton' }, experimental: { standalone: true } })
    span.end()
    window.flushed = Sentry.flush(5000)
  `
  const built = await esbuild.build({ stdin: { contents: source, resolveDir: new URL('.', import.meta.url).pathname }, bundle: true, write: false, format: 'iife' })
  page = built.outputFiles[0].text
  const browser = await chromium.launch()
  const tab = await browser.newPage()
  await tab.goto(`http://127.0.0.1:${port}/`)
  await tab.evaluate(() => window.flushed)
  await browser.close()
}

async function sentryStream(port) {
  const Sentry = await sentry(port, { traceLifecycle: 'stream' })
  await checkout(Sentry)
  await Sentry.flush(5000)
}

const traceId = '5b8efff798038103d269b633813fc60c'
const ids = ['eee19b7ec3c1b174', '1c8d2e4f6a8b0c2d', '2d9e3f5a7b9c1d3e']
const t0 = 1_795_165_575_000

async function otlp(port, json) {
  const { TracerProvider, SimpleSpanProcessor } = await import('@opentelemetry/sdk-trace')
  const { resourceFromAttributes } = await import('@opentelemetry/resources')
  const api = await import('@opentelemetry/api')
  const { OTLPTraceExporter } = await import(json ? '@opentelemetry/exporter-trace-otlp-http' : '@opentelemetry/exporter-trace-otlp-proto')
  const exporter = new OTLPTraceExporter({ url: `http://127.0.0.1:${port}/v1/traces`, headers: { Authorization: 'Bearer tok123' } })
  let next = 0
  const provider = new TracerProvider({
    resource: resourceFromAttributes({ 'service.name': 'checkout', 'service.version': '2.4.0', 'deployment.environment.name': 'test', 'host.name': 'web-1' }),
    idGenerator: { generateTraceId: () => traceId, generateSpanId: () => ids[next++] },
    spanProcessors: [new SimpleSpanProcessor({ exporter })],
  })
  const tracer = provider.getTracer('checkout.http', '1.0.0')
  const root = tracer.startSpan('POST /checkout', { kind: api.SpanKind.SERVER, startTime: t0, attributes: { 'http.request.method': 'POST', 'http.response.status_code': 502 } })
  const ctx = api.trace.setSpan(api.ROOT_CONTEXT, root)
  const db = tracer.startSpan('SELECT carts', { kind: api.SpanKind.CLIENT, startTime: t0 + 2, attributes: { 'db.system.name': 'postgresql', 'db.rows': 3, ratio: 0.5 } }, ctx)
  db.end(t0 + 14)
  const pay = tracer.startSpan('POST', { kind: api.SpanKind.CLIENT, startTime: t0 + 15, links: [{ context: { traceId: '0af7651916cd43dd8448eb211c80319c', spanId: 'b7ad6b7169203331', traceFlags: 1 }, attributes: { 'link.reason': 'retry of' } }], attributes: { 'url.full': 'https://pay.example/charge', retry: true, tags: ['pay', 'eu'] } }, ctx)
  pay.addEvent('exception', { 'exception.type': 'TimeoutError', 'exception.message': 'pay.example timed out' }, t0 + 40)
  pay.setStatus({ code: api.SpanStatusCode.ERROR, message: 'timed out' })
  pay.end(t0 + 45)
  root.setStatus({ code: api.SpanStatusCode.ERROR })
  root.end(t0 + 50)
  await provider.forceFlush()
  await provider.shutdown()
}

server.listen(0, async () => {
  const port = server.address().port
  if (name === 'sentry-node-10-traces') await sentryTraces(port)
  else if (name === 'sentry-browser-10-span') await sentrySpan(port)
  else if (name === 'sentry-node-10-stream') await sentryStream(port)
  else if (name === 'otlp-traces-proto') await otlp(port, false)
  else if (name === 'otlp-traces-json') await otlp(port, true)
  else throw new Error(`unknown fixture ${name}`)
  server.close()
  console.log(name, 'captured', n)
})
