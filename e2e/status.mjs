// davy serve --unstable-status: a status page over an HTTP monitor, made
// with the CLI before the server starts, answers its first fetch from the
// cache with its own headers, and names the component, never the monitor.
import { execFileSync, spawn } from 'node:child_process'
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
} finally {
  server.kill()
  await once(server, 'exit')
  site.close()
}
