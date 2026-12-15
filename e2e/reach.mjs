// davy serve --reach: with `public` HTTP checks to 127.0.0.1, to
// localhost, to this host's own global IPv6 address and to a name through
// the proxy HTTP_PROXY names, TCP checks to 127.0.0.1 and localhost, a DNS
// check asking a resolver on 127.0.0.1, and a webhook and a Slack channel
// to 127.0.0.1, are refused before a connection opens or a query is sent,
// and doctor names the literal ones and the TCP and DNS ones by id;
// without the flag the same kinds reach the local receiver and resolver,
// the name through the proxy.
import { execFileSync, spawn, spawnSync } from 'node:child_process'
import { createServer } from 'node:http'
import { createSocket } from 'node:dgram'
import { once } from 'node:events'
import { networkInterfaces } from 'node:os'
import path from 'node:path'
import assert from 'node:assert/strict'
import { stopOnSignal } from './stop.mjs'

const [bin, scratch] = process.argv.slice(2)
const data = path.join(scratch, 'data')

async function listen(server) {
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  return server.address().port
}

const hits = []
// Every connection the receiver takes, so a TCP check, which sends no
// request, shows too.
let connections = 0
const receiver = createServer((req, res) => {
  req.resume()
  req.on('end', () => {
    hits.push(`${req.method} ${req.url}`)
    res.writeHead(200).end('up')
  })
})
receiver.on('connection', () => { connections++ })
const port = await listen(receiver)
const target = `http://127.0.0.1:${port}`

// A global IPv6 address of this host, which is public, so only the rule
// for the host's own addresses refuses it. The receiver listens on it too.
const own = Object.values(networkInterfaces()).flat()
  .find(a => a.family === 'IPv6' && !a.internal && /^[23]/.test(a.address))?.address
const ownReceiver = createServer((req, res) => { hits.push(`own ${req.method} ${req.url}`); res.end('up') })
let ownTarget
if (own) {
  ownReceiver.listen(0, own)
  await once(ownReceiver, 'listening')
  ownTarget = `http://[${own}]:${ownReceiver.address().port}`
} else {
  console.log('reach: this host has no global IPv6 address, so the check of its own address is skipped')
}

// A resolver that answers every query with the A record 192.0.2.1, its
// owner a pointer to the question's name.
const queries = []
const resolver = createSocket('udp4')
resolver.on('message', (query, from) => {
  queries.push(query)
  let end = 12
  while (query[end] !== 0) end += query[end] + 1
  const question = query.subarray(12, end + 5)
  const header = Buffer.from([query[0], query[1], 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0])
  const record = Buffer.from([0xc0, 12, 0, 1, 0, 1, 0, 0, 1, 44, 0, 4, 192, 0, 2, 1])
  resolver.send(Buffer.concat([header, question, record]), from.port, from.address)
})
resolver.bind(0, '127.0.0.1')
await once(resolver, 'listening')
const nameserver = `127.0.0.1:${resolver.address().port}`

const probe = createServer()
const url = `http://127.0.0.1:${await listen(probe)}`
probe.close()

const davy = (...args) => execFileSync(bin, [...args, '--data', data], { encoding: 'utf8' }).trim()
const sql = query => JSON.parse(davy('sql', '--json', query)).rows
const added = (...args) => Number(davy(...args).split('\t')[0])
const doctor = (...flags) => {
  // Doctor exits 1 on this install's other checks, such as the missing
  // setup.json; only its check `reach` matters here.
  const out = spawnSync(bin, ['doctor', '--data', data, '--json', ...flags], { encoding: 'utf8' }).stdout
  return JSON.parse(out).checks.find(c => c.name === 'reach')
}
const until = async (done, what) => {
  const deadline = Date.now() + 30_000
  while (!done()) {
    assert.ok(Date.now() < deadline, `waited 30s for ${what}`)
    await new Promise(resolve => setTimeout(resolve, 100))
  }
}
// Every check and delivery may use the receiver as its proxy; one under
// --reach public must not.
const env = { ...process.env, HTTP_PROXY: target, http_proxy: target, NO_PROXY: '', no_proxy: '' }
// Each server this run starts, for stopOnSignal.
const servers = []
stopOnSignal(() => servers)
const serve = async (...flags) => {
  const server = spawn(bin, ['serve', '--data', data, '--listen', url.slice('http://'.length), '--public-url', url, '--no-self-report', ...flags], { stdio: 'inherit', env })
  servers.push(server)
  for (let i = 0; ; i++) {
    try { if ((await fetch(`${url}/healthz`)).ok) break } catch (error) { if (i > 100) throw error }
    await new Promise(resolve => setTimeout(resolve, 100))
  }
  return server
}
const stop = async server => {
  server.kill()
  const [code] = await once(server, 'exit')
  assert.equal(code, 0)
}
// A check runs once, as --every is far off; the test notice is sent once
// or fails once before its retry.
const outcome = (checks, hooks) => [
  ...checks.map(check => sql(`SELECT ok,status,reason FROM checks WHERE monitor_id=${check}`)),
  ...hooks.map(hook => sql(`SELECT sent_at IS NOT NULL,last_error FROM notifications WHERE channel_id=${hook} AND type='test' AND (sent_at IS NOT NULL OR last_error IS NOT NULL)`)),
]
const ran = (checks, hooks) => () => outcome(checks, hooks).every(rows => rows.length > 0)
const monitor = (name, target) => added('monitor', 'add', 'reach', name, '--url', target, '--every', '1h', '--timeout', '2s')
const tcp = (name, target) => added('monitor', 'add', 'reach', name, '--tcp', target, '--every', '1h', '--timeout', '2s')
const dns = name => added('monitor', 'add', 'reach', name, '--dns', 'example.com', '--expect', '192.0.2.1', '--resolver', nameserver, '--every', '1h', '--timeout', '2s')
const channels = phase => [
  added('channel', 'add', 'webhook', `${target}/${phase}-hook`, '--project', 'reach'),
  added('channel', 'add', 'slack', `${target}/${phase}-slack`, '--project', 'reach'),
]

