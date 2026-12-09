// davy serve --unstable-status: a status page over an HTTP monitor, made
// with the CLI before the server starts, answers its first fetch from the
// cache with its own headers, and names the component, never the monitor.
// Over MCP a triage token drafts an incident the page never shows, and a
// token a person unlocked for publishing publishes it.
import { execFileSync, spawn } from 'node:child_process'
import { Client } from '@modelcontextprotocol/sdk/client/index.js'
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js'
import { createServer } from 'node:http'
import { once } from 'node:events'
import path from 'node:path'
import assert from 'node:assert/strict'

const [bin, scratch] = process.argv.slice(2)
const data = path.join(scratch, 'data')

async function listen(server) {
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  return server.address().port
}

const site = createServer((req, res) => res.writeHead(200).end('shop'))
const sitePort = await listen(site)
const probe = createServer()
const davyPort = await listen(probe)
probe.close()
const url = `http://127.0.0.1:${davyPort}`
const davy = (...args) => execFileSync(bin, [...args, '--data', data], { encoding: 'utf8' }).trim()

// davy status links pages under the public URL that setup records.
davy('setup', '--public-url', url, '--listen', `127.0.0.1:${davyPort}`)
execFileSync(bin, ['project', 'create', 'shop', '--data', data, '--public-url', url])
const [monitor] = davy('monitor', 'add', 'shop', 'shop-monitor-e2e', '--url', `http://127.0.0.1:${sitePort}/`, '--every', '30s', '--timeout', '2s').split('\t')
davy('status', 'page', 'add', 'shop', '--title', 'Shop status', '--unstable-status')
davy('status', 'component', 'add', 'shop', monitor, '--name', 'Checkout', '--unstable-status')
const triager = JSON.parse(davy('token', 'add', 'e2e-status-triage', '--level', 'triage')).secret
const publisher = JSON.parse(davy('token', 'add', 'e2e-status-publish', '--level', 'full')).secret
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

const server = spawn(bin, ['serve', '--data', data, '--listen', `127.0.0.1:${davyPort}`, '--public-url', url, '--unstable-status'], { stdio: 'inherit' })
try {
  for (let i = 0; ; i++) {
    try { await fetch(`${url}/healthz`); break } catch (error) { if (i > 100) throw error }
    await new Promise(resolve => setTimeout(resolve, 100))
  }
  const page = await fetch(`${url}/status/shop`)
  const html = await page.text()
  assert.equal(page.status, 200, html)
  assert.equal(page.headers.get('content-type'), 'text/html; charset=utf-8')
  assert.match(page.headers.get('cache-control'), /^public, max-age=30/)
  assert.match(page.headers.get('content-security-policy'), /style-src 'sha256-/)
  assert.equal(page.headers.get('vary'), 'Accept-Encoding')
  assert.match(page.headers.get('etag'), /^"[0-9a-f]{16}(-gz)?"$/)
  assert.ok(html.includes('Shop status') && html.includes('Checkout'), html)
  assert.ok(!html.includes('shop-monitor-e2e') && !html.includes(`127.0.0.1:${sitePort}`), 'the monitor leaked')
  console.log('status page: --unstable-status serves a page over an HTTP monitor from the cache, with its own headers')

  const triage = await connect(triager)
  const ops = await connect(publisher)
  assert.deepEqual(triage.names, ['status_discard', 'status_draft', 'status_pages'])
  assert.deepEqual(ops.names, ['status_discard', 'status_draft', 'status_pages', 'status_publish'])
  const [shop] = JSON.parse((await triage.call('status_pages', { page: 'shop' })).text).pages
  assert.deepEqual([shop.components[0].name, String(shop.components[0].monitor)], ['Checkout', monitor])
  const draft = await triage.call('status_draft', {
    page: 'shop', kind: 'incident', title: 'Checkout is slow', impact: 'minor',
    components: [{ id: shop.components[0].id }], body: 'We are looking into it.',
  })
  assert.equal(draft.isError, false, draft.text)
  const drafted = JSON.parse(draft.text)
  assert.match(drafted.digest, /^[0-9a-f]{16}$/)
  assert.equal(drafted.publish, `davy status publish ${drafted.draft} --digest ${drafted.digest}`)
  assert.ok(!(await (await fetch(`${url}/status/shop`)).text()).includes('Checkout is slow'), 'a draft reached the page')
  const refused = await triage.call('status_publish', { draft: drafted.draft, digest: drafted.digest })
  assert.equal(refused.isError, true)
  const published = await ops.call('status_publish', { draft: drafted.draft, digest: drafted.digest })
  assert.equal(published.isError, false, published.text)
  assert.equal(JSON.parse(published.text).notice.title, 'Checkout is slow')
  assert.ok((await (await fetch(`${url}/status/shop`)).text()).includes('Checkout is slow'), 'the publish is not on the page')
  await Promise.all([triage.client.close(), ops.client.close()])
  console.log('status page: a triage token drafts over MCP, the page shows it only once a token unlocked for publishing publishes it')
} finally {
  server.kill()
  await once(server, 'exit')
  site.close()
}
