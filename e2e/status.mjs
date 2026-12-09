// A public status page over an HTTP monitor, made with the CLI before the
// server starts. It answers from the cache with its own headers and names
// the component, never the monitor. When the site goes down, the page and
// its JSON show the outage. A triage token drafts an incident over MCP that
// no reader sees; a person publishes it with the CLI and the digest of the
// preview they read, and the page, the JSON and the feed show it. A token
// unlocked for publishing resolves it over MCP. Last, axe checks the page
// in light and dark (e2e/status.spec.ts).
import { execFileSync, spawn } from 'node:child_process'
import { Client } from '@modelcontextprotocol/sdk/client/index.js'
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js'
import { createServer } from 'node:http'
import { once } from 'node:events'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import assert from 'node:assert/strict'

const [bin, scratch] = process.argv.slice(2)
const data = path.join(scratch, 'data')

async function listen(server) {
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  return server.address().port
}

let siteUp = true
const site = createServer((req, res) => res.writeHead(siteUp ? 200 : 503).end('shop'))
const sitePort = await listen(site)
const probe = createServer()
const davyPort = await listen(probe)
probe.close()
const url = `http://127.0.0.1:${davyPort}`
const pageUrl = `${url}/status/shop`
const davy = (...args) => execFileSync(bin, [...args, '--data', data], { encoding: 'utf8' }).trim()
/** A davy command that must fail: its exit code and what it wrote. */
function davyFails(...args) {
  try {
    execFileSync(bin, [...args, '--data', data], { encoding: 'utf8', stdio: 'pipe' })
  } catch (error) {
    return { status: error.status, out: error.stdout, err: error.stderr }
  }
  assert.fail(`davy ${args.join(' ')} succeeded`)
}

// davy status links pages under the public URL that setup records.
davy('setup', '--public-url', url, '--listen', `127.0.0.1:${davyPort}`)
execFileSync(bin, ['project', 'create', 'shop', '--data', data, '--public-url', url])
const [monitor] = davy('monitor', 'add', 'shop', 'shop-monitor-e2e', '--url', `http://127.0.0.1:${sitePort}/`, '--every', '30s', '--timeout', '2s').split('\t')
davy('status', 'page', 'add', 'shop', '--title', 'Shop')
davy('status', 'component', 'add', 'shop', monitor, '--name', 'Checkout')
const triager = JSON.parse(davy('token', 'add', 'e2e-status-triage', '--level', 'triage')).secret
const publisher = JSON.parse(davy('token', 'add', 'e2e-status-publish', '--level', 'full')).secret
const locked = JSON.parse(davy('token', 'add', 'e2e-status-full', '--level', 'full')).secret
assert.equal(JSON.parse(davy('token', 'unlock', 'e2e-status-publish', '--publish')).token.publish, true)

async function connect(secret) {
  const transport = new StreamableHTTPClientTransport(new URL('/mcp', url), {
    requestInit: { headers: { Authorization: `Bearer ${secret}` } },
  })
  const client = new Client({ name: 'davy-e2e-status', version: '1.0.0' })
  await client.connect(transport)
  const names = (await client.listTools()).tools.map(t => t.name).filter(n => n.startsWith('status_')).sort()
  const call = async (name, args) => {
    const result = await client.callTool({ name, arguments: args })
    return { text: result.content[0].text, isError: result.isError === true }
  }
  return { client, names, call }
}

/** The page, its JSON and its feed as a reader fetches them now. */
async function read() {
  const [page, json, feed] = await Promise.all(['', '/status.json', '/feed.atom'].map(p => fetch(pageUrl + p)))
  for (const r of [page, json, feed]) assert.equal(r.status, 200, r.url)
  assert.equal(feed.headers.get('content-type'), 'application/atom+xml; charset=utf-8')
  return { html: await page.text(), json: await json.json(), feed: await feed.text() }
}

/** Reads until `done` holds of what a reader gets, for at most `ms`. The
 * server reads the store once a second, and a failed check is confirmed
 * 10 s later, so a state shows within one interval of the monitor. */
async function until(what, done, ms) {
  const deadline = Date.now() + ms
  for (;;) {
    const now = await read()
    if (done(now)) return now
    if (Date.now() > deadline) assert.fail(`${what}: ${JSON.stringify(now.json)}`)
    await new Promise(resolve => setTimeout(resolve, 200))
  }
}

