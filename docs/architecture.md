# Architecture

A map of the code for whoever changes it next. It says where things live and which rules hold across modules. What each milestone does and why is in `docs/design.md`.

## The shape

One binary, `davy`, with subcommands. `davy serve` takes HTTP ingest, writes to disk and, with a token, serves MCP to coding agents. Every other subcommand reads or edits the same data directory from its own process.

```
SDK / shipper ──HTTP──> http.rs ──parse──> envelope.rs, event.rs, logs/{logtail,otlp,sentry,vercel}.rs
                           │                        (pure: bytes in, typed records out)
                           ├── errors ──> sourcemaps::symbolicate ──> store::Writer (one thread) ──> data/davy.sqlite (SQLite, WAL)
                           └── logs ────> logs::store::LogWriter (one thread) ──> data/logs/YYYY-MM-DD/ (Tantivy)
cron job ──HTTP /api/heartbeat──> http.rs ──> store::Writer ──> monitor::store
monitor::check::run (task) ──reads due monitors, HTTP GET──> checked sites ──result──> store::Writer ──> monitor::store
                                    store::Writer ──new issue, regression, incident──> alert::store::notify (outbox rows, same transaction)
                                    alert::deliver::run (task) ──reads due rows, renders digests, HTTP POST or SMTP──> webhook, Slack, e-mail ──result──> store::Writer
sentry-cli ──HTTP──> upload.rs ──> sourcemaps::Store ──> data/sourcemaps/<debug-id>.{map,js}.zst
agent ──HTTP /mcp──> mcp.rs ──reads──> query.rs, context.rs, logs::store::search
                       ├── mark_fixed ──> store::Writer
                       └── every change and refusal (mcp_access.rs) ──> store::Writer ──> ledger
CLI (main.rs) ──reads──> store.rs, query.rs, context.rs, logs::store::search
reader ──HTTP /status──> http/status.rs ──memory only──> status::cache <──rebuilds── status::cache::run (task, each second) ──reads──> data/davy.sqlite
```

## Modules

