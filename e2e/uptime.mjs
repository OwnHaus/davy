// Uptime checks of every kind against local servers only: an HTTP POST
// with a bearer token and a body, a TCP port, a TCP port with TLS and a
// DNS record from a local resolver. Each goes down and back, and the
// webhook receiver gets each notice. At the same time two maintenance
// windows hold alerts: one holds a site that goes down and up inside it,
// so nothing is sent, and one, announced on a status page, holds a site
// still down when the window ends, whose one down alert names the window
// while the page reads the maintenance completed.
//
// Certificate expiry has no test here. Davy verifies a certificate with
// the platform's verifier and roots only, and no flag or variable adds a
// root, so a certificate it reads the dates of must chain to a root of
// this machine. The unit tests of src/monitor/cert_warn_tests.rs run the
// check, the store and the outbox of `monitor.expiring` with a test root.
import { execFile, execFileSync, spawn } from 'node:child_process'
import { createServer } from 'node:http'
import { createServer as createTcpServer } from 'node:net'
import { createServer as createTlsServer } from 'node:tls'
import { createSocket } from 'node:dgram'
import { once } from 'node:events'
import { mkdirSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import assert from 'node:assert/strict'
import { promisify } from 'node:util'
import { selfSigned } from './cert.mjs'
import { stopOnSignal } from './stop.mjs'

const [bin, scratch] = process.argv.slice(2)
const data = path.join(scratch, 'data')
mkdirSync(scratch, { recursive: true })

async function listen(server, port = 0) {
  server.listen(port, '127.0.0.1')
  await once(server, 'listening')
  return server.address().port
}

// The site: POST /orders answers 201 while `orders` is up, and GET /web
// and /api 200 while up; each 503 while down. Every request is kept.
const up = { orders: true, web: false, api: false }
const requests = []
const site = createServer((req, res) => {
  let body = ''
  req.on('data', chunk => { body += chunk })
  req.on('end', () => {
    requests.push({ method: req.method, path: req.url, headers: req.headers, body })
    const name = req.url.slice(1)
    if (!(name in up)) return res.writeHead(404).end()
    res.writeHead(up[name] ? (req.method === 'POST' ? 201 : 200) : 503).end()
  })
})
const sitePort = await listen(site)
const siteUrl = `http://127.0.0.1:${sitePort}`

// The webhook receiver keeps each notice it gets.
const notices = []
const receiver = createServer((req, res) => {
  let body = ''
  req.on('data', chunk => { body += chunk })
  req.on('end', () => {
    notices.push(JSON.parse(body))
    res.writeHead(204).end()
  })
})
const hookPort = await listen(receiver)

// A TCP port that takes connections, closed while down and opened again
// on the same port.
const sockets = new Set()
const tcp = createTcpServer(socket => {
  sockets.add(socket)
  socket.on('close', () => sockets.delete(socket))
  socket.on('error', () => {})
})
const tcpPort = await listen(tcp)

// A TLS server with a certificate made for this run, which no root
// trusts, so a TLS check of it is down with the reason in Davy's words.
const tls = createTlsServer(selfSigned(2), socket => socket.end())
tls.on('tlsClientError', () => {})
const tlsPort = await listen(tls)

// A resolver that answers every query with one A record, 192.0.2.1 while
// `dnsUp`, else 192.0.2.2, its owner a pointer to the question's name.
let dnsUp = true
const resolver = createSocket('udp4')
resolver.on('message', (query, from) => {
  let end = 12
  while (query[end] !== 0) end += query[end] + 1
  const question = query.subarray(12, end + 5)
  const header = Buffer.from([query[0], query[1], 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0])
  const record = Buffer.from([0xc0, 12, 0, 1, 0, 1, 0, 0, 1, 44, 0, 4, 192, 0, 2, dnsUp ? 1 : 2])
  resolver.send(Buffer.concat([header, question, record]), from.port, from.address)
})
resolver.bind(0, '127.0.0.1')
await once(resolver, 'listening')
const nameserver = `127.0.0.1:${resolver.address().port}`

const probe = createServer()
const url = `http://127.0.0.1:${await listen(probe)}`
probe.close()

const davy = (...args) => execFileSync(bin, [...args, '--data', data], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim()
// Reads the store without blocking, as the servers above answer Davy's
// checks from this same event loop.
const run = promisify(execFile)
const sql = async query => JSON.parse((await run(bin, ['sql', '--json', query, '--data', data])).stdout).rows
const added = (...args) => Number(davy(...args).split('\t')[0])
const until = async (done, what) => {
  const deadline = Date.now() + 90_000
  while (!await done()) {
    assert.ok(Date.now() < deadline, `waited 90s for ${what}`)
    await new Promise(resolve => setTimeout(resolve, 500))
  }
}

execFileSync(bin, ['project', 'create', 'shop', '--data', data, '--public-url', url], { stdio: 'pipe' })
// A status page links under the public URL that setup records.
davy('setup', '--public-url', url, '--listen', url.slice('http://'.length))
davy('channel', 'add', 'webhook', `http://127.0.0.1:${hookPort}/hook`, '--all')
const token = path.join(scratch, 'token')
writeFileSync(token, 's3cret-token\n', { mode: 0o600 })
const every = ['--every', '30s', '--timeout', '2s']
const orders = added('monitor', 'add', 'shop', 'orders', '--url', `${siteUrl}/orders`, '--method', 'POST', '--bearer', `@${token}`,
  '--header', 'Content-Type: application/json', '--body', '{"probe":true}', '--expect-status', '201', ...every)
const port = added('monitor', 'add', 'shop', 'port', '--tcp', `127.0.0.1:${tcpPort}`, ...every)
const secure = added('monitor', 'add', 'shop', 'secure', '--tcp', `127.0.0.1:${tlsPort}`, '--tls', ...every)
const record = added('monitor', 'add', 'shop', 'record', '--dns', 'example.com', '--expect', '192.0.2.1', '--resolver', nameserver, ...every)
const web = added('monitor', 'add', 'shop', 'web', '--url', `${siteUrl}/web`, ...every)
const api = added('monitor', 'add', 'shop', 'api', '--url', `${siteUrl}/api`, ...every)
const quiet = added('maintenance', 'add', '--monitor', String(web), '--for', '1h', '--note', 'e2e')
davy('status', 'page', 'add', 'shop', '--title', 'Shop')
davy('status', 'component', 'add', 'shop', String(api), '--name', 'Checkout')
const said = davy('maintenance', 'add', '--monitor', String(api), '--for', '1h', '--announce', 'shop',
  '--title', 'Database upgrade', '--message', 'Checkout pauses for the upgrade.', '--yes').split('\n')
assert.equal(said[0], 'published update 1 of maintenance 1 on status page shop')
const announced = Number(said[1].split('\t')[0])
// What a reader of the page gets: the component and the maintenance.
const page = async () => {
  const json = await (await fetch(`${url}/status/shop/status.json`)).json()
  const [m] = json.maintenance
  return [json.components[0].status, m.id, m.title, m.status, m.updates.map(u => u.body)]
}

const state = async id => (await sql(`SELECT state FROM monitors WHERE id=${id}`))[0][0]
const of = name => notices.filter(n => n.monitor?.name === name)
const kinds = name => of(name).map(n => n.type)
const incidents = id => sql(`SELECT id, held_by, held_until IS NOT NULL, resolved_at IS NOT NULL FROM incidents WHERE monitor_id=${id} ORDER BY id`)

let server
stopOnSignal(() => [server])
server = spawn(bin, ['serve', '--data', data, '--listen', url.slice('http://'.length), '--public-url', url, '--no-self-report'], { stdio: 'inherit' })
const started = Date.now()
try {
  for (let i = 0; ; i++) {
    try { if ((await fetch(`${url}/healthz`)).ok) break } catch (error) { if (i > 100) throw error }
    await new Promise(resolve => setTimeout(resolve, 100))
  }

  // Each kind, down and back. The TLS check stays down, as no root
  // trusts the server's certificate.
  const each = async () => {
    await until(async () => (await Promise.all([orders, port, record].map(state))).every(s => s === 'up'), 'the first checks')
    const sent = requests.find(r => r.path === '/orders')
    assert.deepEqual([sent.method, sent.headers.authorization, sent.headers['content-type'], sent.body],
      ['POST', 'Bearer s3cret-token', 'application/json', '{"probe":true}'])
    up.orders = false
    dnsUp = false
    tcp.close()
    for (const socket of sockets) socket.destroy()
    await until(() => ['orders', 'port', 'record'].every(name => kinds(name).length === 1), 'the down notices')
    up.orders = true
    dnsUp = true
    await listen(tcp, tcpPort)
    await until(() => ['orders', 'port', 'record'].every(name => kinds(name).length === 2), 'the up notices')
    await until(() => kinds('secure').length === 1, 'the down notice of the TLS check')
    for (const name of ['orders', 'port', 'record']) assert.deepEqual(kinds(name), ['monitor.down', 'monitor.up'], name)
    assert.deepEqual(kinds('secure'), ['monitor.down'])
    return ['orders', 'port', 'record', 'secure'].map(name => of(name)[0].incident.reason)
  }

  // Window `quiet` holds web, down from its first check and up at its
  // next, so nothing is sent. Window `announced` holds api, still down as
  // the windows end, whose one down alert then names the window while the
  // page reads the maintenance completed. A sweep sends only open held
  // incidents, so the one that sends api's alert sent none for web.
  const held = async () => {
    assert.deepEqual(await page(), ['under_maintenance', 1, 'Database upgrade', 'in_progress', ['Checkout pauses for the upgrade.']])
    await until(async () => (await incidents(api)).length === 1, 'the held incident of api')
    assert.deepEqual((await incidents(api))[0].slice(1), [announced, 1, 0])
    await until(async () => (await incidents(web)).length === 1, 'the held incident of web')
    assert.deepEqual((await incidents(web))[0].slice(1), [quiet, 1, 0])
    up.web = true
    await until(async () => (await incidents(web))[0][3] === 1, 'web up inside the window')
    await run(bin, ['maintenance', 'end', String(quiet), '--data', data])
    const ended = (await run(bin, ['maintenance', 'end', String(announced), '--yes', '--data', data])).stdout
    assert.equal(ended.split('\n')[1], 'published update 2 of maintenance 1 on status page shop')
    await until(() => kinds('api').length === 1, 'the released down notice of api')
    const [down] = of('api')
    assert.deepEqual([down.type, down.incident.id, down.incident.held_by], ['monitor.down', (await incidents(api))[0][0], announced])
    assert.deepEqual(kinds('web'), [], 'nothing is sent for a site down and up inside the window')
    // The server reads the store once a second for the page.
    await until(async () => (await page())[3] === 'completed', 'the completed maintenance on the page')
    assert.deepEqual(await page(), ['major_outage', 1, 'Database upgrade', 'completed',
      ['This maintenance is complete.', 'Checkout pauses for the upgrade.']])
    up.api = true
    await until(() => kinds('api').length === 2, 'the up notice of api')
    assert.deepEqual(kinds('api'), ['monitor.down', 'monitor.up'])
    assert.deepEqual(kinds('web'), [])
  }

  const [reasons] = await Promise.all([each(), held()])
  assert.deepEqual(reasons.slice(0, 3), ['HTTP 503', 'connection failed: connection refused', 'no 192.0.2.1 among 192.0.2.2'])
  assert.match(reasons[3], /certificate from an unknown issuer/)
  const seconds = Math.round((Date.now() - started) / 1000)
  console.log(`uptime: verified a POST with a bearer token and a body, a TCP and a DNS check down and back, a TLS check down on an untrusted certificate (${reasons[3]}), a window that held a site down and up inside it and sent nothing, and a window announced on a status page that sent one down alert with held_by when it ended and left the page reading it completed, in ${seconds}s`)
} finally {
  if (server.exitCode === null) {
    server.kill()
    await once(server, 'exit')
  }
  for (const s of [site, receiver, tcp, tls]) s.close()
  for (const socket of sockets) socket.destroy()
  resolver.close()
}
