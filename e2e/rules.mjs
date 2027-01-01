// Alert rules end to end on the real binary: an agent tests and drafts a
// rule over MCP, the draft fires and sends nothing, a person makes it live
// with the CLI, the firing reaches a webhook receiver on 127.0.0.1 signed
// with the channel's secret, the tool, the CLI and the page show the same
// firing, a rule on new issues tells the same channel from the writer, and
// the firing closes with a rule.resolved notice once its issue is fixed.
// Then requests come in over OTLP, some failed, and a rule on their error
// rate tells the receiver the percent.
//
// The evaluator runs a pass when the server starts and every minute after,
// so each step that needs a pass restarts the server instead of waiting.
//
// Teams takes https only, and the binary trusts the platform's roots, so
// a Teams workflow on 127.0.0.1 cannot be reached here: the channel is
// refused before it is stored. PagerDuty, GitHub and Linear always go to
// their fixed hosts, and the binary has no switch that sends a token to
// another address, so no test reaches them end to end. The unit tests of
// src/alert/ send each kind's body to a fake on 127.0.0.1 instead.
import { execFileSync, spawn } from 'node:child_process'
import { createHmac, randomBytes } from 'node:crypto'
import { createServer } from 'node:http'
import { once } from 'node:events'
import path from 'node:path'
import assert from 'node:assert/strict'
import { Client } from '@modelcontextprotocol/sdk/client/index.js'
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js'
import { stopOnSignal } from './stop.mjs'

const [bin, scratch] = process.argv.slice(2)
const data = path.join(scratch, 'data')
const token = randomBytes(32).toString('base64url')

async function listen(server) {
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  return server.address().port
}

const hooks = []
const receiver = createServer((req, res) => {
  let body = ''
  req.on('data', chunk => { body += chunk })
  req.on('end', () => {
    hooks.push({ path: req.url, headers: req.headers, body })
    res.writeHead(204).end()
  })
})
const hookPort = await listen(receiver)

const probe = createServer()
const davyPort = await listen(probe)
probe.close()
const url = `http://127.0.0.1:${davyPort}`
const davy = (...args) => execFileSync(bin, [...args, '--data', data], { encoding: 'utf8' }).trim()
const refusal = (...args) => {
  try {
    execFileSync(bin, [...args, '--data', data], { encoding: 'utf8', stdio: 'pipe' })
  } catch (error) {
    return error.stderr.trim()
  }
  assert.fail(`davy ${args.join(' ')} was not refused`)
}

const dsn = execFileSync(bin, ['project', 'create', 'shop', '--data', data, '--public-url', url], { encoding: 'utf8' }).trim()
const key = new URL(dsn).username
const [channel, secret] = davy('channel', 'add', 'webhook', `http://127.0.0.1:${hookPort}/rules`, '--project', 'shop').split('\t')
// The receiver hears of issues through rules only, so every body here
// is a rule's.
davy('channel', 'issues', channel, 'rules')
assert.match(refusal('channel', 'add', 'teams', `http://127.0.0.1:${hookPort}/teams`, '--project', 'shop'), /https/)

const servers = []
stopOnSignal(() => servers)
let server
const start = async () => {
  server = spawn(bin, ['serve', '--data', data, '--listen', `127.0.0.1:${davyPort}`, '--public-url', url, '--no-self-report'], {
    env: { ...process.env, DAVY_TOKEN: token },
    stdio: ['ignore', 'ignore', 'inherit'],
  })
  servers.push(server)
  for (let i = 0; ; i++) {
    try { await fetch(`${url}/`); break } catch (error) { if (i > 100) throw error }
    await new Promise(resolve => setTimeout(resolve, 100))
  }
}
const stop = async () => {
  server.kill()
  await once(server, 'exit')
}
const until = async (done, what) => {
  const deadline = Date.now() + 30_000
  while (!(await done())) {
    assert.ok(Date.now() < deadline, `waited 30s for ${what}`)
    await new Promise(resolve => setTimeout(resolve, 100))
  }
}
const send = async message => {
  const response = await fetch(`${url}/api/${new URL(dsn).pathname.slice(1)}/store/`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-Sentry-Auth': `Sentry sentry_key=${key}, sentry_version=7` },
    body: JSON.stringify({ level: 'error', message, culprit: 'checkout' }),
  })
  assert.equal(response.status, 200, await response.text())
}
const issues = () => JSON.parse(davy('issues', '--project', 'shop', '--json'))
const show = id => JSON.parse(davy('rule', 'show', String(id), '--json'))
const bodies = () => hooks.map(h => JSON.parse(h.body))