- `src/main.rs` parses the command line and calls into the library. No logic of its own beyond formatting output.
- `src/http.rs` is the HTTP boundary. Routes, auth by project key, size caps, decompression, status codes; the log routes live in `src/http/logs.rs`. It turns bytes into typed values by calling the parsers, then hands them to a writer queue. It decides nothing about grouping or storage.
- `src/envelope.rs` parses the Sentry envelope format and decides what happens to each item type (`disposition`).
- `src/event.rs` parses a Sentry event JSON into `ErrorEvent`, leniently. This is the one place that knows the Sentry event schema.
- `src/time.rs` reads the clock, parses timestamp strings and `--since` style instants (`30m`, RFC 3339), formats RFC 3339, and maps instants to UTC days.
- `src/grouping.rs` is a pure function from `ErrorEvent` to a fingerprint and title. Versioned, because changing it regroups issues.
- `src/store.rs` owns the SQLite schema and its migrations (`store/migrations.rs`, counted in `PRAGMA user_version`, run by `store/migrate.rs` only while no other process has the database open), the issue status and regression rule, the single error writer thread (`store/writer.rs`) and the read queries the CLI uses.
- `src/query.rs` runs one read-only SQL statement for an agent, behind an authorizer, with row, text and time limits.
- `src/context.rs` gathers one issue with its compacted latest event, recent events, releases and nearby logs.
- `src/accounts/` holds the people of a self-hosted Davy: e-mail, password and secret rules and the `Accounts` trait the UI asks for the person (`mod.rs`), the user, invite and session rows and the changes the writer applies to them (`store.rs`), the per-e-mail login backoff (`backoff.rs`), the link from a provider's issuer and subject to a user and the session a sign-in through it opens (`sso.rs`), and `davy user` (`cli.rs`).
- `src/oidc/` signs people in through an OpenID Connect provider: the setting and `davy oidc` (`config.rs`, `cli.rs`), discovery and the key set with their caps (`discovery.rs`, `keys.rs`, `fetch.rs`), the code redemption (`redeem.rs`) and the checks of an ID token (`id_token.rs`), behind `Provider` (`provider.rs`). Its tests run against a provider in the test process (`fake.rs`).
- `src/ui/` is the web UI boundary: the routes, the `Host` and `Origin` guard and the page headers (`mod.rs`), login, logout, welcome and a person's own password and sessions (`account.rs`), the sign-in through the provider (`oidc.rs`), the cookie and the SQLite `Accounts` (`session.rs`), and the UI build that `build.rs` embeds from `ui/dist/` (`assets.rs`).
- `src/token.rs` holds the admin token and the middleware that requires it for the scrub and upload routes.
- `src/access.rs` is the one table of what each MCP tool needs, the levels `read`, `triage` and `full`, the grant a caller holds and the `Unlocked` proof a destructive change carries. `src/tokens.rs` keeps the agent tokens as hashes, with their level and unlock, and `davy token` (`tokens/cli.rs`). See "Agent tokens" in `design.md`.
- `src/ledger.rs` keeps the ledger: a row for every change over MCP and every call a level refused, and for a person's matching changes in the web UI and with `davy`, written by the writer or, for the CLI, in the same transaction as the change. `ledger/describe.rs` is the pure wording of a row from a change, the same for all three. See "Ledger" in `design.md`.
- `src/upload.rs` is the `sentry-cli` boundary: chunk upload and artifact bundle assembly behind the admin token.
- `src/sourcemaps/` stores uploaded builds per debug ID (`mod.rs`), unpacks artifact bundles (`bundle.rs`) and rewrites minified frames in an event before it is parsed (`symbolicate.rs`, pure apart from the build lookup).
- `src/mcp.rs` is the MCP boundary: allowed hosts, and the tools as thin calls into `query`, `context`, `logs::store::search` and the writer queue. `src/mcp_access.rs` admits the admin token or a live agent token, lists the tools the caller's grant reaches and refuses a call above it, asking `access::need`.
- `src/monitor/` holds uptime monitors: what a monitor watches, its limits and the state machine a check result moves (`mod.rs`), the HTTP check and its scheduler task (`check.rs`), the monitor rows (`store.rs`), what an HTTP check sends with `Hidden` for its credentials (`http.rs`), DNS names, hosts and registered domains (`name.rs`), the record types, expected values and resolver of a DNS check (`dns.rs`), the expiry thresholds (`expiry.rs`), and cron check-ins from the Sentry SDKs: the item parser (`checkin.rs`), the schedule with its crontab and time zone (`schedule.rs`) and the writer's rules for a check-in (`checkin_store.rs`). The tables are created by `store.rs` migrations like every other table.
- `src/status/` holds public status pages: the types, limits and rules (`mod.rs`, `model.rs`), the rows and every write with its limits, version bump and ledger row (`store.rs`, `store/`), the daily rollup the monitor sweep runs (`rollup.rs`, `rollup/fold.rs`) and the folds of today and yesterday the cache keeps between rebuilds (`rollup/live.rs`), what the public sees, built from the store at a given time (`view.rs`, `view/`), its HTML, JSON and Atom (`html.rs` with `page.css`, `json.rs`, `atom.rs`, pure), the cache `davy serve` answers from, rebuilt when a page's fingerprint changes, with an LRU of notice pages (`cache.rs`, `cache/`), and `davy status` (`cli.rs`, `cli/`). `src/http/status.rs` answers the public routes from the cache, and `src/http/host.rs` holds the one reading of a request's host and of the public URL's host, for it and the web UI guard. See "A public status page" in `design.md`.
- `src/alert/` holds alert channels: their kinds and signing secret (`mod.rs`), what a notice says and the body each channel kind gets (`notice.rs`, pure), the one message for issue notices that waited together (`digest.rs`, pure), the channel and outbox rows (`store.rs`), the SMTP sender of e-mail rows (`mail.rs`), and the notifier task that sends due rows and stores each result through the writer queue (`deliver.rs`). `store::insert` and `monitor::store` call `alert::store::notify` inside the writer's transaction.
- `src/net.rs` holds what checks and deliveries share when they reach a URL a user typed: the client, the `Reach` it enforces (any address, or public ones only with `davy serve --reach public`), the User-Agent and the error text that never holds the URL.
- `src/tasks.rs` holds `poll`, the loop behind each background task in `davy serve` that reads due work from SQLite: one task per key, a limit on how many run, and the result stored through the writer before the key is free.
- `src/logs/mod.rs` defines `LogRecord`, `LogLevel` and the timestamp and level rules shared by every log source.
- `src/logs/{logtail,otlp,sentry,vercel}.rs` are the log adapters. Each is a pure function from a request body to `Vec<LogRecord>`.
- `src/http/vercel.rs` is the Vercel Log Drain route and its `x-vercel-signature` check, and `src/vercel.rs` keeps a project's drain secret and `davy project vercel`.
- `src/logs/store.rs` owns the Tantivy schema, the log writer thread and search. `src/logs/retention.rs` deletes from it the logs each project keeps no longer.
- `src/queue.rs` is the bounded queue between ingest and a writer thread, weighed by rows and by heap, which ingest pushes to without waiting. The log writer and the trace writer each have one.
- `src/traces/store.rs` owns the span schema and the day indexes, one per UTC day of a span's end, and reads a trace back from a day. `src/traces/writer.rs` is the trace writer thread and its queue, which refuses spans while the data volume is below the free-disk floor of `src/traces/floor.rs`. See "Traces" in `design.md`.
- `src/logs/patterns.rs` masks the values in a log message to its pattern, a pure function. `src/logs/tally.rs` counts records and bytes per pattern in the writer thread and keeps them in a file per project in each day's directory (`src/logs/tally_file.rs`), and `src/logs/pattern_report.rs` reads them for `log_patterns`.
- `src/retention.rs` holds how long each project keeps its logs and errors: the server defaults, a project's own settings, their limits and the change the writer applies. `src/retention/errors.rs` deletes expired events and user feedback on the writer thread and keeps issue counts, first seen and tags true.
- `src/removal.rs` removes a project: `davy project remove` marks it in `removed_projects` in a small transaction with its ledger row, which revokes its key, stops its monitors and channels and makes the writer skip its queued jobs. The error sweep deletes its events and user feedback, and `src/removal/sweep.rs`, on the writer thread, deletes the rest in batches that each read through an index, its row last. The log writer cuts its logs as a retention of 0 days. See "Removing a project" in `design.md`.
- `src/self_report.rs` is the one way to report an operational problem: stderr, and while `davy serve` runs, a record in Davy's own project (`self_report/own.rs`, marked in `projects.own`) through a bounded, rate-limited sink (`self_report/limit.rs`) and the forwarder thread (`self_report/forward.rs`). `self_report/crash.rs` saves a panic in DATA/crashes from the panic hook, and the forwarder records it as an issue. `self_report/status.rs` sums up the last 24 hours for `project_status` and the doctor check `davy` (`install/doctor_davy.rs`). See "Self-monitoring" in `design.md`.
- `src/usage.rs` counts the records and bytes ingest accepts per day, project and signal, and flushes them to `usage_daily` through the writer every 5 s. `src/quota.rs` keeps each project's daily quotas, today's counts and its spike buckets of error events and of log records in memory (`src/quota/spike.rs`), which ingest asks before it reads a body (`src/http/limit.rs`), and flushes what it refused to `client_reports` and `refused_requests` with the usage counts. `refused_requests` also counts the `429`s of a full body budget or queue, as busy. `src/usage/disk.rs` measures the data directory, `src/usage/forecast.rs` is the pure forecast of when the disk fills, and `src/usage/report.rs` builds the answer of the `usage` MCP tool and `davy usage`.
- `src/tests.rs` and `src/logs/tests.rs` hold the unit and contract tests. `e2e/` runs real SDKs against the built binary. `bench/` and `examples/load_logs.rs` are benchmarks, not tests.