const server = spawn(bin, ['serve', '--data', data, '--listen', `127.0.0.1:${davyPort}`, '--public-url', url], { stdio: 'inherit' })
try {
  for (let i = 0; ; i++) {
    try { await fetch(`${url}/healthz`); break } catch (error) { if (i > 100) throw error }
    await new Promise(resolve => setTimeout(resolve, 100))
  }
  const page = await fetch(pageUrl)
  const html = await page.text()
  assert.equal(page.status, 200, html)
  assert.equal(page.headers.get('content-type'), 'text/html; charset=utf-8')
  assert.match(page.headers.get('cache-control'), /^public, max-age=30/)
  assert.match(page.headers.get('content-security-policy'), /style-src 'sha256-/)
  assert.equal(page.headers.get('vary'), 'Accept-Encoding')
  assert.match(page.headers.get('etag'), /^"[0-9a-f]{16}(-gz)?"$/)
  assert.ok(html.includes('Shop status') && html.includes('Checkout'), html)
  assert.ok(!html.includes('shop-monitor-e2e') && !html.includes(`127.0.0.1:${sitePort}`), 'the monitor leaked')
  const up = await until('the first check shows', r => r.json.components[0]?.status === 'operational', 30_000)
  assert.equal(up.json.status.indicator, 'none')
  assert.ok(up.html.includes('All systems operational'), up.html)
  console.log('status page: serves a page over an HTTP monitor from the cache, with its own headers')

  siteUp = false
  const down = await until('the outage shows', r => r.json.components[0]?.status === 'major_outage', 75_000)
  assert.deepEqual(down.json.status, { indicator: 'critical', description: 'Major outage' })
  assert.ok(down.html.includes('Major outage'), down.html)
  assert.ok(!down.feed.includes('<entry>'), 'the feed holds only published updates')
  console.log('status page: with the site down, the page and its JSON show a major outage and the feed stays empty')

  const triage = await connect(triager)
  const ops = await connect(publisher)
  const full = await connect(locked)
  assert.deepEqual(triage.names, ['status_discard', 'status_draft', 'status_pages'])
  assert.deepEqual(full.names, ['status_discard', 'status_draft', 'status_pages'])
  assert.deepEqual(ops.names, ['status_discard', 'status_draft', 'status_pages', 'status_publish'])
  const [shop] = JSON.parse((await triage.call('status_pages', { page: 'shop' })).text).pages
  assert.deepEqual([shop.components[0].name, String(shop.components[0].monitor)], ['Checkout', monitor])
  const draft = await triage.call('status_draft', {
    page: 'shop', kind: 'incident', title: 'Checkout is down', impact: 'critical',
    components: [{ id: shop.components[0].id }], body: 'Payments fail. We are looking into it.',
  })
  assert.equal(draft.isError, false, draft.text)
  const drafted = JSON.parse(draft.text)
  assert.match(drafted.digest, /^[0-9a-f]{16}$/)
  assert.equal(drafted.publish, `davy status publish ${drafted.draft} --digest ${drafted.digest}`)
  const unseen = await read()
  assert.ok(![unseen.html, JSON.stringify(unseen.json), unseen.feed].some(b => b.includes('Checkout is down')), 'a draft reached a reader')
  const unlockWords = 'A person changes a token\'s level, and unlocks publishing, on the Tokens page of the web UI or with davy token unlock --publish.'
  const refused = await triage.call('status_publish', { draft: drafted.draft, digest: drafted.digest })
  assert.equal(refused.isError, true)
  assert.equal(refused.text, `status_publish needs level full with publishing unlocked, and the token "e2e-status-triage" holds triage. ${unlockWords}`)
  const notUnlocked = await full.call('status_publish', { draft: drafted.draft, digest: drafted.digest })
  assert.equal(notUnlocked.isError, true)
  assert.equal(notUnlocked.text, `status_publish needs level full with publishing unlocked, and the token "e2e-status-full" holds full. ${unlockWords}`)
  const wrong = drafted.digest.replace(/^./, c => (c === '0' ? '1' : '0'))
  const stale = davyFails('status', 'publish', String(drafted.draft), '--digest', wrong, '--yes')
  assert.notEqual(stale.status, 0)
  assert.match(stale.err, /the draft changed, read it again/)
  assert.ok(stale.err.includes(`digest: ${drafted.digest}`), stale.err)
  assert.equal(JSON.parse((await triage.call('status_pages', { page: 'shop' })).text).pages[0].incidents.length, 0)
  console.log('status page: status_publish is refused to a triage token and to a full token without the publish unlock, and a wrong --digest is refused')

  const said = davy('status', 'publish', String(drafted.draft), '--digest', drafted.digest, '--yes')
  assert.match(said, new RegExp(`^published update ${drafted.draft} of incident \\d+ on status page shop$`))
  const shown = await until('the incident shows', r => r.json.incidents.length === 1, 10_000)
  const [incident] = shown.json.incidents
  assert.deepEqual([incident.title, incident.impact, incident.status], ['Checkout is down', 'critical', 'investigating'])
  assert.equal(incident.updates[0].body, 'Payments fail. We are looking into it.')
  assert.ok(shown.html.includes('Checkout is down'), shown.html)
  assert.ok(shown.feed.includes('<title>Checkout is down: investigating</title>'), shown.feed)
  console.log('status page: a triage token drafts over MCP, no reader sees it until davy status publish --yes --digest publishes it to the page, the JSON and the feed')

  const resolve = await triage.call('status_draft', { page: 'shop', notice: incident.id, state: 'resolved', body: 'Payments work again.' })
  assert.equal(resolve.isError, false, resolve.text)
  const update = JSON.parse(resolve.text)
  const published = await ops.call('status_publish', { draft: update.draft, digest: update.digest })
  assert.equal(published.isError, false, published.text)
  const resolved = await read()
  assert.equal(resolved.json.incidents[0].status, 'resolved')
  assert.ok(resolved.feed.includes('<title>Checkout is down: resolved</title>'), resolved.feed)
  await Promise.all([triage.client.close(), ops.client.close(), full.client.close()])
  console.log('status page: a token unlocked for publishing resolves the incident over MCP')

  const e2e = path.dirname(fileURLToPath(import.meta.url))
  execFileSync('pnpm', ['exec', 'playwright', 'test', 'status.spec.ts', '--reporter=line', '--output', path.join(scratch, 'playwright')], {
    cwd: e2e, stdio: 'inherit', env: { ...process.env, DAVY_STATUS_URL: pageUrl, DAVY_INCIDENT: String(incident.id) },
  })
} finally {
  server.kill()
  await once(server, 'exit')
  site.close()
}