let client
const call = async (name, args) => {
  const result = await client.callTool({ name, arguments: args })
  assert.notEqual(result.isError, true, result.content[0].text)
  return JSON.parse(result.content[0].text)
}
const connect = async () => {
  client = new Client({ name: 'davy-e2e-rules', version: '1.0.0' })
  await client.connect(new StreamableHTTPClientTransport(new URL('/mcp', url), {
    requestInit: { headers: { Authorization: `Bearer ${token}` } },
  }))
}

try {
  await start()
  await connect()
  const names = (await client.listTools()).tools.map(t => t.name)
  for (const tool of ['rule_draft', 'rule_remove', 'rule_test', 'rules']) assert.ok(names.includes(tool), `${tool} in ${names}`)

  // An agent tries the condition, then drafts it, on a quiet project.
  const condition = { threshold: 3, window: '10m' }
  const quiet = (await call('rule_test', { project: 'shop', kind: 'issue.frequency', condition })).test
  assert.equal(quiet.would_fire, false, JSON.stringify(quiet))
  const draft = await call('rule_draft', { project: 'shop', name: 'checkout storm', kind: 'issue.frequency', condition })
  assert.equal(draft.make_live, `a person can run: davy rule live --data DATA ${draft.id} --to CHANNEL`)
  await client.close()

  for (let i = 0; i < 3; i++) await send('TypeError: cart is undefined')
  await until(() => issues()[0]?.count === 3, 'three events of one issue')
  const [issue] = issues()

  // A pass reads the draft: it fires, and nothing is queued for anyone.
  await stop()
  await start()
  await connect()
  const loud = (await call('rule_test', { id: draft.id })).test
  assert.equal(loud.would_fire, true, JSON.stringify(loud))
  await until(() => show(draft.id).fired_24h === 1, 'the draft to fire')
  assert.equal(show(draft.id).state, 'draft')
  assert.equal(davy('sql', 'SELECT count(*) FROM notifications').split('\n').at(-1), '0', 'a draft queues nothing')
  assert.deepEqual(hooks, [])
  await client.close()

  // A person makes the draft live, telling the receiver, and adds a rule
  // on new issues that tells it too. The next pass sends the firing.
  await stop()
  assert.match(davy('rule', 'live', String(draft.id), '--to', channel, '--yes'), /live/)
  const fresh = davy('rule', 'add', '--project', 'shop', '--name', 'new errors', '--when', 'issue.new', '--to', channel).split('\t')[0]
  await start()
  await until(() => hooks.length === 1, 'the rule.fired webhook')
  const [fired] = bodies()
  assert.deepEqual([fired.type, fired.project, fired.rule.id, fired.rule.kind, fired.issue.id], ['rule.fired', 'shop', draft.id, 'issue.frequency', issue.id])
  assert.deepEqual([fired.firing.value, fired.firing.threshold, fired.firing.window_s, fired.firing.closed_at], [3, 3, 600, undefined])
  assert.equal(fired.link, `${url}/ui/issues/${issue.id}`)
  const [t, v1] = hooks[0].headers['davy-signature'].split(',').map(part => part.split('=')[1])
  assert.equal(v1, createHmac('sha256', secret).update(`${t}.${hooks[0].body}`).digest('hex'), 'webhook signature')

  // The tool, the CLI and the page show the same firing, sent.
  const cli = () => show(draft.id)
  await until(() => cli().firings[0]?.deliveries[0]?.state === 'sent', 'the delivery marked sent')
  await connect()
  const tool = (await call('rules', { id: draft.id })).rule
  const email = 'rules@example.com'
  const secretLink = davy('user', 'add', email, '--public-url', url).match(/\/ui\/welcome#(\S+)/)?.[1]
  assert.ok(secretLink, 'davy user add prints a welcome link')
  const welcomed = await fetch(`${url}/ui/api/welcome`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Origin: url },
    body: JSON.stringify({ secret: secretLink, password: 'correct horse battery staple' }),
  })
  assert.equal(welcomed.status, 200, await welcomed.text())
  const cookie = welcomed.headers.getSetCookie().map(c => c.split(';')[0]).join('; ')
  const page = await (await fetch(`${url}/ui/api/rules/${draft.id}`, { headers: { Cookie: cookie } })).json()
  const seen = r => [r.id, r.state, r.open, r.fired_24h, r.targets, r.firings.map(f => [f.id, f.issue?.id, f.value, f.deliveries.map(d => [d.channel, d.kind, d.state])])]
  const expected = [draft.id, 'live', 1, 2, [{ channel: Number(channel), kind: 'webhook' }], [[fired.firing.id, issue.id, 3, [[Number(channel), 'webhook', 'sent']]], [fired.firing.id - 1, issue.id, 3, []]]]
  assert.deepEqual(seen(cli()), expected, 'the CLI')
  assert.deepEqual(seen(tool), expected, 'the tool')
  assert.deepEqual(seen(page), expected, 'the page')
  await client.close()

  // A new issue fires the rule on new issues from the writer, at once.
  await send('Timeout reading orders')
  await until(() => hooks.length === 2, 'the rule.fired webhook of the new issue')
  const created = bodies()[1]
  assert.deepEqual([created.type, created.rule.id, created.rule.kind, created.issue.title], ['rule.fired', Number(fresh), 'issue.new', 'Timeout reading orders'])
  assert.equal(created.firing.closed_at, created.firing.opened_at, 'a firing of an event closes as it opens')

  // The issue is fixed: the next pass closes the firing and says so.
  await stop()
  davy('resolve', String(issue.id))
  await start()
  await until(() => hooks.length === 3, 'the rule.resolved webhook')
  const resolved = bodies()[2]
  assert.deepEqual([resolved.type, resolved.rule.id, resolved.firing.id, resolved.issue.id], ['rule.resolved', draft.id, fired.firing.id, issue.id])
  assert.ok(resolved.firing.closed_at >= fired.firing.opened_at, JSON.stringify(resolved.firing))
  assert.equal(show(draft.id).open, 0)
  assert.equal(new Set(hooks.map(h => h.headers['davy-delivery'])).size, 3, 'each delivery has its own id')

  // 20 requests, 3 of them failed, and a query inside one that failed
  // too: 15% of the requests, which a rule on requests reads.
  const now = BigInt(Date.now()) * 1_000_000n
  const span = (trace, id, rest) => ({
    traceId: trace.toString(16).padStart(32, '0'),
    spanId: id.toString(16).padStart(16, '0'),
    name: 'GET /cart',
    kind: 2,
    startTimeUnixNano: (now - 300_000_000n).toString(),
    endTimeUnixNano: now.toString(),
    status: { code: 1 },
    ...rest,
  })
  const requests = Array.from({ length: 20 }, (_, i) => span(i + 1, i + 1, i < 3 ? { status: { code: 2 } } : {}))
  const query = span(1, 99, { parentSpanId: '0000000000000001', name: 'SELECT carts', kind: 3, status: { code: 2 } })
  const traced = await fetch(`${url}/v1/traces`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${key}` },
    body: JSON.stringify({ resourceSpans: [{ resource: { attributes: [] }, scopeSpans: [{ scope: { name: 'e2e' }, spans: [...requests, query] }] }] }),
  })
  assert.equal(traced.status, 200, await traced.text())
  await connect()
  const failing = { threshold: 10, window: '10m', query: 'segment:true' }
  let rate
  await until(async () => {
    rate = (await call('rule_test', { project: 'shop', kind: 'span.error_rate', condition: failing })).test
    return rate.spans === 20
  }, 'the 20 requests')
  assert.deepEqual([rate.would_fire, rate.value, rate.threshold], [true, 15, 10], JSON.stringify(rate))
  await client.close()
  await stop()
  const failed = davy('rule', 'add', '--project', 'shop', '--name', 'failed requests', '--when', 'span.error_rate', '--query', failing.query, '--threshold', '10', '--window', '10m', '--to', channel).split('\t')[0]
  const slow = davy('rule', 'add', '--project', 'shop', '--name', 'slow requests', '--when', 'span.latency', '--query', failing.query, '--threshold', '1000', '--window', '10m', '--to', channel).split('\t')[0]
  await start()
  await until(() => hooks.length === 4, 'the rule.fired webhook of the error rate')
  const percent = bodies()[3]
  assert.deepEqual([percent.type, percent.rule.id, percent.rule.kind, percent.rule.query], ['rule.fired', Number(failed), 'span.error_rate', failing.query])
  assert.deepEqual([percent.firing.value, percent.firing.threshold, percent.firing.window_s], [15, 10, 600])
  assert.equal(percent.link, `${url}/ui/rules/${failed}`)
  await until(() => show(slow).evaluated_at, 'the latency rule read')
  assert.equal(show(slow).fired_24h, 0, 'requests of 300 ms are under 1,000 ms')
  console.log(`rules: verified an issue.frequency rule tested and drafted over MCP that fired as a draft and sent nothing, made live by a person, a signed rule.fired webhook that the tool, the CLI and the page show alike, an issue.new rule fired by the writer, a rule.resolved webhook once the issue was fixed, a span.error_rate rule that read 15% of 20 requests over OTLP beside a span.latency rule that stayed quiet, and a Teams channel over http refused`)
} finally {
  if (server && server.exitCode === null) await stop()
  receiver.close()
}