## Trust boundaries

Ten kinds of caller reach the server. Each route belongs to exactly one.

| Caller | Credential | Routes | May do |
|---|---|---|---|
| SDK or log shipper | Project ingest key, public | `/api/{project}/envelope/`, `/api/{project}/store/`, `/`, `/v1/logs` and `/v1/traces` | Write events, logs and spans into the one project the key names, up to the project's daily quota and spike rate, past which the log routes answer `429` before they read the body, which they drain unread, `/store/` reads its body first, as only the body tells an error event from a transaction, and an envelope drops the items refused and takes the rest |
| Vercel Log Drain | Project ingest key, public, in a custom `Authorization` header; plus `x-vercel-signature`, the HMAC of the body as sent under the drain secret, when the project has one. The secret guards this route only: the same key still writes through the SDK routes above | `/vercel/logs` | Write logs into the one project the key names, up to the project's daily quota and spike rate for logs, checked after the signature; past either the route answers `200` and drops the records, as Vercel turns off a drain that keeps failing |
| Heartbeat sender, such as a cron job | Heartbeat token, secret, in the path | `/api/heartbeat/{token}`, `/api/heartbeat/{token}/fail` | Record a ping or a failure for the one monitor the token names |
| Recipient of an e-mail channel | Confirmation token, secret, in the path, from the one mail the server sends; works once, for 24 hours, kept as a hash | `/confirm/{token}` | Confirm the one channel the token was mailed for, with a `POST`; every refusal is the same `404` page |
| Coding agent | Admin token, secret | `/mcp`, `/api/projects/{project}/scrub` | Read everything, mark issues fixed, keep a project's logs and errors longer, tighten project scrubbing |
| Coding agent | Agent token, secret, `davy_agent_...` | `/mcp` | What its level reaches: `read` reads everything, `triage` also marks issues fixed and stages shadow drop rules, `full` also keeps data longer. With destructive changes a person unlocked, it also shortens retention and makes drop rules live. `triage` also drafts status page notices and discards the drafts of tokens, and with publishing a person unlocked, a `full` token also publishes them |
| `sentry-cli` | Admin token, secret | `/api/0/organizations/{org}/chunk-upload/`, `.../artifactbundle/assemble/` | Write source map builds |
| Person in a browser | Session cookie `__Host-davy_session`, secret, from a login, a welcome link or a sign-in through the OpenID Connect provider | `/ui/api/*` but login, logout, welcome, `sign-in` and `oidc/*` | Read everything, change the status of issues, set how long a project keeps its logs and errors, change their own password, end their own sessions, change the level of an agent token, unlock or lock its destructive changes or its publishing, revoke it, read the ledger, and publish or discard status page drafts |
| Reader of a public status page | None | `/status/{slug}` with its `status.json`, `feed.atom` and `incidents/{id}` on any host but a page's own, and on a page's host `/`, `/status.json`, `/feed.atom` and `/incidents/{id}`, where every other path answers `404` | Read what a page shows the public, the same bytes for every reader: its components' states and its published notices, never a monitor's name, URL or reason, nor a draft. The path and the host are the only input; no cookie, `Authorization` header or body is read, and a credential sent changes nothing |
| Supervisor, load balancer or Docker | None | `/healthz` | Learn whether the server serves, its database answers and its writers turn: `200` or `503` with `ok` or `fail` per check, an answer at most 1 s old, nothing more |