davy('project', 'create', 'reach', '--public-url', url)
let hooks = channels('public')
const literal = monitor('literal', `${target}/public-check`)
const named = monitor('name', `http://localhost:${port}/public-name`)
const proxied = monitor('proxy', 'http://name.invalid/public-proxy')
const ownCheck = ownTarget && monitor('own', `${ownTarget}/public-own`)
const tcpLiteral = tcp('tcp literal', `127.0.0.1:${port}`)
const tcpNamed = tcp('tcp name', `localhost:${port}`)
const dnsLocal = dns('dns local')
let checks = [literal, named, proxied, ownCheck, tcpLiteral, tcpNamed, dnsLocal].filter(Boolean)
let server = await serve('--reach', 'public')
for (const hook of hooks) davy('channel', 'test', String(hook))
await until(ran(checks, hooks), 'the refused checks and deliveries')
assert.deepEqual(outcome(checks, hooks), [
  ...checks.map(() => [[0, null, 'address is not public']]),
  ...hooks.map(() => [[0, 'address is not public']]),
])
const refused = [literal, named, ownCheck, tcpLiteral, tcpNamed, dnsLocal].filter(Boolean).join(', ')
assert.deepEqual(doctor('--reach', 'public'), {
  name: 'reach',
  status: 'warn',
  detail: `with --reach public, as given to doctor: checks and channels connect only to public addresses that are not this host's own, so these fail with "address is not public" at every run: monitors ${refused}; channels ${hooks.join(', ')}`,
  fix: `give each HTTP monitor a public URL with davy monitor edit ID --url URL --data ${data}; give each TCP monitor a public host with davy monitor edit ID --tcp HOST:PORT --data ${data}; give each DNS monitor a public resolver on port 53 with davy monitor edit ID --resolver 9.9.9.9 --data ${data}; replace each channel: davy channel remove ID --data ${data}, then add it with a public URL`,
})
await stop(server)
assert.deepEqual(hits, [])
assert.equal(connections, 0)
assert.equal(queries.length, 0)

hooks = channels('any')
checks = [monitor('literal', `${target}/any-check`), monitor('name', `http://localhost:${port}/any-name`), monitor('proxy', 'http://name.invalid/any-proxy'), tcp('tcp name', `localhost:${port}`), dns('dns local')]
server = await serve()
for (const hook of hooks) davy('channel', 'test', String(hook))
await until(ran(checks, hooks), 'the checks and deliveries')
assert.deepEqual(outcome(checks, hooks), [[[1, 200, null]], [[1, 200, null]], [[1, 200, null]], [[1, null, null]], [[1, null, null]], [[1, null]], [[1, null]]])
assert.equal(queries.length, 1)
await stop(server)
// Through the proxy a request names its whole URL.
const reached = sent => hits.some(hit => hit.endsWith(sent))
assert.ok(['/any-check', '/any-name', '/any-proxy', '/any-hook', '/any-slack'].every(reached), hits.join(', '))
assert.ok(hits.includes('GET http://name.invalid/any-proxy'), hits.join(', '))
assert.deepEqual(doctor(), {
  name: 'reach',
  status: 'ok',
  detail: "with --reach any, as given to doctor: checks and channels may connect to any address, this host and its network included",
})
resolver.close()
ownReceiver.close()
receiver.closeAllConnections()
receiver.close()
console.log(`reach: with --reach public checks to 127.0.0.1, localhost, ${own ? 'this host\'s own IPv6 address' : 'no own address'} and a name through HTTP_PROXY, TCP checks to 127.0.0.1 and localhost, a DNS check asking 127.0.0.1, a webhook and a Slack channel fail with "address is not public", the receiver takes no connection and the resolver no query, and doctor names the literal, TCP and DNS ones; without it all reach the receiver or the resolver`)