The pages under `/ui/` and the login, logout, welcome, `sign-in` and `oidc/*` routes need no credential. The admin token opens nothing under `/ui/`, and the session cookie opens nothing outside it. The status routes are answered from memory by a layer around the whole router (`src/http/status.rs`), before the web UI, MCP, ingest and `/healthz`, none of which a page's host reaches. A UI write also needs `Content-Type: application/json` and the exact `Origin` of the public URL.

No route trusts a header for the caller's address. The client's address, which sign-in log lines name, is the peer of the TCP connection, or, from a peer named with `--trusted-proxy`, the rightmost `X-Forwarded-For` address that is not a trusted proxy; `client_addr` in `src/http/client.rs` is the one place it is worked out.

The CLI is an eleventh caller. `davy user add` prints the welcome link a person sets their password with, and `davy token add` the secret of an agent token, once. It runs on the host with file access to the data directory and needs no credential. The cloud service adds tenants above projects. A cloud feature must not let one tenant's key or token reach another tenant's data, so every query the cloud runs carries the tenant in its type, not in a string filter.

## Invariants

- **Parsers are pure.** Everything that turns wire bytes into domain types takes bytes and returns a value or an error. No I/O, no clock reads except a passed-in `observed_at`, no global state. Each is tested on fixtures captured from real clients.
- **Validation happens once, at the boundary.** `http.rs` and the parsers check input. Code behind them trusts the types and does not re-check.
- **One writer thread per store.** Inside the server, only `store::Writer` writes SQLite and only `LogWriter` writes Tantivy, retention included. HTTP handlers and MCP tools queue work and never write directly. A full queue is a `429` or a tool error, never an unbounded buffer. The SQLite writer has a second queue for jobs from people in the UI and takes from it first, so a login commits while ingest fills the first queue. CLI commands that write (`project create`, `project retention`, `project vercel`, `project remove`, `resolve`) use their own connection, and SQLite's lock orders them with the writer. That lock does not cover Tantivy, so a retention change from the CLI is not ordered with a log deletion already under way, see "Retention per project" in `design.md`. Before the writers start, `davy serve` finds or makes Davy's own project on a connection of its own (`self_report::own`).
- **Source maps are files, not rows.** `upload.rs` writes chunks and builds under `data/chunks/` and `data/sourcemaps/` by writing a temporary file and renaming it. A build is named by its debug ID, a content hash, so a second upload of the same build writes the same bytes and nothing needs a lock.
- **Readers live in other processes.** The CLI opens the data directory while the server writes. SQLite WAL and Tantivy's segment files make that safe. Search retries once on a missing segment file.
- **Lenient on fields, strict on framing.** A malformed envelope or body is an error status. A wrong field inside a valid record falls back to a default, and one bad record never fails a batch.
- **Time is unix nanoseconds for logs and unix milliseconds for error events** (`event::Timestamp`), both `i64`. `src/time.rs` owns clock reads, string parsing and UTC days. Every log source goes through `logs::timestamp`.
- **The open core boundary.** This crate is the self-hosted product and must stay usable as a library by code built on it. Nothing here may depend on that code, and what it adds must not need a fork.

## Where to add things

- A new log source is a new adapter in `src/logs/`, a route in `http.rs`, a captured fixture in `e2e/fixtures/` and an e2e sender.
- A new Sentry item type is a `disposition` change in `envelope.rs` and a handler arm in `http.rs`.
- A new CLI command is a `Command` variant in `main.rs` that calls a library function.
- A new MCP tool is a method in `mcp.rs` that calls a library function, a row in the tools table in `docs/design.md`, and a call in `e2e/mcp.mjs`.
- A new column or index is a schema change in `store.rs` or `logs/store.rs`. Existing data directories must keep opening. Say in `docs/design.md` what happens to old data.
