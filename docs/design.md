# Davy design

Davy is one self-hosted binary that accepts what the Sentry SDKs and the Better Stack (Logtail) log shippers send. It groups errors into issues, stores logs, checks uptime, and serves all of it to people and to coding agents over MCP.

This document fixes the data shapes and the order of work.

## Principles

- **Wire compatibility over a new SDK.** An app switches by changing its DSN or source token. No code changes.
- **One process, one data directory.** SQLite holds metadata. Bulk data (event payloads, logs) sits behind a store interface, so the engine can change without touching the API.
- **Parse at the boundary.** HTTP handlers turn bytes into typed values (`Envelope`, `ErrorEvent`). Grouping and storage take typed values only and never see raw JSON shapes they have to guess at.
- **Lenient on fields, strict on framing.** A broken envelope or an invalid `event_id` is a 400. A field with an unexpected type or value (`level: "warn"`, a timestamp without a zone, a negative `lineno`) falls back to a default instead, because rejecting it would lose a customer's error.
- **Check the key before the work.** A request without a valid key costs Davy at most 128 KiB of body and one header line of decompression. See Hardening.
- **Agent-first operation.** One binary with no database server, so a coding agent can install, connect and debug Davy from one prompt. Self-hosted Sentry runs 53 services and needs about 14 GB of RAM. Every step an operator takes is a non-interactive command with `--json` output and an error that names the next step. The docs are plain markdown an agent can fetch and follow, and their commands are tested.
- **Never fall over under a burst.** Ingest gets a bounded queue. When it fills, Davy answers 429 and the SDKs back off. One writer thread writes in batches.

## Milestone order

1. Storage benchmark (done, `bench/storage`, see "Log storage" below).
2. Errors: Sentry envelope and `/store/` ingest, grouping, issues, CLI to list them (done).
3. Logs: Logtail endpoint (msgpack and JSON), the Sentry `log` item, OTLP/HTTP logs, full-text search (done).
4. MCP and CLI for agents: `sql`, `schema`, `search_logs`, `issue_context`, `mark_fixed` (done), `submit_feedback` (milestone 7).
5. **Source maps**: the `sentry-cli` upload endpoints and debug ID lookup (done).
6. Uptime checks and alerts: HTTP monitors, heartbeats, webhooks, Slack and e-mail (done).
7. **Install by prompt** (done). A person pastes one prompt into a coding agent, and the agent installs Davy, connects the app and checks that errors arrive. See "Milestone 7" below.
8. **Release 0.1.0**: signed releases with SBOM and provenance, fuzzing, an internal penetration test (done). See "Milestone 8" below.
9. **Web UI for one team** (done). See "Milestone 9" below.
10. Managed cloud (closed, see "License and open core"). Outside users come in only after the cloud's penetration test in `SECURITY.md`.

How code reaches `main` is in `CONTRIBUTING.md`, how a version ships in `RELEASING.md`, and what security work runs when in `SECURITY.md`.

## Milestone 2: errors

### Wire protocol (what we accept)

Captured from real SDKs in `e2e/fixtures/` (`@sentry/node` 7.107.0 and 10.78.0, run `node e2e/capture.mjs <sdk>` to refresh).

- `POST /api/{project_id}/envelope/` with an envelope body.
- `POST /api/{project_id}/store/` with a single event JSON body (old SDKs such as `@sentry/react` 6).
- `OPTIONS` on both for browser CORS. Allow any origin and the headers `content-type`, `x-sentry-auth`, `sentry-trace`, `baggage`.
- The public key comes from, in order: the `X-Sentry-Auth` header (`Sentry sentry_key=..., sentry_version=7, ...`), the `sentry_key` query parameter (what `@sentry/node` uses, see the fixtures), or the `dsn` field of the envelope header.
- `Content-Encoding` may be `gzip`, `deflate`, `br` or `zstd`. Cap the compressed body at 20 MiB and the decompressed body at 64 MiB. A zstd frame may ask for a window of at most 8 MiB, the most RFC 9659 requires of an HTTP decoder. Large-window brotli, which RFC 7932 does not define, is a `400`.
- Envelope format: a header JSON line, then for each item a header JSON line and a payload. If the item header has `length`, read exactly that many bytes, then skip one optional `\n`. Without `length`, the payload runs to the next `\n` or the end. A trailing newline is optional. Both header lines must be JSON objects. Davy reads `event_id` and `dsn` from the envelope header and `type` and `length` from an item header, and skips other fields without building them.

### Responses

- `200 {"id": "<event_id>"}` on success. `id` is the envelope header's `event_id`, or the first event's id, or a fresh one.
- Every response carries `X-Sentry-Rate-Limits: 86400:replay;profile;profile_chunk:organization` so SDKs stop sending what Davy never stores. Until traces shipped it named `transaction;span` too, as milestone 2 dropped them.
- `400` for an envelope we cannot parse, `401` for a missing key, `403` for a key that does not belong to the project.
- `413` when the body is over the cap.
- `429` with `Retry-After: 1` when the ingest queue is full.
- `429` with `Retry-After` until midnight UTC, at most 300 s, and a `davy_quota` rate limit entry when the project is past a daily quota, or until its bucket takes items again and a `davy_spike` entry when it sends more error events or log records a second than its spike rate for them ([Quotas and spike protection](#quotas-and-spike-protection)).

### Data shapes

The organizing structure is a policy table from item type to what we do with it, and a state machine for issue status.

```rust
// boundary: parsed from bytes, never re-validated after this
struct Envelope<'a> { header: EnvelopeHeader, items: Vec<Item<'a>> }
struct EnvelopeHeader { event_id: Option<EventId>, dsn: Option<String> }
struct Item<'a> { kind: ItemKind, payload: &'a [u8] }   // borrows the decoded body

enum ItemKind { Event, Transaction, Span, Session, Sessions, ClientReport, Attachment, Log,
                ReplayEvent, ReplayRecording, Profile, ProfileChunk, CheckIn, Feedback, UserReport, Other }

enum Disposition { StoreError, StoreLogs, SdkItem, Drop }   // one table: fn disposition(&ItemKind) -> Disposition
```

`SdkItem` is every small item Davy keeps in SQLite through one writer job: `ClientReport`, `Feedback`, `UserReport`, `Session` and `Sessions`. `Log` was dropped until milestone 3. The `SdkItem` kinds were dropped in 0.1.0 and are kept since, see [What else the SDKs send](#what-else-the-sdks-send). Unknown types are skipped, never an error.

```rust
struct ErrorEvent {
    event_id: EventId,
    timestamp: Timestamp,          // number (unix seconds) or RFC 3339 string on the wire
    received_at: Timestamp,
    platform: String,
    level: Level,                  // fatal | error | warning | info | debug, default error
    release: Option<String>,
    environment: Option<String>,
    message: Option<String>,       // `message` as string, or `logentry`/`message` object: prefer `formatted`, else `message`
    message_template: Option<String>, // `logentry.message` before params, used for grouping
    exceptions: Vec<Exception>,    // `exception.values` or legacy `exception` array; oldest first, last = the one raised
    fingerprint: Option<Vec<String>>,
    user_id: Option<String>,
    trace_id: Option<String>,      // contexts.trace.trace_id, 32 lowercase hex, else None
    raw: serde_json::Value,        // kept to store and serve the full payload
}
struct Exception { ty: String, value: Option<String>, frames: Vec<Frame> }
struct Frame { filename: Option<String>, abs_path: Option<String>, module: Option<String>,
               function: Option<String>, in_app: Option<bool> }
```

`EventId` is 32 lowercase hex characters. Accept the dashed UUID form and normalize it.

### Grouping (pure function, versioned)

```rust
struct Grouping { version: u16, fingerprint: String /* hex of a 128-bit hash */, title: String, culprit: Option<String> }
fn group(e: &ErrorEvent) -> Grouping
```

Version 1 rules:

1. If the event has a `fingerprint`, hash its entries. An entry `{{ default }}` expands to the default components below, once, because a repeat adds nothing and would cost the fingerprint's length times the default's size.
2. Otherwise, with exceptions, for each exception in the chain take the type, plus the in-app frames (all frames if none is in-app). A frame contributes `module` (or the normalized filename) and `function`. Line and column numbers never contribute, so a deploy does not split issues. Take at most the 10 frames nearest the crash.
3. If an exception has no frames, use its type plus the normalized value.
4. Without exceptions, use `message_template`, else the normalized `message`.
5. Normalize: replace UUIDs, hex runs of 8 or more, numbers, email addresses and IPv4 addresses with placeholders. Strip a content hash from bundle filenames (`main.3f9a1c2b.js` becomes `main.js`) and query strings.

`title` is `"{type}: {value}"` for the last exception, or `{type}` when it has no value, else the message, truncated to 200 characters. `culprit` is the function of the frame nearest the crash among in-app frames.

A stored issue keeps its `grouping_version`. A later version 2 must not move old issues.

### New issues per hour

The sender decides an event's fingerprint, so anyone with a project's key could open an issue per event: a row kept as long as the project keeps errors, a new-issue alert on every channel, and a list nobody can read. A project opens at most `--max-new-issues-per-hour` new issues in an hour of receipt, 1,000 by default. A deploy that breaks a busy app opens tens of new issues in its first hour, and a grouping that splits one error by a value it missed a few hundred, so a real app stays well below the default.

- An event that would open an issue past the cap, or start again an issue with no event left, is not stored. It is counted in `client_reports` as `davy_issue_cap` with category `error` on its UTC day, and the usage page counts it as rate limited. Its error opens an issue with its first event in a later hour.
- An event of an issue that has events is stored whatever the cap, so the issues a team already sees keep their counts, regressions and alerts. A duplicate or an event of a discarded issue takes no room.
- The SDK gets the `200` it gets for any event. The writer decides after the answer, and a `429` would make the SDK send again what the cap refuses again.
- The hour is the server's hour of receipt, as the sender sets the event's own time. The counts are in `issue_caps(project_id, hour, opened, dropped, per_hour)`, one row per project for the last hour it opened an issue or lost an event in, written in the transaction that stores the event: a batch that rolls back takes its counts back with it, and a restart keeps them. A clock that steps back by up to an hour counts in the hour the row has, and `project_status` and the notice name that hour's end. A row more than an hour ahead of the clock was written by a clock that stepped forward and back again, so the count starts again from none instead of holding the cap until the clock catches up.
- The first event the cap keeps out in an hour queues an `issue.cap` notice to the channels of the project and of all projects, with an `issue_cap` object of `per_hour` and `resets_at`, the start of the next hour in RFC 3339, and the Slack line `Reached the cap of 1000 new issues an hour: errors that would open another are not stored until <resets_at>`. It counts against the operator's lane of the outbox, so a sender who trips the cap every hour adds one row an hour, not one per event. Once its batch is stored the server warns once, `issues: project "api" reached the cap of 1000 new issues an hour, so errors that would open another are not stored until <resets_at>`, which lands in Davy's own project like any warning ([Self-monitoring](#self-monitoring)).
- `project_status` shows `issue_cap`, `{per_hour, opened, dropped, resets_at}` for the current hour, `null` in an hour the project opened no issue and lost no event, so an agent that finds no new issue can tell the cap from a quiet app.
- The cap is one for the server, not a project setting. It bounds what a sender with a key makes the server and its alert channels do; how much a project may send is what quotas and spike rates bound ([Quotas and spike protection](#quotas-and-spike-protection)).
- Migration 31 adds `issue_caps`. It starts empty, so a server that upgrades counts the hour it starts in from none, as the version before forgot the counts at every restart.

### Issue status

```rust
enum IssueStatus { Unresolved, Resolved { in_release: Option<String>, at: Timestamp }, Ignored }
```

A new event on a `Resolved` issue moves it back to `Unresolved` and sets `regressed_at`. An `Ignored` issue keeps counting but stays ignored.

### Storage (SQLite, WAL, one writer thread)

```sql
projects(id INTEGER PRIMARY KEY, slug TEXT UNIQUE NOT NULL, public_key TEXT UNIQUE NOT NULL, created_at INTEGER NOT NULL)
issues(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, grouping_version INTEGER NOT NULL, fingerprint TEXT NOT NULL,
       title TEXT NOT NULL, culprit TEXT, level TEXT NOT NULL, status TEXT NOT NULL, resolved_in_release TEXT,
       resolved_at INTEGER, regressed_at INTEGER, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
       event_count INTEGER NOT NULL, UNIQUE(project_id, grouping_version, fingerprint))
events(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL, issue_id INTEGER NOT NULL, event_id TEXT NOT NULL,
       timestamp INTEGER NOT NULL, received_at INTEGER NOT NULL, level TEXT NOT NULL, release TEXT, environment TEXT,
       trace_id TEXT, user_id TEXT, payload BLOB, UNIQUE(project_id, event_id))
latest_payloads(issue_id INTEGER PRIMARY KEY REFERENCES issues(id), event INTEGER NOT NULL, payload BLOB NOT NULL)
issue_hourly(issue_id INTEGER NOT NULL, hour INTEGER NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(issue_id, hour))
issue_tags(key TEXT NOT NULL, value TEXT NOT NULL, issue_id INTEGER NOT NULL, PRIMARY KEY(key, value, issue_id)) WITHOUT ROWID
issues_text USING fts5(title, culprit, content='issues', tokenize='trigram')
```

`issue_tags` and `issues_text` serve the filters of the web UI's issue list. Triggers keep both in step. Milestone 9's "Load check" says why.

- Timestamps are unix milliseconds.
- `payload` is the zstd-compressed event JSON. `events.payload` keeps it for the first 50 events of an issue, then for every 100th. The newest event keeps it too, so an issue always shows its latest event, but outside the sample its payload goes into `latest_payloads`, one row per issue that the next event replaces, and a newest event in the sample deletes the row. A payload written into the `events` row and cleared by the next event left a hole in a page SQLite had filled and moved past, so a hot issue took as much disk as if it kept every payload, see "Payloads of hot issues" below. The writer compresses the newest event of each issue once per transaction, not every event, so a burst costs no more than before. Always write the `events` row and bump the counters, so counts stay exact while disk stays bounded under a burst.
- A duplicate `event_id` in the same project is ignored (SDKs retry).
- The writer drains the queue in batches and commits each batch in one transaction. The transaction begins IMMEDIATE, taking the write lock before its first read: a CLI that writes from its own process, such as `davy resolve`, then makes the batch wait out the 5 s busy timeout. A deferred transaction that read first cannot wait for a lock it takes later, so SQLite failed the whole batch with `database is locked`.

### Migrations

Every command that opens the store with `store::open` runs the pending migrations first: `davy serve`, `davy connect`, `davy issues`, `davy event`, `davy context`, `davy resolve`, `davy feedback`, `davy logs --project`, the `davy monitor`, `davy channel` and `davy user` commands, and every `davy project` command but `list`. Some of them only read, and still migrate. `davy sql`, `davy project list` and `davy usage` open the database read-only: they never migrate it, and refuse one from an older Davy with a message to run `davy serve` once. `davy doctor` reads it the same way for its disk forecast, which then shows that message. `davy setup`, `davy systemd-unit` and `davy mcp-config` never open it. The migrations run only while no other process has the database open. An older server that kept running would write under the schema it knows: it would not fill a new column or table that newer code relies on.

- A connection in WAL mode holds a shared lock on the database file from its first read until it closes. `store::open` runs pending migrations on a connection in exclusive locking mode. Its first transaction takes an exclusive lock on the file and fails while any other connection is open, read-only ones and idle ones included. The migrations, and the schema statements before them, run only after the lock is held, so a refused attempt changes nothing.
- One Davy at a time tries, the one that holds a lock (`flock`) on `davy.sqlite.lock` beside the database. It holds that lock until it has migrated or given up. Two attempts at once each hold the shared lock the other waits for, so both fail. Without the lock file, eight processes of the same version that start at the same moment, such as `xargs -P8 davy issues`, failed each other for the whole 10 s: each attempt lasted about 130 ms, the pauses between them were shorter, and with eight openers out of step another attempt was always running. Eight threads that open an outdated store together, on an M2 Max while two full `cargo test` runs went on beside them (load average 7 to 15): without the lock file, 4 of 300 rounds failed and 2 of 150 more took over 4.5 s. With it, 350 rounds passed and the slowest took 0.53 s. `davy.sqlite.lock` is created with mode 0600 and never deleted, so every process locks the same file. It is not the database file, so closing it drops no lock SQLite holds.
- One attempt waits 100 ms for the lock on the database, not the 5 s busy timeout, which is enough for another Davy's read of `user_version`. A Davy that finds `davy.sqlite.lock` locked, or whose attempt fails, pauses for a random 10 to 110 ms, reads `user_version` again and tries again. When another one has migrated meanwhile, it opens the store without migrating. That read waits the busy timeout while another process migrates.
- `store::open` keeps trying for about 10 s. It checks the deadline between steps, so a read of `user_version` that starts just before can add up to the 5 s busy timeout while another process holds the database alone. Then it stops with an error that another process has the database open, and that an older Davy server must be stopped or restarted on this version. When the read of `user_version` still finds the database locked after 10 s, or another Davy still holds `davy.sqlite.lock`, the error says that another `davy` is probably migrating it.
- The first transaction is `BEGIN EXCLUSIVE`, not `BEGIN IMMEDIATE`. On a WAL file both take the exclusive lock when the WAL opens. On a fresh file, which is in rollback mode until the first migration switches it to WAL, `BEGIN EXCLUSIVE` takes the lock in one step. With two threads that each made one attempt on a fresh file at once, 100 rounds in a scratch `cargo test` on an M2 Max while other builds ran, at least one attempt failed in 6 rounds with `EXCLUSIVE` and in 43 with `IMMEDIATE`. The retries make both reach the same end.
- After the migrations the connection closes and the store opens again in normal locking mode, so the server and the CLI share the database as before.
- When no migration is pending, `store::open` takes no exclusive lock and does not open `davy.sqlite.lock`.
- The locks are POSIX locks, which belong to the process and the file. Closing any descriptor of `davy.sqlite` drops every lock the process holds on it, so Davy never opens the database file outside SQLite: no `File::open`, `fs::copy` or hash of it. Copy it with SQLite's backup, or stop the server first.
- `SCHEMA` in `store.rs` runs on every open, outside the lock, so it stays the schema of the first release. A new table or index is a migration.
- A connection that was opened but has not read yet holds no lock, so it does not stop a migration. Its first read waits for the migration as long as the busy timeout allows, then fails. The server opens its writer with `store::open`, which reads `user_version`, so a running server always holds a shared lock.

### Payloads of hot issues

SQLite appends new rows at the right edge of the `events` table and fills each page before it moves on. Until migration 19 the newest event of an issue kept its payload in its own row, marked with an empty zstd skippable frame, and the next event cleared it. The space cleared sat in a page that was already full and left behind, and SQLite reuses such space only when a row of that page grows again, which an event row never does. `auto_vacuum` returns only whole free pages. So an issue that keeps 150 payloads per 10,000 events took the disk of 10,000 payloads.

Three designs were measured with `examples/error_footprint.rs` on an M2 Max (Mac14,5, 32 GB, macOS 26), a release build, the Sentry Node 10 event in `e2e/fixtures/sentry-node-10/4.body` with a fresh event id and message per issue, and 10 issues of 10,000 events each, interleaved. A run ingests 14 days, then twice expires the oldest 7 and ingests 7 more, so the bytes per event are those of a store past its retention: the file's size over the events left. "Compacted" is the size after `VACUUM`. The shared dev machine had a load average of 15 to 25, so writer times differ by 10% or more between runs of one design.

| Design (`sim`, bare SQL) | Bytes per event, 1 event per transaction | Writer, µs per event | Bytes per event, 64 per transaction | Writer, µs per event |
|---|---|---|---|---|
| `current`: the newest payload in its `events` row, cleared | 2,168 | 162 | 570 | 19.4 |
| `table` (a): every kept payload in a `payloads` table keyed by event | 272 | 169 | 272 | 18.0 |
| `side` (b): the sample in `events`, the newest in `latest_payloads`, one row per issue | 270 | 97 | 270 | 16.0 |
| `autovacuum` (c): `current` with `auto_vacuum=INCREMENTAL` and `incremental_vacuum` after expiry | 2,171 | 169 | not run | not run |

Compacted, every design took 240 bytes per event, so (a) and (b) stay within 13% of the compacted size and `current` took 9 times it (derived from the table). (c) does not help, because the holes are inside pages that still hold rows. With 64 events per transaction `current` wastes less, because the writer compresses the newest payload of an issue once per transaction, so only one event in 64 per issue left a hole. Cold issues, 5,000 issues of 20 events at 64 per transaction, every payload kept: `current` 2,177 bytes per event, (a) 2,306, (b) 2,177. (a) costs a second row and an index entry for every kept payload, 130 bytes per event here (measured). (b) adds nothing per event and writes one row per issue per transaction.

(b) is what Davy does. The same harness through the real writer (`store`), before and after, 10 issues of 10,000 events:

| Run | Bytes per event | Writer, µs per event |
|---|---|---|
| before, 1 event per transaction | 2,169 | 365 |
| after, 1 event per transaction | 271 | 350 |
| before, 64 per transaction | 573 | 64.0 |
| after, 64 per transaction | 271 | 59.9 |

After the change the store compacts to 241 bytes per event. At 1 event per transaction the writer time is mostly the commit's fsync, and another run after the change took 182 to 197 µs. Cold issues, 5,000 issues of 26 events at 64 per transaction: 2,228 bytes per event before and after, 104 and 97 µs (measured).

Reads pay for the second table. `reads` times each query 50 times per round, in turns over the store written before and the one written after, and prints the median of 15 rounds: the newest stored payload of an issue (`issues::stored_payload`, used by the issue page, `davy event` and `issue_context`) went from 5.4 to 8.1 µs, and a page of 50 events with their `stored` flags from 25.1 to 28.3 µs. Over 5,000 issues of 26 events, where no issue has a row in `latest_payloads`, the payload went from 6.1 to 8.4 µs and the page from 32.9 to 35.6 µs. About 3 µs per call, on calls made once per page view or tool call. Part of it is the layout: the old query on the new store takes 6.8 to 7.1 µs, because the newest event in `events` no longer has a payload and the query walks back to the last sampled one. `prepare_cached` and a `UNION` of the two tables were slower.

The `sql` tool sees the same tables: `events.payload` holds the sample, `latest_payloads.payload` an issue's newest, and the tool's description and `NOTES` say how to read both.

Retention deletes an issue's `latest_payloads` row when its event expires. The work bound of a sweep counts that row's payload as the event's own, read by the row's key.

Migration 19 creates `latest_payloads` and moves into it each payload with the mark, found with one index lookup per issue on the issue's newest event, then clears it in `events`. `error_footprint upgrade` timed it on a store from `store` with 100,000 issues added by SQL, each with two events and a marked 2 KB payload on the newest. Over the 100,010 issues it took 3.3 to 4.0 s in two runs, and the file grew from 465 MB to 670 MB, because the payloads are written again and the space they leave in `events` is the same kind of hole as before. SQLite writes them to the write-ahead log first, so the upgrade needs free disk of about twice the size of the marked payloads, at most one per issue, 400 MB in that run, or it fails and rolls back. Space an existing store lost stays lost until retention empties those old pages, or until an offline `VACUUM`, which needs the server stopped and free disk the size of the store. Going back to an older Davy means restoring the backup taken before the upgrade. An older server that kept running would go on writing marked payloads into `events`, where they stay, and its retention would hit the new table's foreign key, which is why the migration waits for it to stop (see "Migrations").

### CLI

- `davy serve --data <dir> --listen <addr> --public-url <url>`
- `davy project create <slug> --data <dir> --public-url <url>` prints the DSN `http(s)://{public_key}@{host}/{project_id}`.
- `davy project remove <slug> --data <dir> [--yes]` removes a project with its data, see [Removing a project](#removing-a-project).
- `davy issues --data <dir> [--project <slug>] [--discarded] [--json]` lists issues, newest `last_seen` first, with id, status, count, title, culprit. The text view writes `(discarded)` after the status of a discarded issue, `--json` gives `discarded_at`, null when it is not discarded, and `--discarded` lists only discarded issues.
- `davy event <issue_id> --data <dir>` prints the latest stored payload as JSON.

### Done means

- Unit tests parse every fixture in `e2e/fixtures/` and assert the exact item kinds and the exception type and value.
- Grouping tests assert literal values: two events that differ only in a number or a UUID in the message land in one issue, and different exception types land in two.
- `e2e/run.sh` builds the binary, starts `davy serve` on a free port in a temp data dir under `.scratch/`, creates a project, runs a Node script against it with `@sentry/node` 7 and 10 (two captures of the same error and one different error per SDK), and asserts with `davy issues --json` that there are exactly the expected issues and counts. It stops the server at the end.

### Known follow-ups

- A single bad event in an envelope fails the whole request with 400. Relay drops only the bad item. Decide when the first real case shows up.

## Milestone 3: logs

Four wire formats come in. One `LogRecord` shape goes out to one store. Each source is an adapter: a pure function from bytes to records, unit-tested on captured fixtures, except Vercel's, which no drain has been captured for yet and which is tested on the examples of Vercel's reference. The HTTP layer does auth, size caps and decompression the same way for all of them.

### Wire protocol (what we accept)

| Source | Route | Auth | Body | Success |
|---|---|---|---|---|
| Logtail (`@logtail/node`, `@logtail/pino`, Vector, Fluent Bit) | `POST /` | `Authorization: Bearer <public_key>` | msgpack, JSON or NDJSON | `202`, empty body |
| OTLP/HTTP logs | `POST /v1/logs` | `Authorization: Bearer <public_key>` | protobuf (`application/x-protobuf`) or JSON (`application/json`) | `200`, empty `ExportLogsServiceResponse` in the request's encoding and content type |
| Sentry `log` item | the existing envelope route | the existing Sentry key rules | `{"items":[...]}` inside an envelope | the existing `200 {"id":...}` |
| Vercel Log Drain, custom endpoint | `POST /vercel/logs` | `Authorization: Bearer <public_key>` as a custom header, plus `x-vercel-signature` for a project with a drain secret | JSON or NDJSON | `200`, empty body |

- The bearer token is the project's `public_key`, so one DSN key also works as a Logtail source token and an OTLP header (`OTEL_EXPORTER_OTLP_HEADERS=Authorization=Bearer <key>`). The token alone picks the project.
- All four use the existing `Content-Encoding` handling and the 20 MiB / 64 MiB caps and the memory budget. The token is checked before decompression, and so is a Vercel drain signature, which covers the body as sent.
- Errors. `401` missing token, `403` unknown token, `413` too large, `429` with `Retry-After: 1` when the log queue is full. An undecodable Logtail body is `406` (what Better Stack answers). An undecodable OTLP body is `400` with a `google.rpc.Status` in the request's encoding. An OTLP content type other than protobuf or JSON is `415`. An undecodable Vercel body is `400`, since Vercel documents no status for it. A missing, malformed or wrong `x-vercel-signature` to a project with a drain secret is `403`, the status of Vercel's sample endpoint.
- Lenient on fields here too. A record that is not an object is skipped. A field of the wrong type falls back to a default. A batch never fails because of one record.

### Data shape

```rust
pub struct LogRecord {
    pub project_id: i64,
    pub timestamp: i64,          // unix nanoseconds; logs need sub-millisecond order inside a burst
    pub observed_at: i64,        // unix nanoseconds, when Davy received it
    pub source: LogSource,       // Logtail | Otlp | Sentry | Vercel
    pub level: LogLevel,         // Trace < Debug < Info < Warn < Error < Fatal, stored as 1..=6
    pub level_unknown: bool,     // no level, or one not understood; in flight only, never stored
    pub message: String,
    pub service: Option<String>,
    pub trace_id: Option<String>, // 32 lowercase hex, None when empty or all zeros
    pub span_id: Option<String>,  // 16 lowercase hex
    pub attributes: serde_json::Map<String, serde_json::Value>,
}
```

### Log levels

One level table for every source (`LogLevel::parse`). Logs default to `Info`, unlike error events.

| Input | Level |
|---|---|
| number (pino): ≤10, ≤20, ≤30, ≤40, ≤50, above | Trace, Debug, Info, Warn, Error, Fatal |
| a string that is a finite number, such as `"30"` or `"50.0"` | as the same number |
| OTLP `severity_number` 1-4, 5-8, 9-12, 13-16, 17-20, 21-24 | Trace, Debug, Info, Warn, Error, Fatal |
| string, case-insensitive: `trace`, `t`; `debug`, `d`; `info`, `information`, `notice`, `log`, `i`; `warn`, `warning`, `w`; `error`, `err`, `severe`, `fault`, `failure`, `exception`, `e`; `fatal`, `critical`, `crit`, `alert`, `emerg`, `emergency`, `panic`, `f` | in that order |
| OTLP `severity_number` 0 | parse `severity_text` |
| anything else, or no level | Info, marked not understood |

Before a string is looked up, whitespace and the characters `[ ] ( ) < > :` around it are trimmed and only the text after its last `.` is kept, so `[error]`, `error:`, ` WARN ` and `Level.ERROR` are read as their level. A level that was missing or not understood is stored as Info and counts as Info everywhere, but the record carries `level_unknown` while it is in flight: a drop rule of `--level` never matches such a line (see [Drop rules](#drop-rules)), as nobody can tell it is not an error. The flag is not stored.

One timestamp function for every source. A number below 1e11 is seconds (fractions allowed), below 1e14 milliseconds, below 1e17 microseconds, else nanoseconds. Fractional numbers are rounded to the microsecond, because an f64 holds about 16 significant digits and the nanosecond digits of a seconds value are noise. A string is RFC 3339, with a naive `YYYY-MM-DDTHH:MM:SS[.f]` or a bare date read as UTC. A msgpack timestamp extension (type -1, 4, 8 or 12 bytes) is decoded per the msgpack spec, which allows at most 999,999,999 nanoseconds. `@logtail/pino` sends `dt` as an RFC 3339 string (captured fixture), but other msgpack shippers may encode a date natively. Anything else, or a time older than its project's log retention or more than 24 h in the future, becomes `observed_at`, and the original value is kept in the attribute `davy.original_timestamp`.

### Adapters

**Logtail.** Content type `application/msgpack` or `application/x-msgpack`, `application/json`, `application/x-ndjson` or `application/ndjson`. Without a content type, a body whose first non-space byte is `[` or `{` is JSON or NDJSON, else msgpack. The body is an array of records, one record, or one record per line. An NDJSON line that is JSON but not a record is skipped like any bad record. A msgpack body holds exactly one value, so bytes after it are a `406`, and it nests at most 129 levels, as JSON does. In each record `dt` is the timestamp, `message` the message (a non-string is written as compact JSON), `level` the level. `service`, `trace_id` and `span_id` are lifted out when they are strings, the ids only when they are valid hex. Every other key stays in `attributes` as it came, nested objects included. Decode msgpack with `rmpv`.

**OTLP.** Use the `opentelemetry-proto` message types (prost) for protobuf. Check its serde JSON against a real exporter capture first. OTLP JSON writes trace and span ids as hex, not base64, 64-bit integers as strings or numbers, and enums as integers. If the crate gets any of that wrong, parse the JSON by hand. Mapping:

- resource attribute `service.name` becomes `service`. Other resource attributes go into `attributes` as `resource.<key>`. A non-empty scope name goes in as `otel.scope.name`, a non-empty `event_name` as `otel.event_name`.
- the timestamp is `time_unix_nano`, else `observed_time_unix_nano`, else `observed_at`.
- a string `body` is the message. Any other body is written as compact JSON.
- `AnyValue` converts to JSON as string, bool, integer, float, array, object (from a kvlist), and base64 string (from bytes).

**Sentry `log` item.** `ItemKind::Log` moves from `Drop` to a new `Disposition::StoreLogs`. The item header has `item_count` and `content_type: application/vnd.sentry.items.log+json` but no `length`, so the payload runs to the end of its line. The payload is `{"version":2,"items":[{"timestamp": <float seconds>, "trace_id", "span_id"?, "level", "body", "severity_number"?, "attributes": {"<key>": {"value": ..., "type": ...}}}]}`. Attributes are flattened to `<key>: value`. `service.name`, when present, becomes `service`. An envelope with only log items still answers `200 {"id": ...}`. A log item that does not parse is skipped and the rest of the envelope is stored, as with other unknown items.

**Vercel Log Drains.** The body of a custom drain endpoint (<https://vercel.com/docs/drains/reference/logs>): a JSON array of records, one record, or one record per line (NDJSON). The content type does not matter: a body that is not one JSON value is read as NDJSON, and a record that is not an object is skipped, as for Logtail. Mapping:

- `timestamp`, unix milliseconds, is the timestamp, through the one timestamp function.
- `level` (`info`, `warning`, `error`, `fatal`) through the level table, so `warning` is Warn.
- `message` is the message. Vercel cuts it at 256 KB and Davy at 64 KiB, as for every source.
- `projectName` becomes `service`, or `projectId` when there is no name. `projectId` stays an attribute too, since the Vercel API takes it.
- `traceId` and `spanId` become `trace_id` and `span_id` when they are valid hex. Older drains also send `trace.id` and `span.id` with the same values: they are read when `traceId` is missing and dropped when they hold the id already lifted.
- Every other key stays in `attributes` under Vercel's own name, nested `proxy` object included, so the drain reference is the attribute reference: `attributes.statusCode:500`, `attributes.source:lambda`, `attributes.proxy.clientIp`. `clientIp` is scrubbed like any IP ("Server-side data scrubbing").
- Vercel's `id` stays an attribute and is not used to drop duplicates. No log source is deduplicated, so a batch that Davy stored and Vercel sends again, after a lost answer or a timeout, is stored twice.

No drain has been captured yet. The adapter and the route follow Vercel's documented schema and signing and have not been checked against a live drain, and its tests use the two example records of Vercel's reference verbatim, as JSON and as NDJSON.

**Vercel drain signatures.** Vercel signs each drain request: `x-vercel-signature` is the hex HMAC-SHA1 of the body under the drain's signature verification secret. A project can keep the drain secret, and then a request to `/vercel/logs` for it needs both the key and a valid signature. That is all the secret proves: a log with source `vercel` in such a project came in a request signed with the secret, or in a replay of one, since the signature covers only the body and holds no time. It does not close the project to anyone else with the key. The key is in every DSN of the project, and it still writes logs through `/` and `/v1/logs` and events through the envelope routes, signed or not. So each drain should get a Davy project of its own, whose key lives only in the drain's custom header. Whether a project with a drain secret should refuse the other log routes is open.

- `davy project vercel <slug> --data <dir> --secret-stdin` stores the secret in `projects.vercel_secret` (migration 21, which gives an existing store the column empty, so no project needs a signature until one is set), `--no-secret` clears it, and the command alone prints `{"project":...,"signature_required":...}`. The secret comes in on standard input, never as an argument, so it stays out of `ps` and shell history. It is one line of at most 1,024 bytes without control characters, read without the spaces and line breaks around it, and an empty one is refused. No output, error or log holds it, and the SQL tool reads the column as NULL, as it does `channels.secret`.
- It is stored as Vercel shows it, not hashed, because checking an HMAC needs the key, as for the signing secret of an alert channel.
- The server reads it per request, after the key and before the body, so a change applies to the next request with no restart. A missing or malformed header (not 40 hex digits) is a `403` before the body is read. The HMAC is checked once the body is read and before it is decompressed or parsed, in constant time.
- The signature covers the body exactly as sent, as in Vercel's sample endpoint, which hashes the raw request body. Vercel does not document compressed deliveries. A body with a `Content-Encoding` is decompressed under the usual caps only after its bytes as sent match, and a body signed in its decompressed form is a `403`.
- A project without a secret takes drain requests with the key alone and ignores the header. Vercel tests the endpoint when a drain is created, and its docs do not say whether that test is signed. The secret can be set in Davy before the drain is created, since Vercel shows it in the form; if the creation test then gets `403`, it was unsigned, and clearing the secret, creating the drain and setting the secret again is the way through.

### Storage (Tantivy, one index per UTC day)

- `data/logs/YYYY-MM-DD/` is one Tantivy index for the UTC day of `timestamp`. Docstore compressed with zstd, as in the benchmark.
- Fields: `project` u64 indexed and fast. `ts` i64 indexed, fast and stored. `observed` i64 stored. `level` u64 indexed, fast and stored, so `--level warn` is a range query. `source` u64 stored. `service`, `trace_id` and `span_id` raw strings, indexed and stored. `message` text, stored. `attributes` a JSON field, indexed with the default tokenizer and stored, so `attributes.user_id:42` works. `values` text, not stored, holds every string and number in `attributes` at any depth. A bare word in a JSON default field matches only the root path, which no attribute has, so without `values` a request ID in `attributes.req.id` was found only by its path. Day indexes created before `values` existed keep their schema, and the writer and search look the field up per day. `pattern` u64 indexed and stored, the id of the record's pattern ("Log patterns"); a day created before it has none.
- The JSON field stays. On 1M synthetic rows it took 0.48× the raw NDJSON size, under the 1.0× bar set before measuring, so the flat text variant was not measured. Numbers in `docs/storage-benchmark.md`, section "Logs ingest".
- One log writer thread owns the open `IndexWriter`s (at most 3 days open, least recently written one closed first, a day idle for 10 minutes closed). It reads batches of `LogRecord` from a queue bounded at 50k rows and 128 MiB of heap, counted in records rather than batches because one batch holds one record or thousands and memory follows the records. A record's heap is priced by `heap::of_record`: the record, its text and its attribute tree with the allocator's slack, so 50k records of 1 MiB each, or of a thousand empty attributes each, cannot fill memory. A batch holds its share from the moment it is queued until the writer has indexed it, not only while it waits. A full queue is the `429`. A batch larger than the whole queue is `413`, because it would never fit. A bound of 256 batches let 1M rows in batches of 1000 push RSS to 828 MB (measured). Each writer uses 1 indexing thread and a 64 MB heap (1 thread was faster in the benchmark). The drop rules judge a batch in the order it came, then the writer takes it day by day: the days it has open first, then the others oldest first, the records of each day in their order. A day costs a commit and a wait for its merges to close, so a batch taken in order whose records went round 4 days, as a client flushing a buffer of old days does, closed and reopened a day per record, in 0.5.0: 2,000 records round 4 days in one batch held the writer 161 s on an Apple M2 Max (measured with a throwaway probe, 161 and 163 s in two runs). Taken by day, a batch opens each of its days at most once, and the same batch takes 0.4 s there and 0.49 s on 2 Linux CPUs. A day that cannot be opened, or closed to make room, loses its own records and reports its error; the other days' records are written. Tantivy's `IndexWriter` takes up to 10,000 documents into a channel before its indexing thread, whatever they weigh, and a commit is the one call that waits for it to empty, so 3 open days of records of 64 KiB could hold about 1.9 GB there. The writer commits before the next record once the records it handed to its open days since their last commit, the last 10,000 of each day, weigh 128 MiB by `heap::of_record` (`COMMIT_AT_HEAP` in `src/logs/store.rs`). Records of a few kilobytes never reach that and commit once a second.
- The writer commits every second when anything changed, and at once when 100k documents are uncommitted. It commits everything on shutdown.
- A failed `add_document` or commit drops that day's `IndexWriter`, and the next write opens a fresh one. Tantivy does not restart its indexing worker after a failed commit, so the next 10k documents would block the writer thread forever and ingest would answer `429` from then on (reproduced in `store_recovers_when_a_day_index_breaks`). The cost is that the uncommitted documents of that day, at most about one second, are lost and logged.
- The HTTP handler answers once the batch is queued, not once it is committed. Error events wait for their commit because they are few and each matters. Logs come in bulk and the shippers retry on failure only. The cost is that a crash loses at most about one second of accepted logs, and a log shows up in search within about one second.
- Retention: `davy serve --log-retention-days <n>`, default 30, from 1 to 36,500 (100 years, past that the nanosecond cutoff overflows), and a project can keep its logs for a number of days of its own. At start and every minute the writer renames day directories older than every retention into `data/logs/.trash/` and removes them. It touches only real directories whose name is the canonical `YYYY-MM-DD` of a date, never a symlink, and empties `.trash` only when it is a real directory, and only of real directories named `YYYY-MM-DD-<digits>`, the names it gives them. Anything else there stays and is reported on stderr. Search and the writer take the same days: a symlink or a file in a day's place, or a directory with another name for a date, such as `+002026-01-05` or a year of six digits, is neither searched nor written. A log of such a day is dropped with an error, like a log of any day that cannot be opened, while the batch's logs of other days are written. Retention reports each one on stderr once, and again if it comes back after it was moved away, with the path quoted and escaped so a name cannot forge a line of the log, and `davy doctor` warns about it. Following a link would let a deletion leave `data/logs`, and a second name for one day would split its logs. "Retention per project" says how a project with a shorter or longer retention is cut out of a day.
- Closed days older than `--hot-days`, 7 by default, turn into compressed cold files, searched the same: see "Cold tier".

### Search

```rust
pub struct LogQuery { pub project: Option<i64>, pub since: i64, pub until: i64,
                      pub min_level: Option<LogLevel>, pub text: Option<String>,
                      pub pattern: Option<u64>, pub limit: usize, pub skip: usize }
pub fn search(data: &Path, q: &LogQuery) -> anyhow::Result<Vec<LogHit>>   // newest first
```

- Opens only the day indexes that overlap `since..until`, newest first, sorts by the `ts` fast field and stops once it has `limit` hits.
- Keeps each day it opened open for the next search (`logs/days.rs`). Opening a day costs about 1 ms, so a rare needle over 90 days took 86 to 101 ms before and 2.3 to 6.0 ms after (measured, `docs/storage-benchmark.md`). A day is reopened when the size, mtime or inode of its `meta.json` changed, because every commit replaces that file, so only today's day reopens. At most 400 days stay open, least recently searched closed first, so the memory maps stay well under Linux's 65,530 per process. Each segment caches 8 decompressed doc store blocks instead of Tantivy's 100. Retention drops a day from the cache before it moves the directory to the trash.
- `text` goes through Tantivy's `QueryParser` with `message` and `values` as default fields, or `message` and `attributes` in a day without `values`. So `timeout`, `r-3fa9c2d1`, `"connection reset"`, boolean queries such as `timeout AND db` and `attributes.user_id:42` all work. A parse error is shown to the user, not a panic. A group that only excludes means everything but what it excludes, as a reader means it: Tantivy reads `timeout AND NOT db` as `+timeout +(-db)` and matches nothing with a group of exclusions alone, so `logs/text_query.rs` rewrites the parsed query before Tantivy builds it. A required group hands its exclusions to the group around it, so that query runs as `timeout -db`, the same as `timeout NOT db`, and any other such group, as in `timeout OR NOT db`, gets `*` beside its exclusions. A query of exclusions alone, such as `NOT service:noisy` or `-service:noisy`, gets `*` as well and is accepted, since the time window of the search bounds it. Hot days, cold blocks and pattern examples parse through the same function. A group that still only excludes, because Tantivy dropped its other terms for holding no word, as in `a AND (NOT b "!!")`, is refused with an error instead of matching nothing.
- Tantivy's query grammar recurses once per opening parenthesis and once per `NOT` before a term, on the stack of the thread that parses, and a deep enough query overflowed it and aborted the process: about 300 levels in a debug build and 1,800 in a release build on the 2 MiB stack of a blocking task. So `logs/text_query.rs` refuses a query with more than 64 opening parentheses and `NOT`s together, counted wherever they stand, before the grammar reads it, for logs and spans alike. It counts every one rather than the depth, because a depth count would have to read phrases, regexes and escapes exactly as the grammar does, or a `)` inside a phrase would hide a level. A search stored before the limit fails the same way when the savings view reads it again. The web UI and the MCP tools also refuse a query of more than 1,000 characters.
- The CLI reads the indexes from its own process while the server writes. The writer's segment cleanup can delete a file just as the CLI opens it. Retry the search once on a missing-file error. The MCP server in milestone 4 runs inside the server process and avoids this.

### CLI

`davy logs --data <dir> [--project <slug>] [--since 1h|30m|2d|<RFC 3339>] [--until ...] [--level warn] [--pattern <id>] [--limit 100] [--json] [query]`

`davy logs --patterns` prints the top patterns of the window instead ("Log patterns").

- Defaults: `--since 24h`, `--limit 100`.
- Text output prints the newest `limit` hits oldest first, like `tail`: `2026-11-20T10:00:00.123Z WARN api message key=value ...`.
- `--json` prints one JSON object per line.

### Also in this milestone

Logs make the two load follow-ups from milestone 2 hot, so both land now.

- Project keys live in memory (`HashMap<public_key, project_id>` behind an `RwLock`) as a cache of known keys. A miss is one indexed SQLite lookup, and a hit is cached. A miss is not rate-limited, because a project created a moment ago must work at once and an unknown key costs one primary-key lookup. The Sentry routes use it too.
- Decompression and parsing run in `spawn_blocking` for every ingest route.

### Done means

- Fixtures captured from real clients with synthetic data into `e2e/fixtures/`, by extending `e2e/capture.mjs`. They are `logtail-pino` (`@logtail/pino`), `sentry-node-10-logs` (`@sentry/node` 10 with `enableLogs: true` and `Sentry.logger.*`), `otlp-proto` and `otlp-json` (the OpenTelemetry JS log exporters).
- Unit tests assert literal values. Each adapter parses its fixture into exact records. Every row of the level table and every timestamp form gets a case, the msgpack timestamp extension included. A Logtail batch with one bad record keeps the others.
- A store test writes three days of synthetic records and asserts exact hits and order for each of project, level, text, attribute query and time range. Retention then removes the oldest day.
- `e2e/run.sh` also sends logs through `@logtail/pino`, Sentry `logger.*` and both OTLP exporters, polls `davy logs` until all 10 records are searchable, and asserts with `davy logs --json` the exact message, level, service and one attribute per source, plus a trace id where the client sets one. A wrong bearer token gets 403. It then posts a Vercel drain batch with `curl`: with the project key alone before the project has a drain secret, then refused with 403 unsigned and wrongly signed, then signed with the secret, and asserts both records, the trace id, the scrubbed client address and a search by attribute.
- A load script sends 1M synthetic Logtail records in msgpack batches of 1000. Report rows per second and disk over raw size, with what limits them. It is a number to explain, not a gate.
- `cargo test` passes and `cargo clippy --all-targets -- -D warnings` is clean.

## Milestone 4: MCP and CLI for agents

A coding agent should get from "there is an error" to a fix without a human copying stack traces. It needs to read everything Davy stores, see one issue with everything around it, and say "fixed" in a way that reopens the issue if the error comes back after the fix ships.

### Transport and auth

- MCP over Streamable HTTP at `/mcp` inside `davy serve`, stateless, JSON responses (rmcp `legacy_session_mode = false`, `json_response = true`). In-process, so `mark_fixed` goes through the writer thread and log search never races segment cleanup. One port for ingest and agents. No stdio server: an agent on the same machine connects to `127.0.0.1`.
- `DAVY_TOKEN=<secret> davy serve`, at least 32 characters. There is no command line flag, because arguments show up in `ps` and shell history. `/mcp` takes `Authorization: Bearer <secret>`, the admin token or an agent token of its own, whose level decides which tools it reaches (see [Agent tokens](#agent-tokens)). Without a configured admin token `/mcp` takes agent tokens alone, and answers `401` to anything else. A project's ingest key is never accepted on `/mcp`, because it ships inside browser bundles.
- The token is compared as a blake3 hash, so the comparison takes the same time for every wrong token.
- Allowed `Host` values are loopback and the host of `--public-url`, against DNS rebinding, each name also with one trailing dot, as the web UI takes it. A request with an `Origin` must come from loopback or the public URL's own origin, an IPv6 address in brackets, so another site's page gets `403` even before the token is checked.

### Tools

| Tool | Input | Output |
|---|---|---|
| `schema` | none | The `CREATE TABLE` statements of the SQLite tables, what the columns mean, and the log query syntax. |
| `sql` | `query` | `{columns, rows, truncated}`. One read-only statement. |
| `search_logs` | `query?`, `project?`, `since?`, `until?`, `level?`, `pattern?`, `limit?` | Hits as `davy logs --json` prints them, oldest first. When more match than `limit`, the newest win. |
| `count_logs` | `query?`, `project?`, `since?`, `until?`, `level?`, `pattern?`, `by?`, `top?`, `per_bucket?` | `{total, step, buckets}` as `davy logs --count --json` prints it. At most 200 buckets of a round width, and only those with logs, as `[start, count]`. With `by`, also the `top` values of that field with their counts, `other`, `missing` and `distinct`, see [Aggregations over logs](#aggregations-over-logs). |
| `log_patterns` | `project?`, `since?`, `until?`, `level?`, `limit?` | The patterns with the most bytes, as "Log patterns" says: id, template, example, records, bytes, share, levels and services. `since` defaults to `24h`, `limit` to 20, at most 100. |
| `connect_project` | `slug`, `sdk?` | Existing project DSN, SDK instructions and test command. New projects require local CLI access. |
| `project_status` | `slug` | Event count, last event time (ms), issue count, last log time (ns), `retention`: the days of logs and errors the project keeps, `issue_cap`: what the cap on new issues did this hour, and `davy`: Davy's own warnings, errors and crashes of the last 24 hours (see "Self-monitoring"). |
| `set_retention` | `project`, `logs_days?`, `errors_days?` | What the project keeps now, as `retention` in `project_status`. A setting is 1 to 36,500 days or `"default"`, and may only keep data longer, unless a person unlocked destructive changes for the token. |
| `usage` | `project?`, `since?`, `what_if?`, `view?`, `top?` | What each project sent and when the disk fills: `disk`, `davy`, `growth_per_day` of all logs together, `longest_log_days` and `shortest_log_days`, `forecast`, `projects` with records and bytes accepted per signal over the window and per day and `logs_stored`, records and raw bytes of the logs stored by index day, and `logs_filtered`, those live drop rules dropped by day of receipt, and `limits`, the project's daily quotas against today's use, its spike rate and today's refusals, and `no_forecast` or `disk_error` when there is none. Sizes as `4.1 GB`. See "Usage and disk forecast". `view` `savings` answers with where logs and errors could take less instead, at most `top` entries of each kind; see "Savings". |
| `drop_rules` | `project?` | `{rules, note}`: the drop rules in force, in the order the log writer tries them, as `davy drop list` shows them with sizes as strings, a shadow rule with `make_live`, the command a person runs to make it live. |
| `drop_rule_shadow` | `project`, exactly one of `pattern`, `level`, `message`, then `service?`, `keep?` | `{rule, note}`: the shadow rule added, or the equal one the project has. No field makes it live. Refused on Davy's own project and for a level rule of warn or above. |
| `drop_rule_remove` | `project`, `rule_id` | `{removed}`. Only a shadow rule an agent added; its counts go with it. |
| `drop_rule_live` | `project`, `rule_id` | `{rule, note}`: the rule, live now and a person's. Only for a token a person unlocked for destructive changes, see [Agent tokens](#agent-tokens). |
| `ledger` | `actor?`, `before?`, `limit?` | `{rows, next_before}`: what agents and people changed through Davy, newest first, see [Ledger](#ledger). |
| `release_health` | `project?`, `since?` | Per release and environment, newest first, at most 50: `sessions`, `errored`, `crashed`, `abnormal`, `crash_free_sessions`, `users`, `crashed_users`, `crash_free_users`, `first_hour`, `last_hour`. `since` defaults to `7d`. |
| `issue_context` | `issue_id` | The issue, its latest event made compact, its recent events and releases, and the logs around the latest event. |
| `mark_fixed` | `issue_id`, `release?` | A sentence that says which release the fix is expected in. |
| `submit_feedback` | `tried`, `happened`, `fix?` | A sentence that says the feedback is stored. |

**`sql`** opens its own read-only connection per call (`SQLITE_OPEN_READ_ONLY`, `PRAGMA query_only`). Like every read path, it neither creates nor upgrades the database: a data directory without `davy.sqlite`, or with one whose `user_version` is older than this build's migrations, is an error that says to run `davy serve`, and one from a newer Davy is refused with the same error a writer gives (`store::refuse_newer`). A read-only open of a WAL database creates its `-wal` and `-shm` files when they are missing, as the reader's user, and leaves them. When both are missing, so no connection has the database open, and the reader may not write the directory, as on a read-only mount, SQLite cannot create `-shm` and the read fails with an error that says so and asks to copy the data directory or read as a user who may write it. Davy never opens the database with `immutable=1`, which would read it there: nothing stops a server, perhaps as another user or through another mount, from opening it a moment later, and an immutable reader then mixes old and new pages without an error. The path is opened as a path, not a URI, so any path SQLite opens works, `//` at its start included. The connection prepares exactly one statement, and runs it under an authorizer that allows only reads and function calls. `stmt.readonly()` is not enough, because SQLite counts `ATTACH` and `PRAGMA query_only=0` as read-only. At most 500 rows. A text cell over 4000 characters is cut and ends in `…[cut]`. A string or blob over 16 MiB is an error, so one query cannot take a gigabyte. A blob cell is `{"blob_bytes": n}`. The function `payload_json(payload)` decompresses an event payload to JSON text, so `json_extract(payload_json(payload), '$.request.url')` works. A query is interrupted after 5 s. A bad query is a tool error with SQLite's message, not a protocol error.

**`issue_context`** returns:

- `issue`: id, project slug, title, culprit, level, status, `event_count`, `first_seen`, `last_seen`, `resolved_in_release`, `regressed_at`, `discarded_at` (null when it is not discarded; `last_seen` stops at the mark while the error goes on). Times are RFC 3339.
- `latest_event`: from the newest stored payload. `event_id`, `timestamp`, `release`, `environment`, `platform`, `message`, `exceptions` (oldest first, each with type, value and at most the 30 frames nearest the crash; a frame keeps `filename`, `function`, `lineno`, `colno`, `in_app`, and for in-app frames `context_line`, `pre_context`, `post_context`), the last 20 `breadcrumbs`, `tags`, `user`, `request` (method, url), and the names and versions from `contexts.runtime`, `contexts.os` and `contexts.browser`. Everything else in the payload (SDK integrations, module lists, device memory) is dropped, because it costs tokens and rarely helps.
- `recent_events`: the last 10 events with `event_id`, `timestamp`, `release`, `environment`.
- `releases`: each release this issue was seen in, with its event count and last time.
- `logs`: with a trace id on the latest event, up to 50 logs of that trace within an hour of it. Otherwise up to 30 logs of the project from 60 s before to 10 s after it.
- `feedback`: the newest 10 things users wrote about the issue's events, each with `received_at`, `message`, `name`, `email`, `url` and `event_id`.

The compaction is a pure function from payload JSON to the `latest_event` value, tested on captured fixtures.

**`mark_fixed`** resolves the issue in a release:

- With `release`, the fix ships in that release.
- Without it, the fix ships in any release first seen after now.

### Regression rule

```rust
enum IssueStatus { Unresolved, Resolved { in_release: Option<String>, at: Timestamp }, Ignored }
impl IssueStatus { fn on_event(&mut self, release: Option<(&str, Timestamp /* release first seen */)>, at: Timestamp) -> Option<Timestamp> }
```

A new event on a `Resolved` issue reopens it (sets `regressed_at`) when:

- the event has no release, because Davy cannot tell whether it runs the fix, or
- its release is `in_release`, or
- its release was first seen after the issue was resolved.

An event from an older release still counts but does not reopen the issue, so a server that has not been redeployed yet does not undo the fix. `Ignored` keeps counting and stays ignored, as before.

A new table holds when each release was first seen:

```sql
releases(project_id INTEGER NOT NULL, version TEXT NOT NULL, first_seen INTEGER NOT NULL, PRIMARY KEY(project_id, version))
```

The writer inserts a row for each event with a release it has not seen. Schema changes from now on go through `PRAGMA user_version`. A store whose version is above the migrations a binary knows was migrated by a newer Davy, and is refused before anything changes, with a message that names that release and the backup taken before the upgrade: an older binary ignores the tables and columns it does not know, and with per-project retention that deletes data. Builds from before this check opened such a store. Version 1 creates `releases` and fills it from the existing `events` once, so an old data directory keeps the right first-seen times.

### Writer

The writer queue carries a job, either an ingest batch or a resolve. `mark_fixed` waits for the commit, like ingest. A resolve of an unknown issue is an error the tool returns to the agent.

### CLI

The same library functions back three commands, for agents that run shell commands instead of MCP:

- `davy sql --data <dir> <query>` prints a header and tab-separated rows, or with `--json` the same object the tool returns. `davy sql schema` prints what the `schema` tool returns.
- `davy context --data <dir> <issue_id>` prints `issue_context` as JSON, with its `trace` (see "MCP tools" under "Traces").
- `davy resolve --data <dir> <issue_id> [--release <r>]` resolves from its own process. SQLite's locking orders it with the server's writer.

`--since` and `--until` parsing moves from `main.rs` into `time.rs`, so `search_logs` and `davy logs` read the same forms.

### Done means

- Unit tests with literal values: `on_event` for every row of the regression rule; `sql` returns exact rows, refuses a write, refuses two statements, cuts at 500 rows, decompresses with `payload_json`, and interrupts a runaway recursive query; compaction of the `sentry-node-10` error fixture gives the exact exception, frames and context lines.
- A store test resolves an issue in a release and asserts that an event from an older release keeps it resolved and one from a newer release reopens it.
- HTTP contract tests: `/mcp` is 401 without the token or with a wrong one and 403 for a `Host` or `Origin` it does not serve; with the right one `tools/list` and `tools/call` of `sql` and `mark_fixed` answer. Without a configured admin token it is 401 to every bearer token but a live agent token.
- `e2e/run.sh` connects with the official MCP TypeScript client (`@modelcontextprotocol/sdk`) over Streamable HTTP with the admin token, lists the seventeen tools it reaches, calls `issue_context` on an issue the Sentry SDKs created and asserts the exception type and an in-app frame, finds a log with `search_logs` and counts it with `count_logs`, finds its pattern with `log_patterns` and its lines by that pattern with `search_logs`, calls `mark_fixed` and reads the status back with `sql` and the row it left with `ledger`, lengthens a project's retention with `set_retention` and sees a shorter one refused, and reads the counts of the e2e projects with `usage`.
- `scripts/check` passes.

## Milestone 5: source maps

A stack trace from minified JavaScript (`n` at `app.min.js:3:74`) is useless to a human and to an agent. With source maps uploaded, the same frame reads `parseOrder` at `src/app.js:5` with the source line. Davy takes the upload from the tool teams already run in CI, `sentry-cli`, and matches maps to events by debug ID only.

What `sentry-cli` 3.8.2 sends was captured with `e2e/capture-sourcemaps.mjs` into `e2e/fixtures/sentry-cli-3/`. `sentry-cli sourcemaps inject` writes a debug ID (a UUID derived from the content) into each minified file and its map. The SDK reports it per file in `debug_meta.images`.

### Wire protocol (what we accept)

All three routes take `Authorization: Bearer <token>`, the same token as `/mcp`, so `SENTRY_AUTH_TOKEN=$DAVY_TOKEN`. Without a configured token they are not mounted. The organization slug in the path is ignored. `SENTRY_URL` is the public URL.

- `GET /api/0/organizations/{org}/chunk-upload/` answers the upload options: `url` (this same route on the public URL), `chunkSize` 8 MiB, `chunksPerRequest` 4, `maxRequestSize` 32 MiB, `maxFileSize` 256 MiB, `concurrency` 1, `hashAlgorithm` `sha1`, `compression` `["gzip"]`, `accept` `["artifact_bundles"]`. Offering only artifact bundles keeps `sentry-cli` off the legacy release-file upload.
- `POST /api/0/organizations/{org}/chunk-upload/` is multipart. Each part is named `file` or `file_gzip` (gzip-compressed). Its filename is the SHA-1 of the uncompressed chunk. A chunk whose content does not hash to its name is a `400`. Body limit 33 MiB.
- `POST /api/0/organizations/{org}/artifactbundle/assemble/` takes `{"checksum", "chunks": [sha1], "projects": [slug], "version"?, "dist"?}`. If chunks are missing it answers `{"state": "not_found", "missingChunks": [...]}` and `sentry-cli` uploads them and asks again. Otherwise it joins the chunks in order, checks the SHA-1 of the whole against `checksum`, unpacks the bundle and answers `{"state": "created", "missingChunks": []}`. A bundle that does not unpack is `{"state": "error", "detail": "..."}`. Assembly runs in the request, so there is no `assembling` state.

The bundle is a zip. `manifest.json` maps each path to `{"type", "url", "headers": {"debug-id", "sourcemap"?}}`. Davy keeps the files of type `minified_source` and `source_map` that have a `debug-id` and ignores the rest. `projects` and `version` are not used for lookup: a debug ID is a content hash, so it names one build in every project.

### Storage

- `data/chunks/<sha1>` holds uploaded chunks until assembly. A successful assembly deletes its chunks.
- A chunk no assemble took within an hour is removed (`sourcemaps::CHUNK_AGE`), so an upload that stopped halfway does not keep its chunks for good. The hour starts when the chunk is written, and again each time an assemble names it, so the chunks `sentry-cli` uploaded before it asked for the missing ones wait another hour for them. The sweep runs at the start of a chunk upload, at most once a minute (`sourcemaps::SWEEP_EVERY`), because only uploads add chunks: the directory holds at most an hour and a minute of uploads plus what the last upload left, without a timer of its own, and an upload of many chunks does not read the directory for each request. Writes and assembles hold a lock shared and the sweep takes it alone, and skips its turn while either runs, so it never removes a chunk being written or joined. It reads each entry without following links and removes only regular files, so a symlink, a directory or a FIFO someone put there stays, and nothing outside the directory goes. An assemble starts the hour of a regular file only: it opens the chunk with `O_NOFOLLOW | O_NONBLOCK` and reads the type from the file it opened, so it never follows a symlink or waits on a FIFO, even one swapped in between, and the upload of that chunk replaces either. A chunk it cannot start anew, such as one it may not write, it names missing and warns of, so the upload sends it again instead of the assemble failing. An entry the sweep cannot read or remove waits for the next sweep and does not keep the others. The server warns with how many stayed once per failure: again only when the error changes or after a sweep that went through.
- An upload whose chunks take more than an hour between the first and its assemble loses the oldest ones to a sweep. The assemble then names them missing, as it names any chunk it lacks, and the upload has to run again: its chunks that are still there are not sent twice. The age is the file's modification time against the server's clock: a clock stepped forward by more than an hour makes the next sweep remove every chunk, which the assemble then names missing the same way, and a clock stepped back keeps chunks until it passes their time again.
- `data/sourcemaps/<debug-id>.map.zst` and `<debug-id>.js.zst` hold the map and the minified file, zstd-compressed. Files are written to a temporary name and renamed, so a reader never sees half a file and a repeated upload of the same build is harmless.
- These are files, not SQLite rows. The writer threads stay the only writers of SQLite and Tantivy.

### Symbolication

At ingest, before parsing into `ErrorEvent`, so the stored payload, grouping and `issue_context` all see original frames.

```rust
/// Rewrites minified frames in a Sentry event JSON in place. Pure apart from `maps`.
pub fn symbolicate(event: &mut serde_json::Value, maps: &impl Fn(DebugId) -> Option<Arc<Build>>)
```

- For each image in `debug_meta.images` with `type: "sourcemap"`, `code_file` names the minified file and `debug_id` the build.
- A frame whose `abs_path` or `filename` equals a `code_file` with a known build is looked up at (`lineno` − 1, `colno` − 1). The frame gets the original `filename` (the map's source), `lineno`, `colno`, the original function name, and `pre_context`, `context_line`, `post_context` (5 lines each) from `sourcesContent`. A line over 256 bytes keeps the 256 around the original column, with `…` at each cut, because a source that is itself minified has lines of megabytes. `in_app` becomes false when the source path contains `node_modules`. The minified position moves to `data.minified` (`{filename, lineno, colno, function}`), so nothing is lost.
- The original function name is the map's name for the nearest earlier token that spells the minified name right after the `function` keyword (`async function o` too), searched over at most 1024 tokens. Without a match, or without the minified file, the minified name stays.
- A frame with no image, no stored build or no token on its line stays as it is. A map without `sourcesContent` still gives file, line and function, without context lines.
- Parsed builds sit in a cache of at most 32 builds and 256 MiB, and the oldest go first. A build is priced from its files before it parses (`src/sourcemaps/price.rs`), because a map of a few megabytes can describe millions of tokens and lines: what the parse holds at once, and what the build keeps with every line of every file indexed. Measured on a real 1.77 MB map: the parse peaked at 10 MB and the build kept 8.4 MB, priced at 20 MB and 11 MB. A map or minified file whose parse would take more than 256 MiB fails assemble, so `sentry-cli` shows the error. A build whose map and minified file together cost more is not parsed. A build keeps less than its parse took, so every build that parses fits in the cache. Index and Hermes maps, which Davy cannot read, also fail assemble. One map parses at a time, and requests that need a build being parsed wait for it, so a burst of one error after a restart parses its map once. An event waits for parses 5 s in total and looks up the builds of at most 8 debug IDs, those its newest frames name. Frames it gives up on stay minified. Anyone with a project key picks which uploaded builds an event names, so without these limits events that cycle through more builds than the cache holds would hold many parsed builds each and queue every other event behind their parses. The event pays the budget for each frame symbolication rewrites before the next one, so it holds at most one frame it has not paid for.

Grouping is unchanged. It sees original frames when a map was uploaded before the event, so issues stay the same across builds. An event that arrived before its map stays minified.

### Not in this milestone

URL or release based lookup, the legacy release-file upload, fetching scripts from the web (it invites SSRF), Hermes and React Native maps, native debug files.

### Done means

- Unit tests with literal values: the captured event (`06.body`) symbolicated against the captured build gives `parseOrder` at `../src/app.js:5` with context line `  return order.items.length`, and `run` at line 11; a frame without a build, and a frame from another file, stay unchanged.
- HTTP contract tests replay the captured `sentry-cli` requests: every route is 401 without the token or with a wrong one; the options name the public URL; assemble answers `not_found` with the missing chunk, the chunk upload stores it, assemble then answers `created` and the stored build symbolicates a frame; a chunk renamed to another SHA-1 is 400; a fifth part, a chunk over 8 MiB unpacked and an assemble request for 33 chunks are 400; a bundle listing 10,001 files or unpacking past its byte limit does not unpack.
- `e2e/run.sh` runs `sentry-cli sourcemaps inject` and `upload` against the release binary, runs the bundle with `@sentry/node`, and asserts with `davy context` that the top in-app frame is `parseOrder` in `../src/app.js` at line 5.
- `scripts/check` passes.

## Milestone 6: uptime checks and alerts

Davy checks that a team's sites answer, notices when a cron job stops pinging, and tells the team when a monitor goes down or comes back and when an issue is new or regressed. Checks run from the one machine Davy runs on. Probes in more regions are a cloud feature.

Better Stack's uptime product is the reference (docs: Monitor types, Create a new monitor, Cron and heartbeat monitor): HTTP status, keyword and keyword absence, heartbeat with a grace period, a confirmation step before an incident opens. Sentry's issue alerts are the reference for issues (docs: Issue alert configuration): alert on a state change of an issue, never on every event.

### Data shapes

The organizing structures are a state machine per monitor and an outbox table that the writer fills in the same transaction as the change it reports. `Down` carries no incident ID, because the open incident is the one row of `incidents` with no `resolved_at` for the monitor.

```rust
struct Monitor { id: i64, project_id: i64, name: String, kind: Kind, every: Duration }

enum Kind {
    Http { url: CheckUrl, expect: Expect, timeout: Duration },    // CheckUrl: http or https, no user info
    Heartbeat { token: HeartbeatToken, grace: Duration },
}
// What `davy monitor add` asks for. The token is made when the row is stored.
enum Target { Http { url: CheckUrl, expect: Expect, timeout: Duration }, Heartbeat { grace: Duration } }
enum Expect { Status, Keyword(String), NoKeyword(String) }

enum Outcome { Up, Down(Reason) }                  // a check row keeps status and ms beside it
enum Reason { Timeout, Connect(String), Status(u16), KeywordMissing, KeywordFound, NotPublic, Late, Failed }

enum State { Pending, Up, Failing, Down }          // State::next(self, Outcome) -> (State, Option<Change>)
enum Change { Opened(Reason), Resolved }

// Holds what the body shows, read in the transaction of the change it reports.
enum Notice { IssueNew(Issue), IssueRegressed(Issue), MonitorDown(Incident), MonitorUp(Incident), Test }
struct Issue { id: i64, title: String, culprit: Option<String>, level: String, release: Option<String> }
struct Incident { id: i64, monitor: i64, name: String, reason: String }
// Issue notices of one channel whose window ended together, oldest first.
// `id` and `at` are the oldest row's.
struct Digest { id: i64, at: Timestamp, entries: Vec<Entry> }
struct Entry { regressed: bool, project: String, issue: Issue }
enum Channel { Webhook { url: Url, secret: Secret }, Slack { url: Url } }
```

### Monitors

- An HTTP monitor sends `GET` to its URL every `every` (30 s to 24 h, default 60 s) with a `timeout` (1 to 60 s, default 10 s, shorter than `every`). It follows up to 5 redirects. It is up when the final status is below 400 and, with a keyword, when the first 1 MiB of the body contains the keyword (or, for `NoKeyword`, does not). Matching is case-sensitive, on the body as UTF-8 with invalid bytes replaced.
- A heartbeat monitor is up while pings arrive. It expects a ping every `every` (1 min to 31 d, default 1 h). It is down when no ping came within `every` plus `grace` (grace 0 to 24 h, default 5 min) of the last one, or when a ping goes to `/fail`. It is `Pending` until the first ping.
- A name is 1 to 100 characters, a keyword 1 to 1,000 bytes, a URL at most 2,048 bytes, `http` or `https`, with no user or password.
- **Confirmation.** One failed HTTP check moves `Up` to `Failing` and schedules the next check after 10 s instead of `every`. A second failure in a row opens an incident (`Down`). One success closes it. A heartbeat opens its incident on the first late check or `/fail`, because the grace period is its confirmation.
- One scheduler task in `davy serve` runs the checks, at most 16 at a time, the longest waiting first. Every second it reads which monitors are due, so `davy monitor add` in another process takes effect within a second and a restart resumes the schedule from `last_check_at`. A check is due `every` after the start of the last one, or 10 s after it while the monitor is `Failing`. A monitor stays busy until the writer has stored its result, so its checks never overlap.
- A check row keeps the status and `ms`, the time until the response headers arrived. The timeout covers reading the body too. A sixth redirect is a connection failure, and so is a connection error, whose text is cut to 200 characters and holds no URL.
- Check results and pings go to the writer queue. Every 10 s `davy serve` queues a sweep. The writer then opens an incident for each heartbeat that is up and late, and deletes check rows older than 30 days, 1,000 at a time, until none are left or the sweep has spent 100 ms deleting. The check runs in the writer, so it cannot race a ping. A late heartbeat is noticed at most 10 s after its window ends. Even one batch every 10 s outpaces the most `davy monitor add` lets a data directory add, 1,000 monitors checking every 30 s. The rest of the budget is for monitors made by check-ins, which that limit does not cover ("Bounds" under "Cron check-ins").

### Heartbeat route

`GET`, `HEAD` or `POST /api/heartbeat/{token}` records a ping. `/api/heartbeat/{token}/fail` records a failure. The token is 32 lowercase hex characters made by `davy monitor add --heartbeat` and is the credential. A malformed or unknown token is `404`. The body is never read, so its size does not matter. A full writer queue is `429` with `Retry-After: 1`. The route waits for the writer, so `200` with body `ok` means the ping is stored.

### Reaching targets

HTTP checks and alert deliveries open connections to URLs a user typed. `davy serve --reach` decides which addresses those may be, and `src/http/serve.rs` builds the HTTP checker and the webhook and Slack client of the notifier with it. The default, `any`, passes `Reach::Any` and allows any address, `localhost` included: when the operator adds the checks and channels, watching internal services is the point. `--reach public` passes `Reach::Public`, for a server where people the operator does not fully trust choose those URLs. It keeps them off the host's loopback, its private networks and every address of the host itself, but not off other machines with public addresses behind the same firewall, such as routed IPv6 neighbours: those need an egress rule on the host. It allows only public addresses that are not the host's own:

- IPv4 refuses every network the IANA special-purpose registry marks as not globally reachable: 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10 (shared), 127.0.0.0/8, 169.254.0.0/16 (link-local, cloud metadata), 172.16.0.0/12, 192.0.0.0/24, the three documentation /24s, 192.88.99.0/24 (the deprecated 6to4 relay anycast), 192.168.0.0/16 and 198.18.0.0/15 (benchmarking). It also refuses 224.0.0.0/4 (multicast), 240.0.0.0/4 (reserved and broadcast) and 168.63.129.16/32, the Azure WireServer, which hands a VM its configuration from a public address.
- An IPv6 address that carries an IPv4 address is judged by that IPv4 address: IPv4-mapped (::ffff:0:0/96), NAT64 (64:ff9b::/96) and 6to4 (2002::/16).
- Any other IPv6 address must be in 2000::/3, the global unicast block, and outside 2001::/23 (protocol assignments, Teredo included), 2001:db8::/32 and 3fff::/20 (documentation) and 5f00::/16 (SRv6). That refuses loopback, unspecified, unique local, link-local and multicast addresses without listing them.
- Every address of an interface of the host, IPv4 and IPv6, is refused, and so is an IPv6 address that carries one. `net::host_addrs` reads them with `getifaddrs` through `nix`, which Davy already uses on Unix, on every decision, so an address the host gets later counts at once and nothing is cached. `davy serve --reach public` refuses to start when it cannot read them, as under a systemd unit whose `RestrictAddressFamilies` leaves out `AF_NETLINK`, and on a platform without `getifaddrs`; a later read that fails refuses the request and warns. In a container Davy sees only the container's interfaces, so the host's own addresses need an egress rule there, or the host network.

A host name goes through a resolver that keeps only the public addresses DNS returns, and the connection goes to one of those, so a second DNS answer cannot swap in another address between check and connect. A name with no public address is refused, and so is a name DNS cannot resolve, with the same outcome and the same text, so whoever adds checks cannot tell an internal name from one that does not exist; how long the answer took may still differ. An IP address in a URL never reaches DNS, so it is checked before the request and on every redirect hop. A `Reach::Public` client uses no proxy, because a proxy would resolve the name itself. `net::Client` applies the resolver, the redirect policy and the proxy setting after a caller's own builder settings, so a caller cannot undo them. A refused check is the outcome `NotPublic`, and a refused delivery fails with `address is not public`.

`--reach` binds only the URLs a check or a channel holds, and every connection to one goes through `net::Client`. These keep any address with `--reach public`, because the operator sets them on the host:

- **The SMTP server**, set with `DAVY_SMTP_URL`. An e-mail channel picks recipients, not the server; `--confirm-email-recipients` covers the recipients.
- **The cold store**, set with `--cold-store-endpoint`. Its client in `src/cold_store/client.rs` signs its own requests and is built outside `src/net.rs`.
- **The OIDC issuer**, set with `davy oidc set` (see [Sign in with OIDC](#sign-in-with-oidc)). An identity provider on the internal network is common.
- **`davy doctor` and `davy healthcheck`**, commands on the host that reach the public URL and `/healthz` with clients of their own.

Heartbeats and check-ins come in and open no connection, and source maps are uploaded, never fetched.

`davy monitor add`, `davy monitor edit` and `davy channel add` do not refuse a URL the server would refuse. They run beside the server, cannot see its flags, and the server may restart with another reach, so a refusal there would need the reach kept in the database. Such a check fails with `address is not public` at each run, and so does each delivery.

`davy doctor` has a check `reach`. It cannot read a running server's flags, so it takes `--reach` as `davy serve` was given it, as it takes `--hot-days`. No authenticated route tells it the server's real reach, so each detail starts with the reach doctor was given, such as `with --reach public, as given to doctor:`, and `davy serve` logs its own reach at start, to stderr and Davy's own project. With `any` it is ok and says checks and channels may connect to any address, this host and its network included. With `public` it reads the addresses of this host as the server does, fails when it cannot, as the server would not start, then reads the HTTP monitors and the webhook and Slack channels and warns with the id of each whose URL the server refuses without DNS: a literal address that is not public or is one of this host's, or `localhost` and names under it, which RFC 6761 keeps on loopback. It names them by id alone, because a channel URL is a credential, and its fix names `davy monitor edit ID --url` and `davy channel remove ID`. A name that resolves to a private address is not found, as doctor does not ask DNS for each URL.

### Alerts

- A channel belongs to one project or to all projects and receives every notice kind for them. Channels are a webhook, a Slack incoming webhook URL or an e-mail address.
- **Outbox.** When the writer opens a new issue, regresses one, opens or closes an incident, it inserts one `notifications` row per matching channel in the same transaction. A crash cannot lose a notice or send one for a change that did not commit. The body is rendered when the row is stored, so delivery only signs and sends it. A digest is the exception: it is rendered from its rows when they are due. A new issue is noticed once, by the event that created it, and a regression once, by the event that reopened it.
- **Delivery.** One notifier task looks for due rows every second and sends the oldest unsent alert of each channel, or its oldest feedback when no alert waits, one at a time per channel, so `monitor.down` never arrives after its `monitor.up`. A row waiting for its retry holds back the newer alerts of its channel. Feedback never holds back an alert, and issue rows waiting for their window hold back nothing. A channel stays busy until the writer has stored the result, so one server never sends a row twice in a row. A send has 10 s, carries `User-Agent: Davy/<version>` and follows no redirect, so a receiver cannot bounce a signed body elsewhere and a `3xx` is a failure. A `2xx` marks the row sent. Anything else retries after 30 s, 1, 2, 4 and 8 min, then the row is marked failed and the channel moves on. `last_error` keeps the status (`HTTP 500`) or the connection error, cut to 200 characters and never with the URL, because the URL is a credential. An `https` URL is checked against the operating system's trust store, so a host without root certificates (a bare container image) needs its CA bundle installed. An invalid or expired certificate fails the send. Delivery is at least once, so a row in flight at shutdown is sent again on the next start. Each payload carries its `id` so a receiver can drop a repeat.
- **Digest.** An issue notice (`issue.new` or `issue.regressed`) waits up to 30 s, so the issues of a broken deploy or of a batch of test events reach a channel as one message, not one each. The first issue notice of a channel opens a window of 30 s, and every issue notice for that channel until it ends joins it, from any project the channel covers. The window does not grow, so a long burst sends one message every 30 s. When it ends, one waiting notice goes out with the body it would have alone, and two or more go out as one digest. CLI monitor, HTTP monitor, feedback and test notices never wait and pass the waiting issue notices. Each notice keeps its own row, with its project and issue in the row's `issue` column, so the window survives a restart. A digest's rows are marked together: a failed digest retries as a whole, with the same rows, `id` and `Message-ID`, and the notices of a later window wait behind it. The window is a constant: 30 s holds the burst of one deploy or one test run and still tells a team about a new issue within a minute.
- **SDK monitor digest.** SDK monitor transitions use a separate 100-row outbox budget per channel. Excess SDK transitions increment the channel's `sdk_dropped` counter, not `dropped`, because anyone with the DSN can drive it. They never consume the 100 places for operator monitor and issue alerts. The first SDK transition waits 30 seconds; later transitions join that window. Delivery groups ready SDK rows into one `monitor.digest` message, even for one row. Every attempt, including a failed attempt, starts a persisted 30-second channel cooldown. Operator alerts and due issue digests take priority, so SDK retries cannot hold them back. The resulting SDK send rate is at most two attempts per minute per channel, across all projects it covers. The tests drive 100 flapping monitors, webhook, Slack and email channels, and assert that CLI alerts go out immediately and issues at 30 seconds. A webhook receives `{"id":21,"type":"monitor.digest","notices":[...]}`. Each entry in `notices` has the existing `monitor.down` or `monitor.up` webhook shape, including its own id, time and project. Existing types retain their payloads. Slack and email receive the number of changes and a pointer to `/ui/monitors`. A retry includes ready rows at that attempt; a receiver can deduplicate individual entries by id. This is a bounded notification summary, not an audit stream; incidents remain the source of uptime history.
- A digest links each issue to its page in the web UI, `<public URL>/ui/issues/<id>`. A webhook gets every issue of the digest, because a receiver may act on each one. The bound on unsent rows keeps that to 100. `id` and `at` are those of the oldest row, and `project` is set when every issue is of one project:

```json
{"id": 21, "type": "issue.digest", "project": null, "at": "2026-11-20T08:42:01Z",
 "issues": [{"type": "issue.new", "project": "shop", "url": "https://davy.example.com/ui/issues/3",
             "issue": {"id": 3, "title": "TypeError: x is undefined", "culprit": "parseOrder(src/app.js)", "level": "error", "release": "shop@2.0.0"}},
            {"type": "issue.regressed", "project": "blog", "url": "https://davy.example.com/ui/issues/5",
             "issue": {"id": 5, "title": "RangeError: y", "culprit": null, "level": "error", "release": null}}]}
```

- Slack and e-mail get a line such as `12 new issues in 5 projects`, or `[shop] 2 new and 1 regressed issues` when the issues share a project, then the first 5 issues, each as its notice line and its link, then `and 7 more: <public URL>/ui/issues`. With titles cut to 200 characters a Slack digest stays far below the 40,000 characters after which Slack cuts a message. The e-mail subject is the first line, and the `Message-ID` that of the oldest row.

```
Subject: 1 new and 1 regressed issues in 2 projects

1 new and 1 regressed issues in 2 projects

[shop] New issue: TypeError: x is undefined
https://davy.example.com/ui/issues/3

[blog] Issue regressed: RangeError: y
https://davy.example.com/ui/issues/5
```

- **Bounds.** At most 100 unsent alerts per channel in each of three classes: issue notices with `issue.cap`, notices of monitors made by check-ins, and the operator's own monitor and test notices. Anyone with a project's public DSN can make new issues, reach the cap on them and make SDK monitors, so a flood of any of these cannot push out a CLI or HTTP monitor notice. Over that a notice is not stored and a counter of the channel grows: `sdk_dropped` for a notice of a monitor made by check-ins, `dropped` for any other. A DSN holder can raise `sdk_dropped` at will, so `dropped` above 0 always means an issue, feedback or operator notice was lost. `davy channel list`, its `--json`, the Alerts page and the `sql` tool show both. Feedback from agents has 5 places of its own on top, so a flood of feedback cannot push out an alert.
- **Webhook.** `POST` with `content-type: application/json` and the headers `Davy-Delivery: <id>` and `Davy-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<body>" with the channel secret>`. The secret is 32 random bytes as hex, printed once by `davy channel add`. The HMAC key is those 64 characters as text, not the decoded bytes. The scheme matches Stripe's, so receivers can reuse their verification code.

```json
{"id": 18, "type": "issue.new", "project": "shop", "at": "2026-11-20T08:42:01Z",
 "issue": {"id": 3, "title": "TypeError: x is undefined", "culprit": "parseOrder(src/app.js)", "level": "error", "release": "shop@2.0.0"}}
{"id": 19, "type": "monitor.down", "project": "shop", "at": "2026-11-20T08:43:10Z",
 "monitor": {"id": 1, "name": "API"}, "incident": {"id": 4, "reason": "HTTP 503"}}
```

- **Slack.** `POST {"text": "<line>", "unfurl_links": false, "unfurl_media": false}` to the incoming webhook URL, for example `[shop] API is down: HTTP 503`. The lines are `New issue: <title>`, `Issue regressed: <title>`, `<monitor> is down: <reason>`, `<monitor> is up again` and `Test notice from Davy`, after `[<project>]` when the notice has one. Titles and reasons are cut to 200 characters. `&`, `<` and `>` are escaped, so an event title cannot mention `@channel` or hide a link. Unfurling is off, so Slack does not fetch a URL that an event title carries. A Slack line carries no `id`, because Slack cannot drop a repeat.
- **E-mail.** `davy serve` sends through the SMTP server in `DAVY_SMTP_URL`, `DAVY_SMTP_URL_FILE` or `DIR/smtp-url`, never from a flag because it holds the password, from the address in `--mail-from` or `DIR/setup.json`. Either one without the other stops the start. `smtps://user:pass@host:465` speaks TLS from the first byte. `smtp://user:pass@host:587?tls=required` upgrades with STARTTLS and fails when the server cannot. `smtp://host:25` is plain, for a relay on the same host or network. A URL with a password in any other form is refused at start, `tls=opportunistic` included, because an attacker on the path can strip STARTTLS and read the password. The certificate is checked against the operating system's trust store, like `https`. The SMTP server is the operator's choice, so `--reach` does not apply to it.
- One message per row, plain UTF-8 text. The subject is the Slack line without the escaping, with control characters replaced by spaces, so a title cannot add a header. The body is the line, a blank line, then the details as `name: value` lines, as below. An issue has `title`, `issue_id`, `level` and, when set, `culprit` and `release`. The `Message-ID` is `<davy.<row id>.<created ms>@<domain of --mail-from>>`, so a repeat after a restart has the same ID and a mail client can drop it. A send has 10 s. Any SMTP error, a refused recipient included, retries on the schedule above, and `last_error` keeps the server's answer cut to 200 characters. Without `DAVY_SMTP_URL` an e-mail row fails with `no SMTP server, set DAVY_SMTP_URL` and retries, so `davy channel list` shows the problem. Whoever adds channels could mail any address, so `--confirm-email-recipients` holds a new recipient's alerts until it confirms (see below).

```
Subject: [shop] API is down: HTTP 503

[shop] API is down: HTTP 503

monitor: API
monitor_id: 1
incident_id: 4
reason: HTTP 503
at: 2026-11-20T08:43:10Z
```

- `type` is one of `issue.new`, `issue.regressed`, `issue.digest`, `monitor.down`, `monitor.up`, `quota.warn`, `quota.reached`, `issue.cap`, `feedback`, `test`. A quota notice has a `quota` object ([Quota alerts](#quota-alerts)), an `issue.cap` notice an `issue_cap` object ([New issues per hour](#new-issues-per-hour)). A `feedback` notice goes only to channels added with `--feedback`, has `project: null` and a `feedback` object with `id`, `client`, `tried`, `happened` and `fix`. Its Slack line is `Feedback from <client>: <happened>`.

#### Confirming an e-mail recipient

Whoever adds a channel picks the address, so a server could be made to mail alerts to someone who never asked for them. With `davy serve --confirm-email-recipients` the recipient confirms first:

- A new e-mail channel starts unconfirmed. The server mails its address once, with the subject `Confirm alerts from Davy` and a link to `<public URL>/confirm/<token>`. The mail names no project and no other channel, because its reader may not be the one who added the channel.
- An unconfirmed channel gets no notice: none is queued for it, `davy channel test` refuses it, and its `unsent` and `dropped` stay 0. Its first notice is the first one after the link is opened. Notices kept until then would be old when they arrive, and a recipient who never agreed should have nothing stored for them; a `dropped` count would also read as alerts lost from a channel that never had any.
- The token is 32 random bytes as hex. The server keeps only its BLAKE3 hash, written before the mail is sent, so a link that arrives always works. It works once and for 24 hours, a night's sleep. A link that expired is mailed once more by itself, because the server may have stopped between storing a link and sending its mail; after that `davy channel resend <id>` replaces it, and the old one stops working.
- Opening the link shows a page with one button, and only the button's `POST` confirms, because mail scanners open every link they find. Both read the hash first, on the read connection, so a guess costs a read and never a place in the writer's queue. Every link that does not confirm, malformed, unknown, used, expired or replaced, gets the same `404` page on `GET` and on `POST`, so the route says nothing about other tokens or channels: a token is 256 random bits, and only whoever got its mail can tell whether it is live. A press that finds the writer's queue full gets `429`, counted as a busy request, and a page that asks to press again. The page sends `Referrer-Policy: no-referrer`, because the token is in its address.
- One mailbox gets at most one confirmation mail an hour, whatever channels name it. The limit keys on the address lowercased, without a `+tag`, which most providers deliver to the untagged mailbox, and with an IDNA domain in ASCII, so `Ops+x@Example.com` and `ops@example.com` share it. Gmail ignores dots in the name and delivers `googlemail.com` to `gmail.com`, so for those two domains the key drops the dots and names `gmail.com`: `o.p.s@googlemail.com` and `ops@gmail.com` share one. Other providers that ignore dots are not known to Davy, so each spelling there has its own hour, and the server's 20 an hour still bound them. A row of `confirmations` outlives its link and its channel for that hour, so removing and adding a channel mails no more than a resend does. `davy channel resend` within the hour is refused with the minutes left; the refusal says the link still works only when this channel has one that does. A mail the SMTP server refused reached nobody: its row is marked `failed`, so it spaces the server's own tries for that mailbox an hour apart, but `davy channel resend` passes at once and the mail does not count against the server's 20.
- The server sends at most 20 confirmation mails an hour in all, so whoever can add channels reaches at most 20 strangers an hour. The rest wait for the next hour. `davy channel resend` past the 20 still replaces the link and says in how many minutes the server mails it at the soonest.
- `davy channel list`, its `--json`, the web UI and `davy doctor` show which channels are unconfirmed, and doctor names the command that sends a new link.
- Off by default. On a server whose channels only its operator adds from the shell, a confirmation would only delay the first alert, and an upgrade must not silence channels that already work. The migration marks every existing channel confirmed. Whether a new e-mail channel waits is decided as it is stored: only once the server asked recipients, so `davy channel add` and `davy channel test` work the same whether a server runs or not, and the CLI need not know how the server runs. A channel that waits on a server that never asked, which only a database written before this rule holds, is confirmed by the next start and by `davy channel test`. Without an SMTP server the flag mails nothing and the channels wait: the server warns once at start, and doctor names the missing `smtp-url` with the waiting channels.
- Turning it on records in the database that the server asks (`confirm_asks`), before the server is ready. Channels stored before stay confirmed, and channels added from then on wait and get their mail.
- Turning it off again confirms nobody: a start without the flag could be a typo, and it must not hand every waiting address the alerts. The waiting channels keep waiting, the server warns once at start, and doctor names `davy channel confirm <id>`, which confirms one channel for an address the operator vouches for. `davy channel confirm --all` confirms every waiting channel and forgets that the server asked, so from then on a server without the flag confirms new channels itself again.

### Storage

New tables, added by migration, so existing data directories keep opening:

- `monitors(id, project_id, name, kind, url, expect, keyword, heartbeat_token UNIQUE, every_s, timeout_s, grace_s, state, last_check_at, last_ping_at, created_at)`. `state` is `Failing` after one failed check, so no failure counter is needed.
- `checks(monitor_id, at, ok, status, ms, reason)` with an index on `(monitor_id, at)`
- `incidents(id, monitor_id, started_at, resolved_at, reason)`
- `channels(id, project_id NULL for all, kind, url, secret, dropped, sdk_dropped, created_at, confirmed_at)`. `confirmed_at` is `NULL` for an e-mail channel whose recipient has not confirmed.
- `confirmations(id, channel_id, mailbox, hash UNIQUE, expires_at, sent_at, failed)`, one row per confirmation mail, with the limiter key of its address in `mailbox`. `failed` is 1 for a mail the SMTP server refused. A used or replaced link, or one whose channel is gone, keeps its row without channel and hash for an hour, as the record of the last mail to its mailbox and of the server's mails that hour. An expired link keeps its channel and loses its hash, so it counts against the one mail sent again by itself.
- `confirm_asks(id, since)`, one row once the server asked recipients, until `davy channel confirm --all`.
- `notifications(id, channel_id, type, payload, created_at, attempts, next_at, sent_at, failed_at, last_error, issue)` with an index on `(channel_id, id) WHERE sent_at IS NULL AND failed_at IS NULL`

At most 1,000 monitors and 100 channels per data directory. The `sql` tool reads `monitors.heartbeat_token`, `monitors.url`, `monitors.headers`, `monitors.body`, `channels.url`, `channels.secret`, `confirmations.mailbox` and `confirmations.hash` as `NULL`, and since the web UI `users.password`, `sessions.hash` and `invites.hash` too, because an agent has no use for a credential and a prompt-injected agent could leak it. A monitor URL counts, because its query string often holds a token.

### CLI

- `davy monitor add <project> <name> --url <url> [--keyword <text> | --no-keyword <text>] [--every 60s] [--timeout 10s]`
- `davy monitor add <project> <name> --heartbeat [--every 1h] [--grace 5m]` prints the ping path `/api/heartbeat/<token>`.
- `davy monitor list` shows each monitor with its state, last check and open incident. `davy monitor remove <id>`.
- `davy monitor edit <id> [--project <slug>] [--name <name>] [--every <d>]`, and for an HTTP check `[--url <url>] [--keyword <text> | --no-keyword <text> | --status-only] [--timeout <d>]`, for a heartbeat `[--grace <d>] [--slug <slug> | --no-slug]`. It prints what `add` prints, or with `--json` the monitor as one row of `davy monitor list --json`. See [Editing a monitor](#editing-a-monitor).
- `davy channel add webhook <url> (--project <slug> | --all)` prints the channel ID and the signing secret, once. `davy channel add slack <url> (--project <slug> | --all)` and `davy channel add email <address> (--project <slug> | --all)` print the ID. An address is one `user@domain` of at most 254 characters, stored as a `mailto:` URL. The project is a flag because clap cannot read an optional positional before two required ones.
- `davy channel list` shows each channel with its unsent, failed, dropped and SDK dropped counts, `confirmed` or `unconfirmed`, and where it goes: only the host of a webhook or Slack URL, because a Slack webhook URL is a credential, and the whole address of an e-mail channel. `davy channel remove <id>`. `davy channel test <id>` queues a `test` notice for that channel alone. Its `project` is `null` on a channel of every project. `davy channel resend <id>` replaces the confirmation link of an unconfirmed e-mail channel and prints when a running server mails the new one, and `davy channel confirm (<id> | --all)` confirms without the recipient ([Confirming an e-mail recipient](#confirming-an-e-mail-recipient)).

Monitors and channels are added and changed from the CLI only. No MCP tool creates or edits them, so an agent cannot point the server at an address or silence an alert. The web UI shows monitors and has no form to change one.

### Editing a monitor

Removing a monitor deletes its checks and incidents, and a new heartbeat gets a new token, so `davy monitor edit` changes a monitor in place:

- It keeps the ID, the checks, the incidents, the state and the heartbeat token. Only the given flags change. At least one is required.
- The result is held to the limits of `add`: the URL, the name, the keyword, `every` with `timeout` or `grace`, and the slug, unique per project.
- A monitor keeps its kind. An HTTP flag on a heartbeat, or a heartbeat flag on an HTTP check, is refused. To change the kind, add a new monitor and remove the old one.
- A heartbeat whose `every` or `grace` changes expects its next ping by `last ping + every + grace`, as a ping sets it. A heartbeat that is `Pending`, or down after a missed ping, expects nothing until its next ping, as before.
- `--project` moves the monitor with its history. The new project's channels get its notices from then on. When it moves with an open incident, the channels of the new project alone get `monitor.down` for that incident, so the `monitor.up` that closes it does not come out of nowhere. Channels of every project got it already, and the old project's channels get no `monitor.up`.
- A monitor made by check-ins takes its schedule from the check-ins and is found by its project and slug, so only `--name` changes it. Every other flag is refused with that reason.
- The edit is one transaction. A check that started before it stores its result for the old settings.

### Not in this milestone

Status pages, regions and remote probes, ping, TCP, DNS and TLS expiry checks, custom request headers and bodies, escalation policies, on-call schedules, SMS and calls, alerts on escalating issues and on log queries, silences and maintenance windows.

### Done means

- Unit tests with literal values: the state machine for every pair of state and outcome; `Reach::Public` for a table of addresses, IPv4-mapped, NAT64 and 6to4 included, the IPv6 boundaries of 2001::/23 and 3fff::/20, and the host's own addresses given to the pure function; a DNS answer that mixes public, private and own addresses; every spelling of a loopback URL that `url` accepts (decimal, octal, hex, short, a trailing dot, percent-encoded, full-width digits, userinfo, IPv6 forms); a caller's proxy that does not undo the reach; a name without an answer and a private one giving the same outcome; `davy serve --reach` as `any` without the flag, `public` with it, a refused other value, and its value in the server's options; check outcomes against a local test server for status, keyword, keyword absence, timeout, a redirect to a refused address, also through a `Location` with userinfo, and a body over 1 MiB; the webhook signature of a fixed body, time and secret; the retry schedule; the outbox order per channel; the heartbeat route with a known, an unknown and a `/fail` token; the `sql` tool reading `NULL` for the three credential columns.
- `e2e/alerts.mjs`, run by `e2e/run.sh`, starts its own `davy serve` with a local site, a local webhook and Slack receiver and a local SMTP server, and one channel of each kind for all projects. The site answers 503 until the monitor is down, then 200. `@sentry/node` sends two new issues. A heartbeat gets a ping, a failure ping and a ping, then misses its window. Each channel must get the same 6 notices: one `issue.digest` of both new issues, `monitor.down` then `monitor.up` for the site, and `monitor.down`, `monitor.up`, `monitor.down` for the heartbeat. Every webhook signature must verify with the channel's secret, every e-mail must have its own `Message-ID`, and `davy channel list` must show nothing unsent or failed. It takes about 75 s, most of it waiting for the missed heartbeat.
- `e2e/reach.mjs`, run by `e2e/run.sh`, starts `davy serve --reach public` with `HTTP_PROXY` naming a local receiver on 127.0.0.1, and adds HTTP monitors to that receiver by address and as `localhost`, to `http://name.invalid/` and to a receiver on this host's own global IPv6 address, which it skips with a printed reason on a host without one, plus a webhook and a Slack channel to the receiver. Each check must store `address is not public` with `ok` 0, each test notice must fail with the same `last_error`, the receivers must get nothing, so the proxy was not used, and `davy doctor --reach public` must name the literal and `localhost` monitors and both channels by id. New monitors and channels of the same kinds under a server without the flag must store checks with status 200, the name through the proxy, and send the notices, and doctor without the flag must report any address. A redirect to loopback needs a name that resolves to a public address, which the test cannot stage without DNS of its own; the unit tests cover it with a local site.
- `scripts/check` passes.

## Milestone 7: install by prompt

Davy's edge in self-hosting is that there is nothing to run next to it. This milestone turns that into a setup a coding agent finishes alone: install the binary, run it as a service, connect the app's Sentry SDK and log shipper, connect itself over MCP, and prove that an error arrives.

### The prompt

The README opens with one prompt to paste into Claude Code, Codex or Cursor:

> Install Davy on this machine and connect this app to it. Follow `<docs URL>/install.md`.

The docs URL is the repository's raw `docs/` on the release tag until Davy has its own domain.

### Docs written for agents

- `docs/install.md` is a list of steps. Each step has one command, what it prints on success, and what to do when it fails. No step needs a browser, a terminal prompt or a GUI.
- The agent asks the person only for what it cannot know: the public URL and whether TLS is already in front of it, and optionally an SMTP server for e-mail alerts.
- `docs/connect/` has one page per client: Node, the browser with source maps through `sentry-cli`, Python, Go, Logtail and pino, OpenTelemetry, and Vercel Log Drains. Each uses the official SDK or integration and changes only the DSN or token.
- `llms.txt` at the root of the repository lists these pages with one line each.
- Every command in a fenced `sh` block of these pages runs in e2e (Done means), so a page cannot fall behind the binary.

### Commands for agents

- `davy setup --data DIR --public-url URL [--listen ADDR] [--mail-from ADDR] [--service systemd|launchd|none]` prepares a machine. It creates the data directory readable only by its owner, writes a random admin token to `DIR/token` with mode 0600 when none exists, records its flags in `DIR/setup.json` for `serve`, `doctor` and `mcp-config`, writes a launchd job into `DIR` when asked and prints JSON: the paths it wrote and the next commands. Running it twice changes nothing and prints the same JSON.
- Setup runs as the user the service runs as and never needs root. It refuses a systemd service for root or for a user that does not exist, because the server parses untrusted input. It refuses a directory that holds files and none of Davy's or that belongs to another user, because it makes the directory private, and it refuses a link in place of its own files. The commands that need root (installing the unit, `systemctl`) are printed, not run, so the person sees each one.
- The systemd unit is never a file in the data directory. `davy systemd-unit --data DIR --user USER` prints it, run by the operator and piped to `sudo tee`. It holds the binary, `serve --data DIR` and the user, all checked, and nothing read from `DIR`: a service user that an attacker took over could otherwise rewrite the unit that root installs and run code as root. Paths with a character systemd reads as syntax are refused, so no word needs escaping.
- The systemd unit has `Type=notify`. The server sends `READY=1` to `NOTIFY_SOCKET` once it listens and the clients of its checks and deliveries are built, so a `--reach public` that cannot read the host's addresses fails before systemd hears READY, and so `systemctl restart davy` returns when requests are answered and the `davy doctor` that follows finds the server up. Found by `e2e/install.sh`, where doctor ran before the server listened.
- The systemd unit runs the server with write access to the data directory only (`ProtectSystem=strict`, `ReadWritePaths`), no capabilities, no new privileges and a private `/tmp`. `davy serve` reads the admin token from `DIR/token` and the SMTP URL, which holds a password, from `DIR/smtp-url` when `DAVY_TOKEN(_FILE)` and `DAVY_SMTP_URL(_FILE)` are unset, and the flags it was not given from `DIR/setup.json`.
- `davy serve` also reads the admin token from the file named by `DAVY_TOKEN_FILE`, so a service file holds a path, not the token.
- `davy doctor --data DIR [--json] [--log-retention-days N] [--max-error-retention-days N]` checks a running install. Each check has a status (`ok`, `warn`, `fail`) and, unless it is `ok`, the command or setting that fixes it. It checks that the data directory belongs to the user doctor runs as and that others cannot read it, the token's presence and length, and that it is no agent token's secret (one that starts with `davy_agent_`, which `davy serve` refuses as its admin token), that the server answers at the public URL, that its `/mcp` refuses a request without the token and answers an MCP `initialize` with the token in `DIR/token` by a JSON-RPC reply of at most 64 KiB, that the public URL is `https` unless it is a loopback address, that the SMTP server accepts a connection when one is set, that the OpenID Connect provider answers with usable keys when one is set ([Sign in with OIDC](#sign-in-with-oidc)), that each entry of `DIR/logs` named like a day is a real directory with the name `YYYY-MM-DD`, which projects are at or past a daily quota today ([Quota alerts](#quota-alerts)), and free disk space. It sends nothing to the internet beyond the public URL, the SMTP server and the OpenID Connect provider, and it sends the token only over `https` or to a loopback address, without a proxy. The exit code is 1 when a check fails.
- `davy mcp-config --client claude-code|codex|cursor (--data DIR | --url URL) [--show-token]` prints what to add to which file of that client: `.mcp.json` for Claude Code, `.cursor/mcp.json` for Cursor, `~/.codex/config.toml` for Codex. The config reads the token from `DAVY_TOKEN` in the syntax of each client, so it can be committed. `--url` serves a laptop that has no data directory. A plain `http` URL is refused unless its host is a loopback address such as `127.0.0.1` or `[::1]`, because the agent would send the token unencrypted. Doctor and mcp-config treat the name `localhost` as any other name, since a resolver can send it to DNS. The token itself is printed only with `--show-token`, which needs `--data`, and then the output says to keep the file out of version control.
- Every CLI error says what to run or set next.

### Feedback from agents

- MCP gets a sixth tool, `submit_feedback`. An agent calls it when a tool was missing, returned the wrong thing or needed a workaround, with what it tried, what happened and a proposed fix. Its description asks for one call per problem and no data from the errors or logs it read.
- Feedback stays on the server: one row in a `feedback` table with the time, the client name and the text. `/mcp` keeps no sessions, so the name comes from `io.modelcontextprotocol/clientInfo` in the request's `_meta` and otherwise from `User-Agent`. That is a hint, not an identity: the TypeScript SDK 1.x sends neither name, so `e2e/run.sh` sees `node`. Each field holds at most 4000 characters, and only the newest 1000 rows stay, so an agent in a loop cannot fill the disk. `davy feedback --data DIR [--json]` lists it. Davy sends it nowhere by default. A channel created with `--feedback` also receives each new item, so a team can route it to Slack and act on it there.
- The agent eval reads `davy feedback` after each run. Each item becomes a fix in the docs, the CLI or a tool, or a line in this section on why not.

### Agent eval

`e2e/eval/run.sh codex|claude RUNS` starts a Debian container with systemd, Node 22, `sudo` and the coding agent, copies the small app in `e2e/eval/app` to `/app` and runs the agent once with the prompt in `e2e/eval/prompt.txt` and no other help. A run passes when three things hold afterwards: `davy doctor` reports no failed check, a fresh MCP client using the token in the data directory finds the test error with `sql`, and the app, started with `npm start` in an environment that holds no `SENTRY_DSN`, reports the `TypeError` that `GET /orders/42` throws. The results, the agent's events, the app's diff and `davy feedback` of each run stay in `.scratch/eval/results/`.

Until 0.1.0 is released, the prompt differs from the README's in two ways. The docs are a copy of the repository at `/davy`, because the repository is private, and step 1 uses a binary built from the same commit with its `SHA256SUMS` instead of a download. The answers to the questions the docs tell the agent to ask are in the prompt, because no person watches the run: the public URL `http://127.0.0.1:8000`, no TLS proxy, no SMTP server.

Results of 2026-11-20, with the default model of each agent and a subscription login:

| Agent | Model | Passed | Median | Range |
|---|---|---|---|---|
| Claude Code 2.1.322 | `claude-sonnet-5-5` | 5 of 5 | 34 s | 31 to 34 s |
| Codex 0.170.0 | its default | 5 of 5 | 65 s | 47 to 114 s |

A Claude Code run read about 13 thousand new and 200 thousand cached input tokens and wrote about 2.4 thousand, 0.10 USD at API prices. A Codex run read 210 to 390 thousand input tokens, over 90 % of them cached, and wrote under 2 thousand. Each agent followed `install.md` in order, checked the binary against `SHA256SUMS`, installed the unit with `davy systemd-unit` and connected itself, and `davy feedback` was empty after every run.

The first round, judged only by doctor and the test error, passed 5 of 5 for both agents, but in 2 of the 5 Claude Code runs the DSN lived only in the shell that sent the test error, so the app would have sent nothing after a restart. `docs/connect/node.md` said to put the DSN next to the app's other variables, and this app had none. It now says that such an app gets a `.env` loaded by `node --env-file-if-exists=.env` in its `start` script, and the eval starts the app to check it. In the second round all 10 runs did that.

The commands that failed during the runs came from the container or the agent, not from the docs, and each agent recovered on its own: `rg` and `gh` are not installed, `systemctl` without `sudo` finds no D-Bus in the container, and a hand-written MCP request without `Accept: application/json, text/event-stream` got the 406 the MCP specification asks for.

`davy mcp-config` prints the target file and the config together, so Codex cut the TOML out with `sed` or ran `codex mcp add` with the same values. It stays that way: for Claude Code and Cursor the config is merged into a JSON file that may already exist, which an append cannot do, and the output names the file in each case.

### Safety

The agent runs these commands with the person's shell rights. The docs never tell it to put the token on a command line, to disable TLS checks, to widen file permissions or to pipe a download into a shell. The install step downloads the binary, checks it against `SHA256SUMS` and, when `gh` is present, against its build provenance, and only then moves it into place.

### Done means

- Unit tests with literal values: `setup` on an empty and on a prepared directory, the systemd unit `systemd-unit` prints and the launchd job `setup` writes, a `doctor` table where each broken install (open permissions, short token, an agent token's secret in `DIR/token`, server down, plain `http` public URL, refused SMTP) reports its own check and fix, and `mcp-config` for each client.
- `e2e/install.sh` starts a clean Debian container with only the binary, extracts the `sh` blocks from `docs/install.md`, `docs/connect/node.md` and `docs/connect/agents.md` and runs them in order as a user with `sudo`, leaving out a block marked `<!-- e2e: skip, reason -->`. `davy doctor --json` must report every check `ok`, `@sentry/node` sends an error, and the MCP `issue_context` tool returns it.
- An agent eval: Claude Code and Codex, each in a fresh container with a small Node app and nothing but the prompt, finish with the app's test error visible over MCP. Five runs each. The pass rate and the median time go into this section, and a failed run becomes a fix in the docs or the CLI.
- `scripts/check` passes.

## Milestone 8: release 0.1.0

The first version someone can download, verify and run without building it. `RELEASING.md` and the security program in `SECURITY.md` are the spec. This milestone builds what they mark as planned.

### Done means

- `scripts/release X.Y.Z` cuts a release as `RELEASING.md` describes, and refuses to run on a dirty tree, off `main`, behind `origin/main` or with an empty `## Unreleased`.
- A test tag runs the release workflow end to end. Its artifacts verify with `gh attestation verify`, `sha256sum -c SHA256SUMS` and `cosign verify`, and `cargo audit bin` reads the dependency list from a downloaded binary.
- The release workflow passes `zizmor`, pins every action to a SHA, and only its publish job can write.
- A fuzz target exists for every parser in `SECURITY.md`, each ran for at least an hour without a crash, and CI runs each for a few minutes every night.
- One cleanup pass over the whole codebase before the tag: leaky abstractions, copy-paste, wrappers with one caller and workarounds whose cause is gone. Each finding is fixed or recorded as a reason to keep it.
- The internal penetration test report exists, and every critical and high finding is fixed with a test.
- The owner's commits and the release tag are signed and show as verified on GitHub.
- The e2e suite passes against the downloaded release binary and the container image.

### Results

Fuzzing, measured on 2026-11-20 with `FUZZ_CPUS=5 fuzz/docker 3600` on an M-series laptop: all nine targets ran for 3,601 seconds at once, without a crash, a timeout or a memory limit hit.

| Target | Runs | Coverage | Peak RSS |
|---|---|---|---|
| `artifact_bundle` | 11,757,240 | 2,219 | 558 MB |
| `envelope` | 8,242,563 | 7,846 | 592 MB |
| `event` | 11,363,176 | 7,286 | 594 MB |
| `logtail_json` | 13,764,929 | 3,080 | 611 MB |
| `logtail_msgpack` | 7,392,232 | 2,057 | 1,651 MB |
| `otlp_json` | 14,558,134 | 4,147 | 599 MB |
| `otlp_protobuf` | 13,705,341 | 1,800 | 644 MB |
| `sentry_log` | 13,956,866 | 2,499 | 657 MB |
| `sourcemap` | 14,367,734 | 4,191 | 600 MB |

The peak of `logtail_msgpack` is libFuzzer's whole process, not one input: a further 90 seconds with `-malloc_limit_mb=128` found no single allocation over 128 MB.

After the pentest fixes each log parser target also asserts that a body it accepts has a price in `src/heap.rs`. That found three bodies that parsed without one: a protobuf group, invalid UTF-8 inside an unknown JSON field and the MessagePack marker `0xc1`. The server refused all three, with the wrong status. After the fix in `572f846`, `fuzz/docker 60` ran all nine targets without a failure.

The internal penetration test of `e2c7701` is in `docs/security/pentest-0.1.0.md`. It found one high, two medium, seven low and six informational findings. The high and both mediums are fixed with tests, and so are most of the rest. What stays is accepted there with a reason.

The release workflow ran end to end on the test tag `v0.1.0-test.3` (run 44816788766), unsigned, because the repository is private: the four binaries, the image for both architectures, the checksums and the dependency list verified, and the e2e suite passed against a downloaded binary and the image.

The cleanup pass surveyed the code at `7b4fabf` and found 28 items: duplicated code, dead fields, loose visibility and stale docs. 24 are fixed, one in part, in the `refactor`, `fix` and `docs` commits up to `ca05297`. These stay, each for a reason:

- `ErrorEvent::parse` reads the clock itself, because the fuzz targets call it with one argument.
- `create_project` reads the clock itself. `projects.created_at` is never read, so a fixed time would help no test and touch about 20 call sites.
- `IssueDetail.last_seen_ms` stays, because the issue context falls back to it when no event of the issue is stored.
- `http::serve` keeps its six arguments. Taking `serve::Resolved` would make the library depend on a CLI type.
- A `memory()` test helper of a few lines stays in four test files. Small copies like it read more easily in place than through a shared helper.

## Milestone 9: web UI for one team

The CLI and MCP serve agents and whoever lives in a terminal. A team also needs a place to see what broke, read a stack trace, search logs and check a monitor without a shell on the server. This milestone gives one team that place, inside the same binary. Roles are not part of it. Sign-in through the team's own identity provider came later, see [Sign in with OIDC](#sign-in-with-oidc). Agent tokens and the ledger of what agents did came later, see [Agent tokens](#agent-tokens).

A person in the UI reads everything, changes the status of issues and manages their own account. Everything that makes Davy reach a URL or decides who gets in stays on the host: monitors, channels, projects and users are created with the CLI. By default Davy reaches any address (`davy serve --reach any`), because only someone with a shell on the host could type a URL; `--reach public` keeps it to public addresses when the operator types URLs for people they do not fully trust. A form that let every account type one would let every account make Davy fetch internal addresses.

### Shape

- **A single-page app embedded in the binary.** React and TypeScript, built with Vite into `ui/dist/` and embedded at compile time. The browser loads it from `/ui/` and talks to a JSON API under `/ui/api/`. `GET /` redirects to `/ui/`, and `POST /` stays the Logtail route. No Node at run time.
- **Why not server-rendered HTML.** Server-rendered pages need no JavaScript toolchain, and that is their real advantage. The views this milestone needs are interactive: a stack trace that folds frames, filters that change a list without a reload, a log histogram you drag to zoom, keyboard navigation and dialogs that must be accessible. Built by hand, each is a weaker copy of a tested component. With React the UI uses an accessible primitive (Radix) where one is hard to build right, today only the popover of "Resolve in release". The rest is plain elements with roles and keys.
- **Every view state lives in the URL.** Filters, the time range, the selected event and the log query are search parameters. A link from a person, an alert or an agent opens the same view. The CLI prints these links with `--public-url`.
- **The API types come from Rust.** Every API response is a Rust struct with `#[cfg_attr(test, derive(ts_rs::TS))]`, so `ts-rs` is a dev dependency only. `scripts/check` fails when the generated `ui/src/api/types.ts` differs from the committed one, and a round-trip test parses real responses with the generated types.
- **Numbers JavaScript can hold.** A JSON number is exact in JavaScript only up to 2^53. Log times are unix nanoseconds, near 1.7 × 10^18, so the API sends them as decimal strings. Every cursor is an opaque string the server made and the UI passes back unchanged.
- **A binary without the UI still builds.** `ui/dist/` holds only a `.gitkeep` in git. `cargo build` without a UI build serves a page under `/ui/` that says the binary was built without it and names `scripts/ui`. CI, the e2e suite and the release workflow build the UI first.
- **Accounts are a trait.** The routes take an `Accounts` implementation that turns a request into a `Person` or refuses it. The open crate implements it on the SQLite tables below. Code built on this crate can bring its own, with tenants or roles, and reuse the routes and the views. UI reads go through the same library functions as the CLI and MCP, so a scope those functions apply reaches them too.

### People and sessions

Davy has had one secret, the admin token, for agents and `sentry-cli`. People get their own accounts, because a shared password cannot be taken back from one person.

```sql
users(id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, password TEXT, created_at INTEGER NOT NULL)
sessions(hash BLOB PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, created_at INTEGER NOT NULL, used_at INTEGER NOT NULL)
invites(hash BLOB PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, expires_at INTEGER NOT NULL)
```

- An e-mail is stored trimmed and lowercased, so `Ana@x.cz` and `ana@x.cz` are one user.
- `davy user add <email>` creates a user without a password and prints a one-time link, `<public-url>/ui/welcome#<secret>`. The link works for 24 hours and once. The secret sits after `#`, so it never reaches a proxy log, and the page removes it from the address bar (`history.replaceState`) before anything else runs. The page posts it in the body with the new password, and the answer logs the person in. This works without SMTP, and an agent that installs Davy can hand the link to its person.
- `davy user reset <email>` deletes the user's open invites and sessions and prints a new link. `davy user remove <email>` deletes the user, their sessions and invites. `davy user list` prints the users. All four take `--json`. They write from their own process, like `project create`.
- In the UI a person changes their own password, which ends their other sessions, and can log out everywhere.
- Passwords are hashed with Argon2id at the OWASP settings (19 MiB, 2 passes, 1 lane) and stored as PHC strings. A password has at least 12 characters and at most 1,024 bytes, and is not one of the 3,000 most common passwords of that length in the SecLists list of a million, compared without case (ASVS 6.2.4). A login for an unknown e-mail hashes a fixed dummy, so its timing does not say which e-mails exist.

### Login under attack

- A body sent to login, welcome or a password change is read only up to 4 KiB, and only for 5 seconds. A browser sends it with the headers.
- At most two hashes run at once, so hashing never holds more than 38 MiB. Up to 32 more logins wait their turn for at most 3 seconds. A login that finds the queue full, or no slot after 3 seconds, gets `429` with `Retry-After: 1`. The UI pentest found that refusing the third login at once let 30 parallel logins refuse 26 of them. A login or password change still in its backoff wait is refused before it takes a place in the queue, so a guesser who keeps trying cannot hold places that others need. Only the attempt that gets a slot counts, so a busy queue is no failed attempt.
- These bodies pay from no memory budget. A budget bounds nothing for a body smaller than its connection already holds, and slow bodies that spent it refused everyone. In the UI pentest, 800 slow bodies held open made the 2 MiB budget this replaces refuse every login. The 5 second limit ends a slow body instead, and the test `slow_login_bodies_do_not_refuse_a_login` holds 1,000 of them open while a login works.
- After failed logins for one e-mail, the next try is refused with `429` and `Retry-After` for 2^n seconds, up to 15 minutes. Unknown e-mails count the same way, so the answer does not say whether an e-mail exists. The counts live in memory in two tables. Users count by their id in a table that nothing pushes out, which the users of one server keep small. E-mails without a user count by 16 bytes of their BLAKE3 hash in a table of at most 100,000, under about 10 MB, and the oldest goes when it is full. A flood of made-up e-mails therefore pushes out only other made-up e-mails. Until the UI pentest both shared one table that dropped the entry with the fewest attempts, and a second read of the fixes found that this let a guesser push out a user's count after every guess, about 30 guesses a second once the table was full. What a flood still buys: a guesser who raised the wait of an e-mail and then sends 100,000 attempts within it, about 12 minutes at the 140 hashes a second of two slots, learns that the e-mail has no user. A password change in an open session has a count of its own.
- This slows a guesser to a few tries an hour, but it also lets anyone who knows a colleague's e-mail keep them from logging in for 15 minutes at a time. A session already open is not touched, and limits per client address are the reverse proxy's job. Both are written into `SECURITY.md`.

### Sessions and cookies

- A session is 32 random bytes in the cookie `__Host-davy_session` (`Secure`, `HttpOnly`, `SameSite=Lax`, `Path=/`). The database keeps only its blake3 hash. It ends 14 days after its last use and 90 days after login. The lookup joins `users`, so a removed user's session ends even before the cascade runs.
- `Lax`, not `Strict`, because a link to an issue opened from Slack or an e-mail is a navigation from another site. With `Strict` the browser would leave the cookie out and every alert link would land on the login page. A write is a JSON `POST` with an exact `Origin` (below), and `Lax` does not send the cookie on a `POST` from another site.
- The login page takes `next`, the page to open after login. Davy follows it only when it is a path under `/ui/`, so it cannot redirect elsewhere.
- Chrome and Firefox keep a `Secure` cookie from `http://localhost`, so a local Davy works before TLS is set up. Safari does not, and the login page says that it needs HTTPS when the cookie did not stick. Any other host needs the HTTPS that `SECURITY.md` already requires.

### Where the API checks access

- The whole `/ui/api/` router sits behind a `route_layer` that asks `Accounts` for a `Person`. Login, logout and welcome live on a separate router without it. A test lists every route of the app and fails if a `/ui/api/` route outside those three answers without a session.
- A write must have `Content-Type: application/json` and an `Origin` that is exactly the public URL: scheme, host and port. Without a public URL, it is exactly the address Davy listens on. A write without `Origin` is refused. The loopback rule of `/mcp` (`http://localhost:*`) is not enough here, because a cookie is sent to every port of a host. Any dev server on the same machine could then act as the person.
- The `Host` check of `/mcp` applies to `/ui/` too, against DNS rebinding. The `Access-Control-Allow-Origin: *` that ingest answers with is not sent under `/ui/`.
- Logout writes only when its session exists, so a flood of made-up cookies does not fill the writer's UI queue.
- The session is checked before the handler reads the body, and the writer does not check it again. A body of a write is therefore read within 5 seconds or refused, so a session that ends meanwhile, by logout everywhere or a password change, can finish at most a write already on its way.
- The text of an internal error goes to the server log. A browser gets `500` with a fixed message.
- `davy user add` refuses a public URL with plain `http` to a host other than this machine, because the browser would not keep the `Secure` cookie and the new password would cross the network in the clear.
- The session cookie is not accepted on `/mcp` or the upload routes, and the admin token is not accepted under `/ui/api/`. Each caller keeps one credential, as in the table in `docs/architecture.md`.
- Every `/ui/` response carries `Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`, plus `X-Content-Type-Options: nosniff`, `Referrer-Policy: same-origin`, `Cross-Origin-Opener-Policy: same-origin` and a `Permissions-Policy` that turns off camera, microphone and geolocation. `/ui/api/` and `/ui/welcome` answer with `Cache-Control: no-store`.
- No script and no `<style>` element runs inline. React, Radix and Motion set styles through the CSSOM, which this policy allows. A primitive that inserts a `<style>` element, as Radix's scroll lock for modal dialogs does, is not used. The e2e suite fails on any CSP violation the browser reports.

### Untrusted text in the browser

Anyone with a project's public key can send an event, so every title, message, frame, tag, breadcrumb and log line is attacker-controlled text.

- The UI renders it as text only. `scripts/check` fails on `dangerouslySetInnerHTML`, `innerHTML`, `outerHTML`, `insertAdjacentHTML`, `document.write`, `eval(` and `new Function` anywhere in `ui/src`. A grep, not an ESLint plugin, because it is the one rule that matters here and a grep has no dependencies.
- A URL from an event (`request.url`, a link in a breadcrumb) is a link only when it parses as `http:` or `https:`, and it opens with `rel="noopener noreferrer"`. Anything else is shown as text.
- Control characters and bidirectional overrides in a title or message are shown as visible escapes, so a title cannot hide or reorder what it says.
- The browser never loads anything an event names. There are no images, favicons or previews from event data. `img-src` allows only Davy's own origin.
- **Hand to an agent** (see Issue) copies a prompt with the issue's number and the names of the MCP tools, never its title, message or any other event text. Event text in a prompt would let anyone with the public key write instructions into a coding agent that has a shell.

### Reads cost memory too

- The issue view decompresses an event's payload and parses it. It pays for both from the memory budget, priced like an ingest body. It pays for the compressed blob, the decompressed JSON, then twice its parsed size, and gets `429` with `Retry-After: 1` when the budget is held.
- `EventView` keeps at most 256 frames per exception, as symbolication does, 200 breadcrumbs, 200 tags and 64 KiB of any one string. Each cut shows how many more there were. It also keeps 32 exceptions of a chain, 32 contexts, 200 fields of the user, of a context or of a breadcrumb, and 32 source lines either side of a frame's line, so no list of an event is unbounded.
- At most 8 log searches and histograms run at once, shared by every person. Another one gets `429` with `Retry-After: 1`, and the UI tries again.

### Writes go through the writer

Inside the server only `store::Writer` writes SQLite. The writer queue gains these jobs, each answered when it commits:

- `SetStatus { issues, status }` for resolve, resolve in a release, ignore and reopen, of one issue or up to 500 at once in one transaction, so a bulk change never half applies. `issues` is sorted, without duplicates and holds 1 to 500 ids by construction. The time of a resolve is part of `status`, `Resolved { in_release, at }`, since only a resolve has one. One missing issue refuses the whole change with `no issue {id}`. It replaced `Resolve`, and the MCP tool `mark_fixed` and `davy resolve` use it too.
- `Login { user, hash, at }`, `Logout { hash }`, `LogoutAll { user, except }`, `Welcome { invite, password, session, at }` and `SetPassword { user, password, keep }`.
- `Touch { hash, at }`, which writes a session's `used_at` at most once an hour.
- `Recorded { job, entry }`: one of these with the ledger row that records who made it, written in the same transaction: a person's change from the web UI, and an agent's change that deletes data, see [Ledger](#ledger).
- `SetRetention(change, by)` for how long a project keeps its logs and errors, from `POST /ui/api/retention` (`By::Person`) and the MCP tool `set_retention` (`By::Agent`, or `By::Unlocked` for a token a person unlocked). An unknown project refuses the change with `unknown project "slug"`, and an agent's change that keeps either kind shorter than now with the reason, which names the days the project keeps and, where the server's maximum holds them below its setting, that setting too. The writer decides, so two changes at once cannot slip a shorter one past the check.

During an error storm the ingest queue is full, and that is when the team needs the UI most. The writer takes UI jobs from a second queue of 64, so a full ingest queue does not refuse a login or a resolve. UI jobs go first, but take at most half of a batch of 64 while ingest waits, so people who keep writing cannot stop ingest either.

### Views

The API pages with a cursor, never an offset, so a page costs the same at row 50 as at row 500,000. A list cursor is the sort's letter, its key and the issue id, such as `e12.345`, and the list refuses a cursor made for another order. Times in the API are RFC 3339 strings in UTC with milliseconds. Only a log line also carries its nanoseconds, as a decimal string.

The routes, all behind the session:

| Route | Answer |
|---|---|
| `GET /ui/api/me` | `Me`, the person logged in |
| `GET /ui/api/projects` | `Project[]`, by slug, each with its newest 50 releases |
| `GET /ui/api/issues?sort&project&status&environment&release&q&cursor` | `IssuePage`, 50 issues with the hourly counts of the last 24 hours |
| `POST /ui/api/issues/status` | `StatusChange` in, `204` out |
| `GET /ui/api/issues/{id}` | `IssueView`, the issue, its hourly counts and its releases |
| `GET /ui/api/issues/{id}/events?cursor` | `EventPage`, 50 events newest first, each saying whether its payload was kept |
| `GET /ui/api/issues/{id}/event?event` | `EventView` of that event, or of the newest kept one |
| `GET /ui/api/issues/{id}/logs?event` | `Logs` around that event, as `issue_context` finds them |
| `GET /ui/api/logs?q&from&to&project&level&before&after` | `LogPage`, 100 logs newest first and the cursor of the page before |
| `GET /ui/api/logs/histogram?q&from&to&project&level` | `LogHistogram`, the matches counted in at most 200 round buckets |
| `GET /ui/api/traces/{trace_id}?at&project` | `TracePage`, see "Web UI" under "Traces" |
| `GET /ui/api/traces/{trace_id}/spans/{span_id}?at&project` | `SpanPage`, one span with every attribute |
| `GET /ui/api/usage?view&project&since&top` | what `davy usage --json` prints, see [The usage page](#the-usage-page) |
| `GET /ui/api/usage/days?project&since` | `UsageDays`, each project's counts per UTC day, see [The usage page](#the-usage-page) |
| `GET /ui/api/tokens` | `AgentToken[]`, every agent token by name, revoked ones too, never a secret or hash |
| `POST /ui/api/tokens` | `TokenChange` in (`level`, `unlock`, `lock` or `revoke` of one token by name), `AgentToken[]` out |
| `GET /ui/api/ledger?actor&before` | `LedgerPage`, 50 rows newest first, every actor in the ledger and the `before` of the page before, see [Ledger](#ledger) |

A route takes only the query keys it names, each at most once, and answers `400` naming the keys it takes. The project filter takes a slug. Environment and release filter through `issue_tags` (see "Load check"). There is no list of environments, since it would need a scan of every event, so environment is typed. Writes answer `404` when an issue is missing, without a read before the write, because the writer already refuses the whole change.

**Issues** (`/ui/issues`). A list of issues sorted by last seen, event count or first seen. Filters are project, status, environment, release and a text match on title and culprit. Each row shows title, culprit, level, status, event count, first and last seen, and a bar chart of the last 24 hours from `issue_hourly`. Select several issues to resolve, ignore or reopen them at once. Two covering indexes serve every filter and sort (see "Load check").

**Issue** (`/ui/issues/{id}`). The issue with its status actions: resolve, resolve in a release, ignore, reopen. The selected event (the latest by default) shows the exception chain with its frames (in-app frames open, the rest folded, the symbolicated position and context lines), breadcrumbs, tags, the request, the user, runtime, OS and browser. Then the events of the issue to step through with `[` and `]`, the releases it was seen in, and the logs around the event that `issue_context` finds. The compaction `issue_context` does for agents drops frames and fields to save tokens. The UI reads the payload through its own pure function from payload JSON to an `EventView`, with the limits above, tested on the captured fixtures. **Hand to an agent** copies a prompt that names the issue and the MCP tools `issue_context` and `mark_fixed`. This is the agent-first loop, started from the place a person found the error. The stepper moves only through events whose payload Davy kept (the first 50 of an issue, then every 100th), and says so under it, because the others have no payload to show.

**Logs** (`/ui/logs`). The query syntax of `davy logs`, a time range, project and level filters. Above the results is a histogram of matches over the range, from a new `logs::store::histogram`, at most 200 buckets. Drag across it, or pick one bar, to zoom the range to those buckets, and `Esc` zooms out. Results are newest first and page backwards. A row opens to show every attribute, and each attribute has a button that adds the query for its value, such as `attributes.order\.id:"ord-1001"`, to the search. **Live** asks for logs newer than the last one every 2 seconds while the tab is visible, and the histogram redraws every 10 seconds. Polling, not a held connection, so a proxy needs no streaming setup and a hidden tab costs nothing. A range that ends now is read as of the moment it was picked, so the list and the histogram count the same logs until Refresh.

- **Times.** `from` and `to` are nanoseconds since 1970, both ends included. Without `from` the range is the hour up to `to`, and without `to` it ends now.
- **Paging.** A page is the newest 100 matches. Many logs can share one nanosecond, so the cursor of the page before is the oldest time on the page and how many logs at that time the page showed, such as `1763600000123456789.3`. The next page reads up to that time and skips them. A cursor steps over at most 10,000 logs at one nanosecond. Past that the next page starts a nanosecond earlier, so paging never stops, and the rest of the logs at that nanosecond are not shown. A cursor older than `to` is ignored, so it skips nothing in another window.
- **Live** sends `after`, the time of the newest log it has less 2 seconds, because a log can be committed after its own time. The answer is the newest 100 logs after it, and the UI drops the ones it already shows. When the answer is full, more arrived than a page holds, and the page replaces the list instead of joining it. After 500 rows live starts the list over from the newest page.
- **The histogram** picks the narrowest round step from a fixed list, such as 500 ms, 15 s, 5 min or 6 h, from 1 ms up to 14 days, that splits the range into fewer than 200 buckets, and starts the first bucket at a multiple of the step, so the bars sit on round times. It counts with its own collector over the `ts` fast field of each daily index the range touches. tantivy's histogram aggregation works in `f64`, which holds a time of today only to the nearest 256 ns, so a bucket edge could take a log from its neighbour.
- **Load.** A log search or histogram runs on the blocking pool and holds one of 8 search places. A ninth at once answers `429` with `Retry-After: 1`, which the UI waits out, so a few open tabs cannot take every core from ingest.

**Uptime** (`/ui/monitors`). Monitors with their state, last check or ping and the response times of the last 24 hours from `checks`, each hour as a cell with a table form. A monitor's page (`/ui/monitors/{id}`) adds 7 and 30 day uptime, never rounded up so 99.999% does not read as 100%, its newest incidents with reasons, the newest checks of an HTTP monitor, and for a heartbeat the last ping and when it is late. Monitors are added with `davy monitor add`, so the empty list shows that command.

**Alerts** (`/ui/alerts`). Channels with their kind, project and host, how many notifications wait, failed or were dropped, apart from the dropped notices of monitors made by check-ins, and the notifications newest first with their delivery state, tries, when they were sent or retry next, and the last error. The rail filters by channel. A channel's URL path and secret are never shown.

**Tokens** (`/ui/tokens`). The agent tokens, live ones first, each with its level as three buttons (read, triage, full; each names what it adds), whether destructive changes are unlocked, by whom and since when, when it was last used, and **Revoke**. **Unlock** works only on a token of level `full` and asks first, saying what the agent may then delete; **Revoke** asks too. A refused change shows Davy's reason under the table. Revoked tokens follow, dimmed, kept so the ledger still names them. Tokens are added with `davy token add`, which prints the secret once, so the empty page shows that command and the page never shows a secret. Each change goes to the writer with its ledger row as one job, so the row names the person and says whether it was done or why not: `404` for a token that is missing or revoked, `409` for an unlock of a token below `full`, `400` for a name that is no token name.

**Ledger** (`/ui/ledger`). The ledger, newest first, 50 rows a page with **Load older changes**: when, the actor and the name the MCP client gave itself, shown as `client says NAME` as nothing verifies it, the action, the target with a link to its issue or project, the outcome (`error` and `denied` stand out) and the summary with how many times it repeated. The rail filters by actor, with every actor the ledger names, and `?actor=` keeps the filter in the address. A row's actor links to that filter. The page asks again every 30 seconds.

**Projects** (`/ui/projects`). The server's public URL and its Logs, OpenTelemetry and MCP endpoints, then each project's DSN and key, each with a copy button, and the setup code from `docs/connect/` for the SDK picked in a tab list (Node, the browser, Python, Go, Logtail, OpenTelemetry). The project and the SDK are in the URL.

**Account** (`/ui/account`). Change the password, which logs out every other session, and log out every other session without a change.

**Setup** (`/ui/setup`). What the install by prompt has done so far, for the person who pasted the prompt and waits for the agent. The idea comes from Sentry's agent-first onboarding page, which lists the steps the agent reports. Davy lists only what it saw itself, so no step shows done unless it happened: the agent connected (the first `/mcp` request with the admin token), a project exists, the first error arrived, a frame was symbolicated with an uploaded source map, the first log arrived, a monitor exists and a channel delivered a notification. The first four are required, the rest optional. A step that is not done shows the command that does it or points to **Projects**, which has the code for each SDK, and an optional one says "Not set up", not a failure. A step that turns done is announced to a screen reader. The first `/mcp` request is the only fact not already in a table, so it gets one: `firsts(what TEXT PRIMARY KEY, at INTEGER NOT NULL)`, written once by the writer. The page asks again every 2 seconds while the tab is visible, like **Live**. `/ui/` opens on it until the first error arrives, so the link `davy user add` prints lands there. For this, `docs/install.md` moves `davy user add` to right after the server answers: the agent hands the person the link first, so they can watch the rest.

### What it looks like

The look was decided on a prototype of the issue page and the issues list, built on fixtures from the e2e SDKs. Of three directions the owner chose the one called Instrument. It should feel like calm, exact test equipment for someone who triages hundreds of issues. The prototype is in [`docs/ui-prototype/`](ui-prototype/index.html) and opens from disk with no server. Its issues 1 to 4, 9, 10 and 14 come from the e2e fixtures, the rest and every hourly count are made up. The layout, the density and the heat strip of Instrument stay. Its colors, type and mark later moved to those of the website, so the app and the site read as one product. The app follows these rules:

- It is a tool people read for hours. Information density beats decoration, body text is a plain sans, and a monospace face is for code, stack traces and log lines only.
- Light and dark follow the system setting, each with its own palette. There is no theme toggle.
- Icons are a small set drawn for Davy, not a generic icon package.
- Every chart has a table form, identity is never color alone, and each chart palette passes a color-vision check in both themes.
- Motion is short and serves a change of state: a folded frame opening, a row leaving a list after resolve. CSS transitions do it, with no motion library. Nothing is hidden behind an entrance animation, and `prefers-reduced-motion` turns motion off.
- WCAG 2.2 AA. Every action works from the keyboard: `/` searches, `j` and `k` move through a list, `x` selects, `r`, `i` and `o` resolve, ignore and reopen, `Enter` opens, `Esc` closes.

**Layout.** A list view has three regions. A left rail of about 190 px holds the projects, the status and environment filters, and the sort, which the browser remembers. Every sort is newest or largest first, and the rail shows no counts per project, because the list API answers pages and no totals. The middle is the list in rows of 30 px, with the columns that **Views** names. A right inspector of about 310 px shows the row under the cursor without leaving the list: the title, the culprit, the nearest in-app frame with its crash line and source-map origin, counts, first and last seen, the releases and the 24-hour strip. `Enter` opens the issue page. It keeps the rail and gives the event the rest of the width, with tags and contexts as a two-column grid of keys and values, never chips. A bar at the bottom names the keys of the view. A narrow window loses the inspector first, then folds the rail behind a button. On a phone the views scroll inside the bar, so the page never scrolls sideways.

**The heat strip.** It is the one signature of the look. The last 24 hours of an issue are 24 small cells in one hue, light to dark, on one scale for every row. In a column of rows the eye finds a spike without reading a number. Hover or the arrow keys read out the hour and the count, and the same numbers sit in a visually hidden table. The issue page shows the strip large, with an hour axis and the count in each cell. Cells with few events stay faint on purpose, at the 2:1 against the surface that the ordinal check asks, and their counts are in the readout and the table.

**Color.** The app wears the same night as the website: warm dark surfaces, cream ink and brass. Dark is that night; light is daylight paper with deep brass ink, a tint of the same brass rather than a cream sheet. Brass is the one accent, for focus, the cursor row, links and the selected state. Regions part by tone, the rail and the panels a step off the list surface, not by a border on every box. The bar ends on an engraved brass rule, brightest under the mark. Shadows only lift tooltips and popovers. Contrast measured against the list surface, and the lowest on the cursor row:

| Token | Light | Dark | Contrast (light, dark) | On the cursor row |
|---|---|---|---|---|
| list surface | `#fdfcfa` | `#13110e` | | |
| rail | `#f5f2ec` | `#0d0c0a` | | |
| panel | `#f7f4ee` | `#1c1813` | | |
| ink | `#1e1913` | `#f4f2ee` | 17.0, 16.9 | 13.8, 13.3 |
| muted ink | `#595145` | `#aea89f` | 7.6, 8.0 | 6.2, 6.3 |
| faint ink | `#665e52` | `#9a948a` | 6.2, 6.3 | 5.1, 4.9 |
| accent, brass | `#6e5b2b` | `#e2c287` | 6.4, 11.0 | 5.2, 8.7 |
| focus ring | `#6e5b2b` | `#ecd09a` | 6.4, 12.6 | |
| cursor row | `#f2e4c4` | `#2f2619` | | |
| alarm (fatal, error) | `#ad1f3a` | `#ef6f7a` | 6.8, 6.5 | 5.5, 5.1 |
| warning | `#a04100` | `#fb8f4c` | 6.3, 8.2 | 5.1, 6.5 |
| ok | `#2a6e40` | `#86c79c` | 6.0, 9.6 | 4.9, 7.6 |
| heat, empty to peak | `#efeae0` to `#4a2c0e` | `#221e17` to `#f8dc9f` | | |

Every text color keeps at least 4.5:1 on the cursor row and on a button too. Fatal and error share the alarm color, and info uses the muted ink. The status colors keep away from brass: warning is an orange and alarm a rose red, at an OKLab distance from the accent of 10.2 and 16.6 in light and 11.9 and 19.5 in dark (measured, ×100). Each level still has its own drawn mark and its word next to it. The primary button is a brushed brass key with dark ink, `#1f1408`, the same in both themes, at 7.0:1 on its darkest stop. The heat strip is one brass hue, light to dark, and passes the ordinal check of the dataviz validator in both themes: monotone lightness, a visible gap between steps, and its first step at 2:1 or more against the list surface. The eight series hues of the usage chart did not change and pass the categorical check against both new surfaces.

**Type.** Three faces the binary serves itself, never from a CDN, all under the SIL Open Font License and subset to Latin: Mona Sans at 13 px for text, Hubot Sans at a width of 108 and weight 600 for page titles and the name, and Commit Mono for code, frames, ids and times. Tabular figures for every count. Weight and size make the hierarchy below the titles. The subsets carry their own family names, as the license asks of a modified font, and `ui/src/fonts/README.md` says how they were made. Together they weigh 92 KB, and `scripts/ui-pack.mjs` fails a build whose fonts pass 100 KB.

**Marks.** The Davy mark is the brass safety lamp with its flame lit that heads the README, drawn on a 16 grid, in the same colors per theme. Login, welcome, setup and the page for a wrong address hang it in a lit window drawn as a brass engraving, its sill on an engraved line. The working pages carry only the small lamp, in the bar and above an empty list, and nothing on them moves. The tab icon is the same lamp in fixed colors. Icons for levels, statuses, folding, copying and the source-map origin are drawn for Davy.

### Front-end dependencies

npm is a supply chain of its own, and Davy is a security product. The rules:

- pnpm with a frozen lockfile. Dependency install scripts do not run (pnpm's default), and a version newer than 7 days cannot be added (`minimumReleaseAge: 10080`, in minutes). That setting checks a version when it enters the lockfile, not again later.
- A short list of runtime dependencies, each named here with the reason: `react` and `react-dom`; `@tanstack/react-router` for typed search parameters; `@tanstack/react-query` for cached API reads; `@radix-ui/react-popover` for the one popover, with focus and dismissal done right. No chart library: the log histogram is at most 200 SVG bars drawn in about 200 lines, where `uplot` would add about 50 KB. Uptime decides again when it arrives. No CSS framework and no motion library: one plain stylesheet holds the tokens of "What it looks like", and CSS transitions are enough for the motion it allows. A new runtime dependency needs a line in this list.
- `scripts/check`, and so CI, fails on any known vulnerability in `ui/pnpm-lock.yaml` (osv-scanner), and on a license outside MIT, ISC, BSD, 0BSD, Apache-2.0 and Unlicense in a package that ships in the bundle (`scripts/ui-licenses.mjs`). Unlicense is there for `isbot`, which the router brings. The release SBOM lists the npm packages next to the crates.
- At most 200 KB of JavaScript compressed for the first load, checked by `scripts/ui-pack.mjs` on every build. It writes a Brotli copy next to each text file, and Davy sends that copy with `Content-Encoding: br` and `Vary: Accept-Encoding` when the browser accepts `br`. Assets carry content hashes and are served with `Cache-Control: immutable`. `index.html` is never cached. The fonts count apart, at most 100 KB together, and the binary grows by at most 2 MB.

### Order of work

1. Accounts and sessions: the tables, `davy user`, the writer jobs and their second queue, login, logout, welcome, `Accounts` and the route layer, the security headers and the `/ui/` serving with the no-UI page. Contract tests first.
2. The design prototype of the issue page and the list, then the direction written here.
3. The app shell, then Issues and Issue.
4. Logs with the histogram and live.
5. Uptime, Alerts, Projects, Setup and Account.
6. An internal pentest of the UI routes, recorded in `docs/security/`, before the release that ships the UI.

### Not in this milestone

Creating monitors, channels, projects and users from the UI, which needs roles and a public-only `Reach` for URLs typed in a browser. Dashboards and saved queries, alert rules beyond channels, traces, more than one team, roles, SSO (it came later, see [Sign in with OIDC](#sign-in-with-oidc)), translations, and a mobile layout beyond a readable single column.

### Done means

- Contract tests with literal values: every `/ui/api/` route answers `401` without a session, with an expired one and with one of a removed user; a write answers `403` with an `Origin` on another port of the same host, without `Origin` and without JSON; login answers the same way for a wrong password and an unknown e-mail, and `429` at once when both hash slots are busy; a welcome link works once and not after 24 hours; `next` outside `/ui/` is ignored; the admin token is refused under `/ui/api/` and the cookie on `/mcp`; every `/ui/` response carries the headers above and no `Access-Control-Allow-Origin`.
- A store test: a bulk `SetStatus` of 500 issues commits all or none, and a login commits while the ingest queue is full.
- Unit tests: `EventView` from each captured fixture gives the exact frames and fields, and cuts an event with 10,000 breadcrumbs to 200 with the count of the rest; the log histogram counts a known set of logs across two daily indexes into the right buckets; a link from an event is a link only for `http` and `https`; a log time of `1763600000123456789` survives the round trip through the API and the generated types.
- `e2e/ui.spec.ts` runs Playwright against the built binary: `davy user add`, open the link, set a password, see the issue a real Sentry SDK sent, read its in-app frame, resolve it, find a log with a query and zoom the histogram, open a monitor, change the password. axe-core reports no violation on any view, and the browser reports no CSP violation. The issues part runs today, after the Sentry SDKs have sent their errors: it checks axe in light and dark on the welcome, list, issue and login views, and resolves the sentry-node-7 `TypeError` with `r`, so the later steps of `e2e/run.sh` keep the other three issues. The log step runs since the Logs page: it finds a log by an attribute, adds a search from an attribute button, zooms by dragging across the histogram, and sees a log sent while live is on appear within 6 seconds. The monitor and password steps join when their views do. axe checks after colour transitions end, because a button half way through its fade fails contrast.
- A load check: the issues list and the log search each answer in under 100 ms at the 95th percentile with 100,000 issues and 10 million logs in the data directory, measured and recorded here. Both halves are in "Load check" below.
- `scripts/check` passes, including the type diff, the lint ban, osv-scanner and the bundle budget.

### Load check

`bench/load-issues.sh` fills a store with 100,000 issues in 10 projects, 3 events each, and times 200 requests to `GET /ui/api/issues` per case over one keep-alive connection. Measured on 2026-11-23 on the developer laptop with a release build, load average about 5 from other work:

| Case | p95 before | p95 after |
|---|---|---|
| unresolved, last seen (the default view) | 8 ms | 0.5 ms |
| unresolved, most events | 80 ms | 5.9 ms |
| unresolved, first seen | 87 ms | 6.4 ms |
| one project, unresolved, most events | not measured | 0.7 ms |
| text in title or culprit, many hits | 101 ms | 7.6 ms |
| text, one hit | 110 ms | 6.0 ms |
| text of two characters, no hit | not measured | 29.8 ms |
| environment `staging` | 338 ms | 3.4 ms |
| release `v1.7` | 487 ms | 1.1 ms |

Before is the schema of `1caa0be` on the same data. After, the worst case is 29.8 ms. Three changes, all in migration 7:

- **Two covering indexes instead of one per sort.** `issues(status, last_seen, event_count, first_seen)` and the same led by `project_id` hold every sort key, so the ids of a page come from the index alone and only those 50 rows are read from the table. Davy never runs `ANALYZE`, and without statistics SQLite picked the old `(project_id, status)` index for a status filter and sorted every row in a temporary tree. One index per filter and sort pair would be faster still on the sorts but costs nine index writes on each event that bumps an issue.
- **A trigram full-text index for text.** `issues_text` is an FTS5 table over `title` and `culprit`, kept in step by triggers. A search of three characters or more matches the phrase there, ignoring case, also outside ASCII. A shorter search cannot use trigrams and scans the rows, ignoring ASCII case only: 29.8 ms when nothing matches, sub-millisecond when 50 rows match early.
- **Tags rolled up per issue.** `issue_tags(key, value, issue_id)` holds each environment and release an issue's events named, written by a trigger on `events`. The filter was an `EXISTS` over the issue's events for each issue.

What it costs. A Python prototype on the same data measured an event that bumps an issue at 24 µs before and 31 µs after, warm. The first start after the upgrade builds the text index and reads every event once for the tags: about 3 s for 100,000 issues and 300,000 events. A page still walks an index past the rows it does not show, so that work grows with the store. At 1,000,000 issues the slowest cases should take about ten times as long (a guess, not measured).

The first measurement ran under `taskpolicy -b`, which put the server on the background CPU and I/O class. Every case came out about five times slower: 49 ms instead of 8 ms for the default view. Benchmarks run at normal priority, and the script says so.

`bench/load-log-search.sh` writes 10,000,000 pino-shaped logs spread over the last 24 hours in 4 projects straight into the log store (`examples/fill_logs.rs`, 86 s, 1.3 GB in two daily indexes), then times 50 requests per case over one keep-alive connection. Measured on 2026-11-23 on the same laptop, release build, load average about 5:

| Case | Rows | p95 |
|---|---|---|
| page, last hour | 100 | 9.3 ms |
| page, whole 24 hours | 100 | 33.9 ms |
| page, 21 pages back | 100 | 34.6 ms |
| page, one project | 100 | 14.7 ms |
| page, errors | 100 | 9.0 ms |
| page, text `timeout` | 100 | 8.2 ms |
| page, `res.statusCode:500 AND req.method:post` | 100 | 13.9 ms |
| page, text with no hit | 0 | 5.8 ms |
| live, nothing newer | 0 | 1.9 ms |
| histogram, last hour | 406,727 | 4.7 ms |
| histogram, whole 24 hours | 9,990,060 | 46.4 ms |
| histogram, errors | 299,795 | 19.1 ms |
| histogram, text `timeout` | 299,795 | 7.7 ms |
| histogram, one project | 2,495,530 | 20.5 ms |

The worst case is 46.4 ms, counting every log of the day. A page sorts by the `ts` fast field and reads only the 100 documents it returns. The histogram reads the `ts` column of every match, so it grows with the matches, not with the store: about 4.6 ns per log here.

## What else the SDKs send

The SDKs send more than errors and logs. Three of those items say something an agent cannot learn elsewhere, so Davy keeps them in SQLite, where `sql` reads them.

**Client reports.** An SDK counts what it threw away before sending, per reason and category, and sends the counts in a `client_report` item every minute or so and on flush: errors `before_send` returned `null` for, transactions the sample rate skipped, logs a full queue lost, envelopes refused with `429`. Without them, an app that reports no errors looks healthy even when its `before_send` drops everything. Davy adds the counts up per project and UTC day:

```sql
client_reports(day INTEGER, project_id INTEGER, reason TEXT, category TEXT, quantity INTEGER,
               PRIMARY KEY(day, project_id, reason, category)) WITHOUT ROWID
```

`day` is midnight UTC in unix milliseconds, so one row grows by addition and a busy app adds a few rows a day. A reason or category must be at most 64 characters of `a-z`, `0-9` and `_`, which every name the SDKs send is. Rows are kept 90 days and the sweep deletes older ones. Reasons that start with `davy_` are Davy's own: it writes them for items it refused itself, such as `davy_rate` for a check-in past its rate limit or `davy_daily_cap` for a session past the daily cap. An SDK's entry with such a reason is skipped, so no one who holds a DSN can add to Davy's own counts.

**User feedback.** The SDKs' feedback widget and `Sentry.captureFeedback` send a `feedback` item, an event whose `contexts.feedback` holds `message`, `name`, `contact_email`, `url` and `associated_event_id`. Older SDKs send a `user_report` item with `event_id`, `comments`, `name` and `email`. Both become one row:

```sql
user_feedback(id INTEGER PRIMARY KEY, project_id INTEGER, received_at INTEGER, event_id TEXT,
              issue_id INTEGER, message TEXT, name TEXT, email TEXT, url TEXT)
```

`issue_id` is looked up when the row is written, from the event it names in the same project, so `issue_context` reads an issue's feedback through an index instead of joining every event of the issue. The SDK sends the error first and the user answers later, so the event is almost always there. Feedback that arrives before its event, or names an event Davy did not store, stays unlinked and is still in `sql`. Text is trimmed, control characters become spaces and each field is cut to its limit in the table under [Sizes and counts](#sizes-and-counts).

**Safety.** The DSN of a browser app is public, so anyone can send both items. What they can do with it:

- Fill `user_feedback` with up to 1,000 rows per project and day, at most about 26 MB a day when every field is at its limit in four-byte characters. Past that, feedback is refused and counted in `client_reports` under the reason `davy_daily_cap`, so an operator sees the flood.
- Add up to 100 made-up reason and category pairs per project and day. Counts of pairs that already exist keep growing, so a real SDK's reports still land.
- Inflate counts. A report says what an SDK claims, not what happened, and the docs say so.

Both items count against the request memory budget while they are parsed, like events. The writer stores them after the envelope's event, so a full queue costs a report or feedback, not an error. The e-mail and name a user typed are personal data. The `sql` tool and `issue_context` show them to whoever holds the admin token, the same people who can already read event payloads with user data in them.

**Sessions.** Release health asks how many sessions of a release crashed. Browser and mobile SDKs send a `session` item when a visit or an app run starts, again on its first error or a crash, and when it ends. Server SDKs count requests instead and send a `sessions` item with counts per minute (`exited`, `errored`, `crashed`, `abnormal`) about once a minute and on flush. Both name a `release` and an `environment`, and a session names the user as `did`. Davy adds them up per project, hour, release and environment:

```sql
release_sessions(project_id INTEGER, hour INTEGER, release TEXT, environment TEXT,
                 started INTEGER, errored INTEGER, crashed INTEGER, abnormal INTEGER,
                 PRIMARY KEY(project_id, hour, release, environment)) WITHOUT ROWID
release_users(day INTEGER, project_id INTEGER, release TEXT, environment TEXT, user INTEGER, flags INTEGER,
              PRIMARY KEY(day, project_id, release, environment, user)) WITHOUT ROWID
session_seen(project_id INTEGER, sid BLOB, flags INTEGER, started INTEGER,
             PRIMARY KEY(project_id, sid)) WITHOUT ROWID
```

- **Each session counts once.** One session arrives as several updates, each with the whole state so far. `session_seen` keeps the flags already counted for each session id (started, errored, crashed, abnormal), and an update adds only the new ones. A session first seen in a later update still counts as started, so a lost first update costs nothing. The row keeps the start the first update named, and later updates cannot change it, so they can neither move the session to another hour nor keep its row alive. The row goes when that start is more than 5 days old, the same moment the session stops being accepted, so a replay after that is refused instead of counted again.
- **The hour is when the session started**, not when the update came, so a crash an hour into a session lands in the session's hour. A session that started more than 5 days ago or over an hour ahead is refused and counted in `client_reports` as `davy_out_of_window`.
- **`errored` includes `crashed`**, as the SDKs count them. Crash-free sessions are `100 * (started - crashed) / started`, floored to two decimals.
- **Users** come only from `did`. Davy stores the first 8 bytes of BLAKE3 over the project id and the id, so the table holds no e-mail or user name and the same person in two projects is two values. A user counts once per release however many days they come back. `flags` remembers whether any of their sessions errored or crashed that day.
- **Retention** is 90 days for `release_sessions` and `release_users`. The sweep deletes older rows.

`release_health` sums these per release and environment since `since` and joins the users of the same days. A release with sessions from a server SDK only has no users and `crash_free_users: null`.

**Safety of sessions.** The DSN of a browser app is public, so anyone can send sessions and lower a release's crash-free rate. Davy bounds what that costs:

- At most 1,000,000 started sessions per project and UTC day, summed over `release_sessions`. Past that, new sessions are refused and counted in `client_reports` as `davy_daily_cap` with category `session`. Updates to sessions already counted, an error or a crash, still land.
- At most 100 release and environment pairs per project and hour, so made-up release names cannot grow the table without end. A pair that exists keeps counting.
- At most 100 counts per `sessions` item and 1,000,000 per count, and a release of at most 200 printable characters, an environment of at most 64.
- `session_seen` holds one row per session counted and drops it 5 days after the session started, so a project holds at most about 6 million rows, the daily cap over the window.

What it cannot stop is someone who sends crashes for a release that exists. The counts are what SDKs claimed, as with client reports.

## Cron check-ins

A cron job instrumented with a Sentry SDK (`Sentry.withMonitor`, `Sentry.captureCheckIn`) sends `check_in` envelope items. Davy maps them onto heartbeat monitors, so the job gets the same incidents and alerts as a job that pings `/api/heartbeat/<token>`. The reference is Sentry's docs (develop.sentry.dev, Check-Ins; docs.sentry.io, Crons). The fixtures in `e2e/fixtures/sentry-node-10-checkins/` and `sentry-node-7-checkins/` are what the SDKs send.

### Wire protocol (what we accept)

```json
{"check_in_id": "570f34923dae4c8cbd32c19651a1e363", "monitor_slug": "nightly-report", "status": "in_progress",
 "release": "jobs@1.2.0", "environment": "production",
 "monitor_config": {"schedule": {"type": "crontab", "value": "0 * * * *"}, "checkin_margin": 2, "max_runtime": 10, "timezone": "Europe/Prague"}}
{"check_in_id": "570f34923dae4c8cbd32c19651a1e363", "monitor_slug": "nightly-report", "status": "ok", "duration": 0.0000236}
```

- `status` is `in_progress`, `ok` or `error`. `duration` is in seconds. `schedule` is a crontab of 5 fields or `{"type": "interval", "value": 2, "unit": "hour"}` with unit `minute`, `hour`, `day`, `week`, `month` or `year`. `checkin_margin` and `max_runtime` are minutes. `timezone` is an IANA name.
- `release`, `environment`, `contexts` and the alert thresholds (`failure_issue_threshold`, `recovery_threshold`) are ignored. One monitor per slug serves every environment.
- An all-zero, missing or malformed `check_in_id` means "the open run, whichever it is".

### Data shapes

```rust
struct CheckIn { slug: MonitorSlug, status: Status, id: Option<CheckInId>, duration: Option<Duration>, config: Config }
enum Status { InProgress, Ok, Error }
enum Config { Absent, Valid(MonitorConfig), Invalid }          // Invalid still pings a known monitor
struct MonitorConfig { schedule: Schedule, margin: Duration, max_runtime: Duration }

// The one shape a heartbeat's expectation can take. Stored as every_s, or months and zone, or cron and zone.
enum Schedule {
    Every(Duration),                                     // minute, hour, day, week intervals, and CLI heartbeats
    Months { n: u32, zone: Zone },                       // month and year intervals, calendar months in the zone
    Cron { spec: Crontab, zone: Zone },
}
enum Source { Cli, Sdk }                                 // who owns the monitor's settings
```

`Crontab` is a parsed 5-field expression: minute, hour, day of month, month, day of week. Each field is `*`, a number, a range `a-b`, a step `*/n` or `a-b/n`, or a comma list of those. Months take `JAN`..`DEC`, days `SUN`..`SAT`, and day 7 is Sunday like 0. `@yearly`, `@annually`, `@monthly`, `@weekly`, `@daily`, `@midnight` and `@hourly` stand for their expressions. When both day fields are restricted, a day matches either one, as in Vixie cron. An expression that can never match, such as `0 0 31 2 *`, is refused when it is parsed. The parser is pure and the schedule computes times without a clock: `Schedule::next(after)` is the first scheduled instant after `after`.

A crontab time that a DST change skips runs at the same offset as before the change (02:30 on the spring day in Europe/Prague is 03:30 CEST), and a time that happens twice runs once, at the first. That is what jiff calls the compatible conversion and what most cron daemons do.

### Monitors from check-ins

- A check-in for a slug that the project has no monitor for creates one when it carries a valid `monitor_config`: a heartbeat monitor named after the slug, owned by `Source::Sdk`, with no token. A later check-in with a config updates the schedule, margin and maximum runtime of an `Sdk` monitor.
- `davy monitor add <project> <name> --heartbeat --slug <slug>` makes a `Cli` monitor that takes check-ins for that slug. Check-ins ping it but never change it: its expectation stays `--every` and `--grace`, and a `monitor_config` is ignored. An operator who wants senders unable to change a monitor makes it this way.
- `ok` is a ping, `error` a failure ping, as on the heartbeat route. `in_progress` starts a run and records no check, so it neither raises nor resolves an incident.
- The expectation after an `ok` or `error` at time `t`: `Every(d)` expects the next by `t + d + margin`, `Months` by `t` plus `n` calendar months in the zone plus margin, and `Cron` by `next(t + margin) + margin`. The `+ margin` inside `next` makes a run that starts up to `margin` early count for that scheduled time, not the one after it. A `Cli` monitor uses its grace as the margin.
- A run started with `in_progress` must end with `ok` or `error` within `max_runtime`. An `ok` or `error` ends the run when its `check_in_id` is the run's or is absent. The SDKs send a run's `in_progress` and its end at the same moment, so for a short job the end can arrive first: an `in_progress` whose `check_in_id` names the last run that ended is ignored, or it would open a run that never ends. When the run's time is up first, the sweep opens an incident with the reason `run timed out after <n> min`. When the next check-in is not there by the expected time, the reason is `missed check-in`. A `Cli` heartbeat keeps `no ping in time`. Each opens the incident at once, like a late heartbeat, and the next `ok` resolves it.
- A monitor that has never had a check-in is `Pending` and expects nothing, as a heartbeat does before its first ping. An `in_progress` as the first check-in starts the run clock, so a first run that never ends is noticed. The one race this leaves: when a new monitor's first run ends before its `in_progress` arrives, the end has no monitor yet and is dropped as `davy_unknown_monitor`, and the run times out once. A job that runs longer than one request to Davy does not hit it.
- A monitor does not go down twice for one miss: after the sweep opens the incident, the monitor stays down without a new expectation until the next check-in.
- A failure check-in (`error`) with a duration stores it as the check's `ms`. An `ok` without a duration takes the time since its run started.

### Bounds

The DSN is public, so anyone who has it can send check-ins. Every count and size has a limit, and every refused check-in is counted in `client_reports` (see [What else the SDKs send](#what-else-the-sdks-send)) with the category `monitor` and a reason from the table below, so what the SDKs dropped and what Davy refused are in one table that `davy sql` and the `sql` MCP tool read. Nothing is logged per drop, so a flood cannot fill the log. The config is read as a JSON tree, and the request's memory budget pays for that tree while it is read, as it does for an event.

| Input | Limit | Over the limit (`reason`) |
|---|---|---|
| Check-in item | 100 KiB (Sentry's limit) | dropped (`davy_too_large`) |
| Check-in items per envelope | 1, the first | later ones are ignored, like extra events |
| Item that is not a check-in object, or has no valid status | | dropped (`davy_invalid`) |
| Slug | 1 to 50 characters of `A-Z a-z 0-9 _ -`, stored in lower case | dropped (`davy_bad_slug`) |
| Unknown slug without a valid config | | dropped (`davy_unknown_monitor`, or `davy_bad_config` when a config came but was invalid) |
| Monitors created from check-ins | 100 per project | dropped (`davy_monitor_cap`) |
| Interval | 1 minute to 1 year (12 months) | config invalid |
| Crontab | 5 fields, at most 200 bytes, values in range | config invalid |
| Time zone | an IANA name in the bundled database, at most 64 bytes; absent is UTC | config invalid |
| `checkin_margin` | 0 to 1,440 minutes, default 1 | clamped |
| `max_runtime` | 1 to 10,080 minutes (7 days, Sentry's cap), default 30 | clamped |
| `duration` | 0 to 7 days | the duration is ignored |
| All check-ins per monitor, including `in_progress` | 6 a minute (Sentry's limit) | dropped (`davy_rate`) |

Starts share the six-per-minute budget with completions. A CLI monitor ignores starts.
A repeated start never resets an open run's clock. SDK config updates are
authorized by the public DSN: a sender can silence a job by changing its
schedule. The monitor list exposes `config_changes`, counting actual config
changes after creation. Use a CLI monitor to fix the schedule, and omit
`--slug` for token-only access.

Unreadable stored schedules are flagged as `invalid stored schedule` in
the monitor list and their check-ins are dropped as `davy_bad_config`.
They do not break listing or check-ins for other monitors.

Resolved incidents and sent or permanently failed notifications expire after
30 days, matching checks retention. Open incidents and incidents overlapping
the 30-day uptime window remain. Starts expire after one minute. Each sweep
deletes in rounds of up to 1,000 rows from each class (checks, incidents,
sent notifications, failed notifications, starts) until no class has a full
batch left or 100 ms are spent. The first round always runs and the classes
take turns, so a backlog in one class cannot starve another. The sweep runs
in the writer every 10 s, so 100 ms is at most 1% of its time; the last
round can overrun the budget by a few milliseconds.
A sweep that deleted one batch per class could not keep up once about ten
projects flooded check-ins, because a public DSN can create monitors and
incidents and the 1,000-monitor limit does not cover them. Measured on an
M2 Max under a load average of 13 (release build of a scratch program, a
file database with 1,000 monitors and 1,400,000 expired rows): one batch per
class deleted 3,000 rows in 27 ms; a budgeted sweep deleted 57,000 to 60,000
rows in about 130 ms including its commit, 261,000 rows/s while sweeping.
That is about 19,000 rows per class per sweep where 1,000 were before, so a
flood needs about 19 times as many projects to outgrow it.
Incidents are not capped per day: dropping spans would inflate uptime.
The six-per-minute check-in budget bounds their creation instead.
Monitors created by check-ins do not count toward the 1,000 monitors of
`davy monitor add`, so a sender cannot use up the room an operator needs.

### Storage

Migration 12 adds to `monitors`: `slug` (unique per project when set), `source` (`cli` or `sdk`, existing rows `cli`), `months`, `cron`, `zone`, `max_runtime_s`, `run_id`, `run_started_at`, `ended_run_id` and `due_at`. A `CHECK` makes the schedule one of the three forms: `every_s > 0` with neither `cron` nor `months`, or `months` with a zone, or `cron` with a zone. `due_at` is the instant the sweep compares with the clock, for every heartbeat: a ping sets it, so the sweep is one indexed comparison and the schedule is computed once per check-in, not per sweep. Existing heartbeats get it from their last ping.

Migration 13 adds `channels.sdk_dropped`, the notices of monitors made by check-ins that a full outbox dropped. `dropped` keeps the rest, and the drops counted before the upgrade stay there.

### Time zones

A zone name from a sender goes through jiff's bundled copy of the IANA database (`tzdb-bundle-always`), not the host's `/usr/share/zoneinfo`. The binary is static and may run in a container without zoneinfo, and the same name must mean the same rules on every host. The bundle adds about 230 KB: 207 KB of zone data and the table of names.

### Not in this feature

- The HTTP check-in route (`/api/<project>/cron/<slug>/<key>/`). The SDKs send envelopes, and a shell script can ping a heartbeat. It adds a route with its own credential tests, so it waits for someone who asks.
- `--cron` for `davy monitor add`. A `Cli` monitor expects a ping every `--every`.
- Failure and recovery thresholds, monitor owners and per-environment monitors.

## Retention per project

An operator, or an agent over MCP, sets how long each project keeps its logs and its errors. A project without a setting of its own follows the server.

### Settings

- `davy serve --log-retention-days <n>` is the server default for logs, 30 as before. `--error-retention-days <n>` is the default for errors, 36,500 (100 years), so an agent can still ask about any error ever seen, and nothing stored before is deleted without a setting that says so. Both take 1 to 36,500. Lowering a default deletes, for good, what is older in every project that follows it: logs within a minute, errors within 10 s. A project that must keep its data whatever the default says needs a setting of its own.
- `davy serve --max-error-retention-days <n>`, 1 to 36,500, is the most days any project keeps its errors, whatever its own setting or `--error-retention-days` says. Without it nothing changes: a project may keep errors 36,500 days. A project's errors are kept the smaller of its own setting, or the default, and the maximum, in what `project_status`, `set_retention` and `GET /ui/api/retention` show and in the sweep's delete statement alike, which then gives `errors.server_max` too. A setting above the maximum is clamped, not refused: it stays stored as the person set it and applies again if the maximum is raised. Refusing it at the API would not cover the CLI, which writes the setting from a process of its own and cannot know a running server's flags, nor a value stored before the maximum was set, so the clamp is where the rule holds, and the answer to a change shows the days kept, which is what the caller needs. `davy project retention` takes `--max-error-retention-days` as given to the server and then adds `errors_kept_days`, null where the project follows the default. `davy usage` and `davy doctor` take it too, so their forecasts count a project above it at the maximum. Lowering the maximum deletes the older errors of every project above it within 10 s and for good. There is no maximum for logs yet.
- Migration 14 adds `projects.log_retention_days` and `projects.error_retention_days`, NULL for the server default, each with `CHECK(... BETWEEN 1 AND 36500)`, so a hand-written `UPDATE` cannot store a value the sweep would misread either.
- `davy project retention SLUG --data DATA [--logs N|default] [--errors N|default]` changes them and prints the project's own settings as JSON, `{"errors_days":null,"logs_days":7,"project":"api"}`, null where it follows the server. The CLI cannot know the defaults of a running server, so it prints only what is stored. With no flag it only prints.
- `POST /ui/api/retention` takes `{"project":"api","logs_days":7,"errors_days":"default"}` and answers with what the project keeps now. `GET /ui/api/retention` lists every project. A setting left out stays as it was. A number outside 1 to 36,500 or a word other than `default` is `400` with the reason, an unknown project `404`.
- The MCP tool `set_retention` takes the same fields but may only keep data longer. A setting shorter than what the project keeps now refuses the whole change and names the CLI and the web UI. So does `"default"` for a project with a setting of its own, even when the default is longer today: an operator can lower the default later, and the project would lose the floor a person set. `"default"` for a project that follows the default already changes nothing. Shortening deletes data within a minute and for good, and an agent's prompt can carry text from someone else's error or log line, so only a person shortens. Every stored change prints one line to stderr, `retention: an agent set project "api" to logs 90 days, errors the default`, so the journal shows who changed what. `project_status` shows `retention`: `{project, logs, errors}`, each `{days, server_default, deletes_before}`, with `deletes_before` in RFC 3339, and `server_max` on errors when the server has a maximum.
- A change goes through the writer queue as `Job::SetRetention`, like every other write of the server. The next sweep applies it: within 10 s for errors, within a minute for logs. The writer holds `retention::Lock` while it writes a batch that holds a change, until the batch is committed, and the log writer holds the same lock while it reads the settings and deletes from a day, so a change the server reports as saved is never followed by a deletion under the setting it replaced. The errors read the setting inside the delete statement on the same writer, so they need no lock. The other way round, a change made while the log writer deletes from a day waits for that deletion's commit, up to seconds on a day of a million logs, and error ingest and logins wait in the writer's queue behind it. It happens only when a setting changes during a deletion, and moving the cut off the log ingest thread would shorten it.
- The CLI writes to the same database from a process of its own, so the log writer also takes an advisory lock (`flock`) on the data directory itself while it holds `retention::Lock`, and `davy project retention` takes the same lock while it saves a change. A CLI change therefore waits for a day being deleted from, at most about one day's delete and its commit, and the next read sees it. The log writer takes the server's lock first and the directory second, and the writer and the CLI each take only one, so none waits on another in a circle. The lock goes when the directory is closed, so a crashed CLI or server holds nothing. It is the directory and not a lock file in it because the server owns its data directory and can always open it: a lock file that a CLI run as root created under the umask of 077 would be one the server may not open, so it could never delete logs again, and a file at that path could be a symlink or a FIFO. A log writer that cannot open or lock the directory stops the pass before it deletes, as when it cannot read the settings. It waits at most 2 s for the lock, because it writes logs on the same thread and a CLI stopped while it held the lock must not stop them; the pass is tried again with the usual backoff. So a holder that never lets go stops log deletion for as long as it holds the lock: a `davy project retention` stopped with Ctrl-Z, or any local user who may open the data directory and calls `flock` on it. Davy creates the data directory readable by its owner only, which keeps other users out; a directory with group or other bits, such as a `0755` bind mount, lets them in. The CLI waits at most 5 minutes. Either names the data directory and a likely holder when it gives up. A `retention.lock` an older build left behind is unused and can be deleted.

### Errors

The SQLite writer runs `Job::Sweep` every 10 s, and the errors take their turn in it next to the monitors, with a budget of their own of 100 ms (`retention::errors::BUDGET`). Each turn deletes one batch of expired events, then at most 200 expired user feedback rows, then unlinks at most 50 user feedback rows from issues whose last event expired, until none is left or the budget is spent. A batch of events stops at 200 events or at about 10 ms of work, whichever comes first (`WORK`). An event costs one unit, about 6 µs, and one more per 4 KiB of payload, user id, release and environment, which SQLite frees page by page. The last three are capped at ingest, but a row stored before a cap keeps its size, and `octet_length` reads that size without the value. The first event of each issue in the batch costs 50 more, about 0.3 ms, for the statements that keep the issue's counts and tags. Both costs come from the measurements below. A batch takes at least one event, so a sweep ends at most about 10 ms past its budget, plus the cost of one event with a large payload, however the events spread over issues. A batch of 200 events in 200 issues used to take about 60 ms. SQLite rewrites a whole row to unlink it, and 50 rows with every field at its limit are about 1.3 MB, about 320 pages, so an unlink batch is estimated at about a fifth of a batch of events. That estimate is not measured.

- An event expires by `received_at`, the time Davy stored it, so a client clock cannot keep an event or expire it early. The new index `events(project_id, received_at)` makes each project's expired events one range. User feedback expires by its own `received_at`.
- Deleting an event takes it out of its issue's `event_count` and `issue_hourly`, and sets `first_seen` and `last_seen` to the oldest and newest timestamp of the events left, as ingest keeps them: the smallest and largest timestamp, whatever order the events arrived in. A client clock can be ahead, so the event that expires first can hold the newest timestamp. Migration 16 adds the index `events(issue_id, timestamp)`, so each is one index lookup. It runs in the one transaction of the upgrade, after the check that no newer Davy migrated the store. Building it reads every event once, as long as the index on `events` of migration 14 did, and needs as much free disk.
- `issue_tags` gained `last_at`, when an event with that environment or release last arrived, and an index by issue. The migration backfills it from the events. A tag goes when its `last_at` is no later than the newest deleted event that carried it and no event left that arrived in that same millisecond carries it, so a filter by environment or release finds only issues that still have such an event. A project's events are deleted in the order they arrived, so an event left that carries the tag arrived after the newest one deleted, which makes `last_at` later, or in the same millisecond, as the events of one request do, which the index by project and arrival finds.
- **An issue whose last event expired is deleted**, with its hourly counts and tags. Its user feedback stays, unlinked, until it expires too. An issue can hold 1,000 feedback rows a day, so they are unlinked in batches of 50 in the sweep's turns, and the issue keeps an `event_count` of 0 until the last is unlinked or expires. Expired feedback is deleted with `RETURNING issue_id`, so an issue whose feedback expires in the same sweep as its last event is deleted too. Migration 17 adds the partial index `issues(id) WHERE event_count=0`, so finding those issues reads no other issue. If the error returns first, ingest starts the issue again as it would start a new one: unresolved, with the new event's title and seen times and a new-issue alert. It keeps its id and the feedback still linked. Keeping an empty issue would show a count of 0 and a first seen time with nothing behind it, and agents read counts as facts. When the error returns it is a new issue: unresolved, with a new-issue alert, because the resolved or ignored state went with the old one.
- **An issue id is never used twice.** SQLite gives a new row the highest id plus one, so deleting the newest issue would hand its id to the next one, and a link in an old alert or an agent's notes would lead to an unrelated issue. The new table `id_floor(name, id)` keeps the highest issue id ever deleted, and a new issue takes one more than the larger of that and the highest id in `issues`. AUTOINCREMENT would do the same but needs the table rebuilt.
- A row of another table that still points at an issue keeps it with an `event_count` of 0, rather than fail the writer's batch, which holds ingest too.
- `releases` stays: it says when a release was first seen, which decides whether a resolved issue reopens. Release health counts sessions, not events, and keeps its own 90 days.
- A lower `event_count` moves which later events the payload sample keeps, so the sample still keeps about one in 100. It does not clear a payload that is in the sample: a new event replaces only the row in `latest_payloads`. An issue's row there goes when its event expires, which can happen before older events go when the server clock stepped back.
- Measured on an M2 Max, release build, SQLite's default 2 MiB page cache, 300,000 events over 100 days and a retention of 10 days, so 270,000 expire: with every event in one issue a sweep deleted about 18,000 events in its 100 ms and all were gone after 15 sweeps. With the events spread round robin over 1,000 issues, the worst case, a sweep deleted about 870 events, the longest sweep took 142 ms and its commit 50 ms more, and the backlog took 311 sweeps. Each issue a batch touches costs about 0.3 ms of page reads. With a 128 MiB page cache the spread case ran three times as fast. These runs used batches of 200 events, before the work bound, which has not been measured again. The migration's backfill took 360 ms over the 300,000 events.

### Logs

All projects share one Tantivy index per UTC day, so a project's own retention cannot delete a directory.

- A day older than every retention, default and projects, is renamed into the trash whole, as before. While no project has a setting of its own, that is all retention does.
- A younger day loses the logs of each project whose retention it outlived: one `delete_query` for those projects, or for every project but those that keep it when the day outlived the default, then a commit, then a merge of exactly the segments that hold deletes, so the logs leave the disk and not only the results. A day left with no logs is deleted. The log writer closes that day's own writer first, because an index has one writer at a time.
- The log writer reads the projects' settings from SQLite at start, before the first batch, and every minute after, then runs the pass. Before it deletes from a day it takes `retention::Lock`, reads the settings again and works out the day's cut anew, and it lets go once the deletion is committed, before the merge. A pass that cannot read the settings, at its start or before a day, deletes nothing more and reports it on stderr. A pass that fails is tried again 5 s later, then after 10, 20 and 40 s, and every minute after that. Until the settings are read, a late log is judged by the server default, so after a start that cannot read them this lasts seconds, not a minute. Reading no settings as "no project has one" would delete every day older than the default, the logs of projects that keep them longer included. It remembers what it cut from each day, so a day is read again only when a setting changes or the day outlives another retention. A pass that has cut or removed days for longer than 1 s stops after that day, and the next goes on. A day that fails, an index that does not open for instance, is reported on stderr and skipped, so one broken day cannot stop the retention of every day after it. Each pass first empties `.trash` of what a crash left between renaming a day there and removing it.
- Ingest waits while a day is cut, and the queue of 50,000 records absorbs that. Measured on an M2 Max: cutting half of a day of about 1,000,000 logs (176 MB) took 4.4 s, and a day of 120 MB 3.4 s. A shipper that sends more than the queue holds in that time gets `429` and retries. A cut happens once per day and project with a shorter retention, and after a change. A log written to a day makes the next pass check that day again: it opens the index and counts, and writes nothing when nothing expired, so a shipper that backfills an old day has it checked every minute while it lasts. Moving the cut off the log ingest thread is deferred work.
- A log that arrives late is judged by its own project's retention: in a project that keeps 7 days, a log stamped 10 days ago takes the time it arrived and keeps the original in `davy.original_timestamp`, as every project did under the server default, so it is not deleted the moment it is written.

### Discarding an issue

An issue that only wastes space, such as a bot hitting a removed route, can be discarded: Davy stops storing its new events and counts them instead.

- `davy issue discard ID --data DATA [--undo]` sets `issues.discarded_at` to now, or keeps the first time when the issue is discarded already, and prints the issue as JSON, `{"issue":7,"project":"shop","title":"payment declined","discarded":true,"discarded_at":"2026-11-25T10:00:00Z"}`. `--undo` clears the mark, and the next event is stored again. An issue left with no event and no feedback is forgotten at `--undo`, as retention forgets it, so a later event of the error opens a new issue. An unknown ID fails with `no issue ID`.
- The mark shows wherever the issue does: `discarded_at` in `davy issues --json`, `davy context` and the MCP tool `issue_context`, `(discarded)` in the `davy issues` text view, and a faint `discarded` beside the title in the web UI. `davy issues --discarded` lists the discarded issues. Over MCP an agent lists them with `sql`, `SELECT id, title FROM issues WHERE discarded_at IS NOT NULL`.
- JSON that Davy prints at the CLI keeps titles and messages exact but writes C1 controls (U+0080 to U+009F), DEL and the bidi marks (U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069) as `\uXXXX` escapes, so an event's title cannot move a terminal's cursor or reorder what it shows. The text views replace them, as they replace C0 controls.
- The writer groups each event as before. When the event's issue is discarded, it adds one to `discarded_daily(day, project_id, records)` for the UTC day Davy received it and stores nothing else: no event, no payload, no count in `issue_hourly`, no tag and no alert. The check is one lookup by the unique key of `issues`, so ingest does no extra work for an issue that is not discarded. A new error has no issue yet, so it is never discarded.
- An issue of Davy's own project can be discarded like any other: a crash is queued to the same writer as a client's event and meets the same check, so a panic that repeats is counted and its crash file deleted, and as none of it is stored, `project_status` and `davy doctor` do not show it.
- The events stored before the mark stay, and retention deletes them as usual. Retention keeps the issue itself once its last event expired, with an `event_count` of 0, so the mark holds for the events that come later.
- `davy usage` shows the counts per project as `errors_discarded` over the window. They count events received, not distinct events: an SDK that resends an event after a timeout is counted once per send, as Davy keeps no event id of a discarded issue to tell a resend apart. A resend of an event stored before the mark is still dropped as a duplicate and not counted. The writer's sweep keeps 400 days of them, as it keeps `usage_daily`, at most 10,000 rows a sweep.
- Only a person discards, at the CLI, and later in the UI. No MCP tool sets the mark: an agent's prompt can carry text someone else wrote, such as an event's message, and a discarded issue hides every later event of it. The `sql` tool opens the database read-only, so it cannot set the mark either. Ingest never writes the column: a field named `discarded_at` in an event's payload is payload. The savings view only prints the command for a person to run.
- Migration 23 adds the column and the table, with the `searches` and `search_days` tables the savings view reads, in one entry.

### Removing a project

A project made for a test, under a typo, or for an app that is gone can be removed with everything Davy holds for it.

- `davy project remove SLUG --data DATA [--yes]` prints on stderr what goes, counted as the store stands: the project's events, issues, user feedback, releases, monitors, channels, drop rules, and the rows of each other table that names the project, and its logs on hot and on cold days in records and bytes, as `log_days` counted them at ingest. On a terminal it then asks `remove project "shop" and all of the above? [y/N]`. Without a terminal on standard input it refuses unless `--yes` is given, so nothing piped in removes a project. Once it is done it prints `{"id":4,"left":{…},"project":"shop","state":"removing"}` on stdout, where `left` holds the same counts: `rows` by table, and `hot` and `cold` with the `records` and `bytes` of the logs. Run again, `left` also holds `logs_cut`, false until a full log retention pass proved every log of the project cut, below.
- It opens the store as it stands and makes none: a data directory without one, or with one an older Davy wrote, fails with an error that says to run `davy serve` first.
- Davy's own project is refused: the next `davy serve` would make it again, and `--no-self-report` is what stops it from recording.
- Source maps stay. They are stored by debug ID for every project, and an upload names no project Davy keeps, so none of them is the project's alone.
- **Removal is a state the server finishes, not a delete the CLI does.** The command's transaction is small at any size of project. With its ledger row it adds the project to `removed_projects(id, slug, removed_at, stuck, stuck_at, logs_cut)`, deletes the notices waiting to go out about the project or on its channels, and deletes its drop rules. A notice queued on a channel of all projects before migration 32 has no project in its row, so it goes by the project its body names: the `project` of a webhook body, or the `[shop] ` that starts the text of an e-mail or, escaped, of a Slack message. That delete reads only the waiting rows, through the index the sender uses, a few hundred per channel at most. That row is what every other part reads:
  - Ingest refuses the project's key as unknown, and the writer skips what was queued before: events, SDK items, check-ins, searches it records, usage, log and drop counts, refused requests and quota alerts. A call of an MCP tool the ledger records that queued one of those is skipped with its ledger row, as the change it records never happened.
  - No check of its monitors runs, a heartbeat or check-in to them answers as for an unknown token, and no notice about it or on its channels goes out. `davy monitor add` and `edit`, `davy channel add`, `davy drop add`, the drops tool of MCP and `davy channel test` on one of its channels are refused with `project "shop" is being removed: …`, and so is `davy project create` with its slug. Reads, settings and the web UI show what is left until it is gone.
  - The rest goes through the passes that already delete expired data, which read the project's retention as zero.
- The SQLite writer's error sweep counts every event and user feedback row of a removed project as expired, so they go in its batches within its 100 ms budget ([Errors](#errors)), issue counts and tags in step. The live and the removed projects take turns, so a large removal never holds back the expiry of a live project's data, nor the other way round. On a busy project that is minutes: the error sweep deletes about 18,000 events of one issue a sweep and about 870 in the worst spread (measured under [Errors](#errors)).
- Once no event and no user feedback of the project is left, the writer's removal sweep, after the error sweep, deletes what remains in batches of 1,000 rows of a table, taking turns within its own 100 ms budget: the rows of every table that names the project, its monitors with their checks, check-in starts and incidents, its channels with their notifications, detaching confirmation mails as `davy channel remove` does, and issues a discard mark kept, with their hourly counts, tags and payload rows. Last goes the `projects` row, below. The removal sweep runs in a savepoint of the sweep's transaction, as the pruning of `log_days` does: a failure is reported as a warning in Davy's own project and rolled back alone, so it fails neither the rest of the sweep nor the ingest batched with it, and the next sweep, 10 s later, tries again. A test lists every table with a `project_id` column, so a table added later without a place in the removal fails it.
- **Every batch finds its rows through an index**, so a batch costs the same however large the tables are. A test runs `EXPLAIN QUERY PLAN` on each statement of the sweep and fails on a scan of any table but the walk below. The tables whose primary key starts with `day`, such as `release_users`, are walked a day at a time: one lookup finds the next day the table holds, one more the project's rows of that day. An index that starts with `project_id` would have been simpler, but on 2 million rows of `release_users` it made inserts 3.2 times slower (4.7 s to 15.4 s) and the file twice as large (98 MB to 193 MB), and ingest writes that table on every session. The walk over a table of 2 million rows that holds none of the project's costs 0.25 ms warm and 36 ms cold, where a scan cost 67 ms and 1.5 s (Apple M2 Max, SQLite 3.51). Migration 32 adds indexes by project or by parent on `monitors`, `channels`, `incidents`, `searches` and `notifications`, tables ingest does not write.
- **The `projects` row goes only after indexed lookups prove no table holds a row of the project, and a full log retention pass proved its logs cut**, at most one project per sweep. Its delete makes SQLite check every table that points at `projects`, and seven have no index by project: `client_reports`, `release_users`, `discarded_daily`, `log_days`, `usage_daily`, `quota_alerts` and `drop_daily`, each scanned once. On the store above that is about 70 ms warm and 1.5 s cold, most of it `release_users`. So the delete runs once per project, in a writer job of its own that the server queues after each sweep, not in the batch with ingest: the batch before it is committed first, but the next batch waits for it, so ingest pauses for that long once per removed project. An index by project on those tables would make the delete cheap and every insert dearer, the cost measured above, which ingest pays all the time for a delete that happens a few times in a store's life. If a row still points at the project or at one of its issues, from a table the removal does not know, the delete fails on its own statement and not the writer's job: the job keeps the reason in `stuck`, reports it once as a warning in Davy's own project, and tries again an hour later. `davy project remove` prints it in `left` as `stuck`, and on stderr.
- The log writer reads a removed project as keeping its logs 0 days: every hot day before today loses the project's logs, and every cold day loses its files, with their objects in a bucket through the tombstones retention writes ([Logs](#logs)). Today's logs go after UTC midnight, since a cut of the day ingest still writes to would be made again at every pass. The project's `log_days` rows stay until retention cut their logs, as the proof of logs still on the disk. Counts are not the whole proof: a log a crash kept from being counted, or one that came in after the row went, is in no count. So the id stays in the log writer's cut list at 0 days for good, by its `removed_projects` row, a few bytes per project ever removed, and the row waits for a pass that cut every day. After a pass that went over every day and skipped none, no day busy and no cut failed, the log writer queues a mark with the day the pass started, and the SQLite writer sets `logs_cut` on each removal more than 5 minutes before that day began. A log takes the day it arrived on, and a log of the project can arrive a little after the removal: a server knows a key for 5 s, a body may take 30 s to come in, and the queue to the log writer holds seconds of logs. 5 minutes covers those with room, so such a pass cut every log of the project, counted or not. The removal reads as `removing` until the first such pass after the next UTC midnight, a minute past it on a running server when no day is busy.
- Why a state and not a delete: the CLI cannot write to the log indexes while a server has them open, as an index has one writer, and only the uploader deletes cold objects. A delete of a large project in one transaction would hold the writer, and with it ingest of every project, for as long as it took. The error sweep already deletes in bounded batches and keeps counts, tags and `id_floor` right. The CLI's part is the same whether a server runs or not: a stopped server deletes on its next start. An archive state that keeps the data and hides it was the other choice. It frees no disk and leaves the project in every list, which is what the removal is for, and `davy issue discard` and retention already keep data quiet without deleting it.
- **The state `davy project remove` prints is the truth of the store.** Run again while the project is being removed, it prints what is left, in `left` and on stderr, and `"state":"removing"`, with no question and no new ledger row. It prints `"state":"removed"` and exits 0 only once the `projects` row is gone, which is once no row of the project is left and a full log retention pass cut every log of it. While it waits for that pass, stderr says so. An unknown slug fails with `unknown project "shop"`.
- **The DSN goes first**, in the same transaction. A running server caches a known key for at most 5 s, so ingest stops within 5 s, and the writer skips what was queued in that time.
- While it is being removed the project keeps its slug, so a new project never meets the old one's data. `davy project create` makes its row and checks the slug in one transaction.
- **A project id is never used twice.** `removed_projects` keeps its row, a few bytes, after the project is gone, and a new project takes one more than the highest id in `projects` and `removed_projects`, so logs still on disk under the old id never show in a new project and the 0 days never apply to one. Counts the writer stores later for the id are refused by the same row, `refused_requests` included, which has no key on `projects` to refuse them.
- The ledger row has the action `project_remove`, the project's slug, the target `project 4` and the summary `removed the project and its data`, and is marked `destructive`.
- Only a person removes a project, at the CLI. No MCP tool, route or page does: an agent's prompt can carry text someone else wrote, and the removal cannot be undone.
- Migration 32 adds `removed_projects`, the indexes above, and `notifications.project_id`, so a notice about the project on a channel of all projects can be dropped at once. It does not fill the column for the notices already queued, which the removal finds by their body instead.

## Log patterns

An agent asks what fills a project's logs and what it could drop. Patterns answer that: a line's pattern is the line with its values masked, and Davy counts records and bytes per pattern.

### The mask (pure function, versioned)

`logs::patterns::of(message) -> Pattern { id, template }` in `src/logs/patterns.rs`. There is no clustering: a line's pattern depends on the line alone, so a line has the same id in every process, on every day and after a restart, and an id an agent noted yesterday still finds today's lines.

- It reads the first 4 KiB of the message, which is already scrubbed, and splits it into tokens at whitespace. Inside braces a comma ends a token too, so compact JSON such as `{"a":1,"b":2}` has one token per key. Only the first 12 tokens count, because the start of a line names what happened and the tail is mostly values. A token is cut at 64 bytes and ends in `...`.
- What is masked: UUIDs become `<UUID>`. IPv4 with or without a port, IPv6 and the scrubber's `[Filtered: ip]` become `<IP>`. E-mail addresses and `[Filtered: email]` become `<EMAIL>`. RFC 3339 times become `<TS>`. `0x` hex and words of 8 or more hex digits with a digit among them become `<HEX>`. Numbers become `<NUM>`: a run of numbers and separators such as `24/Nov/2026:10:23:45` folds into as few as it can, and a number with a unit, `23ms` or `4194304kB`, keeps the unit. Other words that mix letters and digits become `<ID>`. Quoted strings become `<STR>`.
- Words without a digit stay, so `deadbeef` stays and `user_id=8812` keeps its key. Other scrub markers stay as they are.
- An e-mail address, an IPv6 address and a time are masked only when they are the whole token, so `from=<alice@example.com>` and `token=hunterTwoSecret` stay. A template is log text, as free of personal data as the scrubbed logs and no more, and the `log_patterns` description says so and calls templates and examples data, not instructions.
- Two kinds of quoted string keep their words, masked one by one: the value of the JSON key `msg`, `message`, `error`, `err` or `event`, which is the prose of a JSON line, and an HTTP request line such as `"GET /api/users/123 HTTP/1.1"`, which names the route.
- A quote opens a string only after a byte that is not a letter, a digit or a backslash, and only when it closes, so `user's` and `can't` stay words.
- The id is the first 48 bits of blake3 over the mask version and the template, printed as 12 hex digits. 0 is never a pattern's id: it is `other`, below.

`patterns_tests.rs` has lines in the shape of nginx access logs, JSON and key=value app logs, syslog, Java, Spark and HDFS, written for the test, and the template each must give.

### Mask versions

- **Pattern ids are defined per mask version.** `patterns::MASK` is 1, and the hash prefix is built from it: the bytes `v1` and a zero byte, the bytes ids were made with before the version had a number, so no id changed when it got one.
- **The golden file pins mask 1.** `src/logs/patterns_v1.golden` holds one JSON line per case, `{"kind", "message", "template", "id"}`: every mask kind (numbers, units, hex, UUIDs, e-mails, IPv4, IPv6, times, quoted values, JSON keys, prose keys, request lines, scrubber markers), the cuts at 12 tokens, 64 bytes and 4 KiB, and the edges that depend on jiff's time parsing and on `Ipv6Addr`: offsets, fractions, bare dates, zone ids, `::`, IPv4-mapped and scoped addresses, plus Unicode, control characters and long lines. `mask_v1_matches_its_golden_file` fails on any difference and says to add a mask version. A line may be added when the current code produces it. A line is never edited, so a dependency update that changes a parse fails CI there.
- **Any change to the masker bumps the version.** Its ids are then new: an id an agent noted finds only lines of the old mask. The new version gets a golden file of its own, and the old one stays as long as its mask is in the binary.

#### When mask v2 is planned

Drop rules (see [Drop rules](#drop-rules)) name lines by pattern id under the mask they were made with, so a bump no longer costs only the ids agents noted. No masker change ships without this plan, or at least a forecast that adds back what rules of the old mask no longer drop, a `davy doctor` failure on enforced rules of the old mask, and upgrade notes that say so:

1. Mask 1 stays in the binary as a frozen module beside mask 2. The log writer runs it only for projects that have rules of mask 1, so enforced rules keep dropping exactly what was approved.
2. Rule listings and `davy doctor` show such rules as "runs on mask 1", a warning.
3. For each mask 1 rule, the writer records the mask 2 ids and templates of the lines it matched: the top 8 with counts.
4. A rebase creates shadow rules for them, never enforced ones, because a mask 2 template can cover lines the mask 1 one did not. A mask 2 rule in shadow next to the rule it replaces reads about 0 when the two match the same lines.
5. Mask 1 leaves the binary some releases later. Before that release `davy doctor` fails on rules still on mask 1. In it, they are turned off by the server with an audit row.

### Counters

Per UTC day, project, pattern, service and level, Davy counts records and raw bytes. Per day, project and pattern it keeps the template and one example, the first message it counted, cut to 256 bytes. The message is scrubbed before it is counted, so an example holds nothing the logs do not. Control characters and the marks that reorder text (U+061C, U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069) in a template, an example or a service name are kept as U+FFFD, because they reach agents and terminals, also as JSON, which escapes only C0. `davy logs --patterns` replaces the same characters in what it prints, as the CLI does wherever it shows text from outside.

- Raw bytes are the message, the service, trace and span ids, and the attributes as compact JSON: about what a shipper sends for the record, before Davy compresses it.
- The log writer counts each record as it indexes it, and stamps the record with the id it counted it under, in the indexed field `pattern`. It decides overflow at that moment, so a record counted under `other` is found under `other`, and the report and `count_logs` with a pattern agree.
- **A file per project in each day index, not SQLite.** A project's counters of a day live in `patterns-<project>.json` in the day's directory, written whole and synced to disk (a temporary file of a new name, then a rename and a sync of the directory, so a power loss leaves the old file or the new one) when they changed. A flush runs every 10 s and rewrites only the projects that changed, and a project's file waits at least 1 s per 10 KB of its size before it is written again: a file of 1 MB at most every 100 s, so a sender that fills a project's bounds and then sends a line every few seconds costs at most 10 KB/s of writes, not a rewrite of every project's counters. Closing a day writes nothing: the writer keeps its counters, the flush writes them at their pace, and the day goes once it is written and its pace is over. A sender that sends to one day after another, so each line closes a day and opens another, made a file of 2.68 MB be written 25 times in 100 lines when closing wrote it (measured). The writer keeps at most 3 days it closed. Past them the one closed longest ago goes, a day already written first, and a day not written yet is written then whatever its pace. The files are written outside the lock readers take. A file that cannot be written stays in memory and is tried again at its next turn, and only the first failure of a run is reported. At shutdown the writer closes every day, whatever fails on the way, and writes the counters of every day it holds. They have the partitioning and the life of the logs they count. Retention that removes a day removes its counters. A cut of projects from a day removes their files under the same retention lock and settings as the deletion of their logs, right after that deletion commits and before the merge that takes the logs off the disk. The merge runs whether or not the files went. The writer tries a failed cut of counters again on every pass until it holds, the same cut whatever the settings say by then, since the logs it counts are gone under any setting. A log written to that day drops its failed cuts, since they would take the counts of the new log too. After a restart a pass cuts the counters of the projects the settings of that moment cut: a pass that finds no log left to delete still merges a day that holds deleted logs and still removes the files. So a counter outlives its logs only until a pass can remove its file, unless the writer restarts or a log comes into the day before then and the project's retention was lengthened in between: then its counters stay until the day passes the new retention. In SQLite the counters would be one more job per batch in the one writer queue that error ingest waits on, a migration, and a second retention pass that must stay in step with the day indexes. SQLite would let `sql` query them. The tool and the command below answer what an agent asks.
- While the writer has a day open its counters are in memory. Readers in the server process, MCP among them, read that memory, so a report is as fresh as search. The CLI, in a process of its own, reads the files, at most 10 s behind for a small project and longer for a big one. A record is counted when the writer indexes it, but the count stays pending until the commit of its day holds: a failed commit takes the counts with the logs it lost, and neither a reader nor the file sees a pending count. A crash loses the counts since a project's file was last written, 10 s or more for a big file, while the logs lose at most 1 s, so after a crash the counters can show fewer records than the logs. They can show more only when the logs lose a commit the counters already hold, such as a day index restored from an older backup than its counters.
- A file is read only within the bounds below and at most 64 MB, and sums saturate at the largest count. A file that cannot be read does not fail a report: the report leaves that day's file out and names the day in `unread`. Only a regular file is read: a symlink is not followed and a FIFO does not hold up the reader. A report reads only the directories of days, not a symlink named like one, as search and retention do. The writer counts the project of a file it cannot read from nothing that day. A damaged file, one that is not counters Davy wrote, it renames to `patterns-<project>.json.unread-<time>`, which no reader takes for counters and a retention cut removes with the project's other files. A file the disk or its rights kept from being read it leaves alone and never writes over, so an error that passes, such as a permission an operator fixes, costs that day's new counts and not the old ones. It never writes over a file it cannot rename either, and writes no file of a day whose directory it cannot list, because it cannot tell which files hold counters. A report names in `restarted` the days whose counters started again from nothing, those with a copy set aside and those the writer holds that it started again, so an agent knows those days count fewer lines than they hold. Opening a day also removes the temporary files a crash left there.
- Logs indexed before this version have no pattern and no counts. A day index created before it keeps its schema for the rest of that day, so its new records are neither stamped nor counted: a report of that day would list ids that find none of them.

### Bounds

Logs can come from a public DSN, so one sender could make every line a pattern of its own.

- At most 1,000 patterns per project and day. A record of a new pattern past that counts under `other`, id 0. A pattern counted before keeps counting as itself.
- The first 500 patterns of a project and day are counted as they come. Past them a new pattern counts under `other` until it was seen 3 times that day, so lines seen once, junk or values the mask missed, cannot take the rest of the room from lines that recur: a sender who wants the room must send each pattern 3 times. Its sightings are kept for at most 1,000 new patterns. When that table is full, each pattern in it loses a sighting and those left with none go, as in the Misra-Gries count of frequent items: a pattern more frequent than one new line in a thousand gets in whatever junk comes between, and the table costs at most one step per sighting on average. The sightings before a pattern gets in stay under `other`, where they were counted and are found. The report names `other` `(patterns without a count of their own: past 500 of a project in a day until seen 3 times, past 1000 always)`.
- At most 10,000 pairs of pattern and service per project and day. A new service past that counts under `(other services)`. A service name is cut to 128 bytes.
- A template is at most 12 tokens of 64 bytes and an example 256 bytes. So a project's day costs at most about 1 MB for its patterns and 2.5 MB for its pairs, and the writer holds only the days it has open, at most 3, the days it closed, at most 3 more, and those it failed to write. A sender that sends to more than 6 days in turn makes a day be written on each switch, past its pace.

### Reading

- `search_logs` and `count_logs` take `pattern`: 12 hex digits, or `other`. The CLI takes `davy logs --pattern <id>`. In a day without the field, nothing matches.
- The MCP tool `log_patterns` and `davy logs --patterns [--json]` take `project?`, `since?` (default 24 hours), `until?`, `level?` (the lowest level) and `limit?` (default 20 for the tool and 100 for the CLI, at most 100). They answer `{from, to, records, bytes, patterns, top}`, `unread` when a day's counters could not be read, `restarted` when a day's counters started again from nothing, and `truncated` when the window held more than a report reads, with `patterns` the number of patterns in the window and `top` the rows with the most bytes first, each `{id, template, example, records, bytes, share, levels, services}`. Sizes are strings such as `1.2 MB`, `share` is a percent of the window's bytes with one decimal, `levels` the records per level with the empty ones left out, and `services` the top 3 by records and one `(N more)` entry for the rest. The counters are per day, so the window is whole UTC days, from `from` to `to`.
- A report reads at most the newest 92 days of its window, and reads no further day once it has merged 50,000 patterns and pairs of pattern and service, about five days of a project that fills its bounds. Then `truncated` is true and `from` is the oldest day it counted. So a report costs at most about the merge of 50,000 entries and one more day, whatever the window and whatever a sender did to the bounds.

### Overhead

Masking and counting run in the log writer thread, once per record, after the scrubber and before the index. Ingest answers 202 before that, so they cost writer throughput, not request latency.

Measured with `examples/fill_logs DATA 300000 24 4` (300,000 records of the made-up API over 24 hours in 4 projects, through `LogWriter`, wall time including the last commit), on an Apple M2 Max with load average 8 to 10. Six rounds, alternating which binary ran first, built from the commit before patterns and from this one:

| | median | fastest |
| --- | --- | --- |
| before | 11.80 µs per record | 11.44 µs |
| with patterns | 12.02 µs per record | 11.55 µs |

The rounds differ from each other by up to 1.5 µs, so the cost, about 0.2 µs per record (2%), is near the noise. The masker reads at most 4 KiB and 12 tokens of a message, so its cost has a ceiling however long the message is. Counting the raw bytes serializes the attributes once more, which grows with their size.

### Not in this feature

A view in the web UI. Rules that drop a pattern at ingest came later, see [Drop rules](#drop-rules), and so did when a pattern was last searched, see [Last queried](#last-queried).

## Hardening

A security review of `370e4cd` showed that a client without a key could make the server allocate 4.4 GB with one 194 KB request (measured with a release build on a developer laptop: a gzip body that inflates to 190 MiB of `[0,0,...]` sent to `/store/`). The rules below close that class. Each has a test that a request over the limit is refused.

### Authentication before work

- A Sentry request with the key in `X-Sentry-Auth` or `?sentry_key=` is checked before the body is read.
- `/store/` has no envelope header, so a `/store/` request without a header or query key is a `401` before the body is read.
- An envelope without a header or query key is read only until its first line decompresses: at most 128 KiB of the body, plus the frame that crosses that mark. Davy decompresses at most 64 KiB of that line, parses it as the envelope header and checks the key in its `dsn` against the project in the path. Only then does it read the rest. A header line over 64 KiB, or none in the first 128 KiB, is a `400`. Each try decompresses from the start, so a new try waits until the body has doubled, and a body sent a byte at a time costs a few tries, not one per byte.
- Logtail, OTLP and Vercel drains check the bearer token before reading the body, as before. A Vercel drain to a project with a drain secret also needs a well-formed `x-vercel-signature` before the body is read, and its HMAC is checked over the bytes as sent, before the body is decompressed or parsed.

### Sizes and counts

Sentry's own limits (develop.sentry.dev, Envelopes, Size Limits) are 200 MiB for a decompressed envelope and 1 MiB for an event or log item. Davy keeps the 1 MiB item limit, so an item that Sentry accepts fits. It caps a decompressed body at 64 MiB, because it keeps events and logs and drops attachments, the items that need Sentry's room.

| Input | Limit | Over the limit |
|---|---|---|
| Request body, compressed | 20 MiB | `413` |
| Request body, decompressed | 64 MiB | `413` |
| Memory one request holds while it is read and parsed | 256 MiB, shared by all requests | `413` when one request needs more, `429` when others hold it |
| Log records per request | 10,000 | `413` |
| Event item, and a `/store/` body | 1 MiB | the item is dropped, like any dropped item type |
| Log item in an envelope | 1 MiB | the item is dropped |
| Items per envelope | 1,000 | `400` |
| Event items per envelope | 1 (develop.sentry.dev, Envelope Items) | later event items are dropped |
| Release and environment of an event | 200 and 64 characters, as Sentry takes them | the event is kept without it, so it has no release or environment tag |
| `user.id` of an event | 256 characters, as for the device id of a session | the event is kept without it |
| Client report, feedback and session items per envelope | 10 that parse | the rest are dropped |
| Client report entries | 100 per report, 1,000,000 per entry, 100 reason and category pairs per project and day | later entries are dropped, a larger quantity counts as 1,000,000, a new pair is not counted |
| Sessions | 1,000,000 started per project and UTC day, 100 release and environment pairs per project and hour, 100 counts per `sessions` item, 1,000,000 per count, started within the last 5 days and at most 1 h ahead | counted in `client_reports` as `davy_daily_cap` or `davy_out_of_window`, a larger count counts as 1,000,000 |
| User feedback | 1,000 per project and UTC day, message 4,096 characters, name 128, e-mail 256, URL 2,048 | counted in `client_reports` as `davy_daily_cap`, longer text is cut |
| Frames symbolicated per event | 256, from the frame that threw outward | older frames stay minified |
| Source line kept per context line | 256 bytes around the column | the rest is cut, marked `…` |
| Log message | 64 KiB | cut at a character boundary, attribute `davy.truncated` set to `true` |
| Log queue | 50,000 rows or 128 MiB of record heap, held until written | `429`, or `413` for a batch larger than the queue |
| `payload_json()` output in `sql` | 16 MiB | the query fails with an error |
| Files in an artifact bundle | 10,000, and 1 GiB unpacked in total | assemble answers `error` |
| Parts in a chunk upload | 4, the announced `chunksPerRequest` | `400` |
| Chunk, decompressed | 8 MiB, the announced `chunkSize` | `400` |
| Chunks in an assemble request | 32, a 256 MiB bundle in 8 MiB chunks | `400` |
| New issues per project | 1,000 per hour of receipt, `--max-new-issues-per-hour` | the event is not stored and is counted in `client_reports` as `davy_issue_cap`, events of existing issues are stored; the first in an hour sends `issue.cap` |
| Days of errors a project keeps | `--max-error-retention-days`, none by default | the days kept are clamped to it, the setting stays stored |
| Confirmation link of an e-mail channel | works once, for 24 hours | the page answers `404` with one text for every link that does not confirm, on `GET` and `POST`, after one read and no write |
| Confirmation mails per channel without the operator | 2: the first, and one more once its link expired | the channel waits for `davy channel resend` |
| Confirmation mails per mailbox | 1 an hour, whatever channels or spellings name it (lowercase, no `+tag`, ASCII domain, no dots in a Gmail name) | the mail waits, and `davy channel resend` is refused until the hour is over, unless the SMTP server refused the last mail |
| Confirmation mails per server | 20 an hour, without mails the SMTP server refused | the rest wait for the next hour, and `davy channel resend` says when its mail goes out |
| Age of a chunk no assemble took | 1 hour since it was written or an assemble last named it | removed at the start of the next chunk upload, at most once a minute |
| Memory to parse one build, and the cache of parsed builds | 256 MiB each, as priced before parsing | assemble answers `error`, or the build is not parsed and its frames stay minified |

### Time and concurrency

- Requests pay for the memory of their bodies from one budget of 256 MiB before they use it: the bytes received, the decoder's window and tables, the room the decompressed body grows into, the tree a parse builds and the buffer it unescapes strings into, what symbolication adds to an event, and each log record. A decoder is priced by its encoding: 128 KiB for deflate, 384 KiB for gzip, whose header can hold three fields of 64 KiB, 9 MiB for zstd, and for brotli the window its stream asks for plus 6 MiB of Huffman tables. Decoding runs on the blocking pool of up to 512 threads, so an unpaid window of 16 MiB could have held 8 GiB. A tree is priced from the body before it is built (`src/heap.rs`), because memory follows the values, not the bytes: `[{},{},...]` costs over a hundred heap bytes for every three bytes of input, and an OTLP record copies the attributes of its resource. A queued event keeps what it paid until the writer has stored it, even when its client hangs up. A request that needs more than the whole budget gets `413`. One that finds the budget held by others gets `429` with `Retry-After: 1`. The 0.1.0 pentest found that the 8 parsing slots this replaces did not bound what each body parsed into. The test `a_small_body_of_many_values_is_413_before_it_is_parsed` sends a gzip body under 4 KB that would parse into 100,000 records.
- A slow client holds what it has sent until it finishes or times out. A client without a key holds at most 128 KiB of an envelope and its decoder while Davy looks for the key in the header line, and a client with a public key can send whole bodies. Either can hold the budget with slow bodies, and others get `429` for up to 30 seconds. Limits per client address are the reverse proxy's job.
- Reading a request body has 30 seconds. A slower client gets `408`. Slow headers are the reverse proxy's job, because SECURITY.md already requires one for TLS.

### Other inputs

- A `trace_id` that is not 32 hex characters is ignored, so it cannot break the log query in `issue_context`.
- The CLI replaces control characters other than newline and tab in titles, messages and attributes with `U+FFFD` before printing to a terminal. `--json` output is unchanged, because JSON already escapes them.
- The admin token is read only from `DAVY_TOKEN`. A token on the command line shows up in `ps` and shell history.
- The SMTP URL is read only from `DAVY_SMTP_URL`, for the same reason, because it holds the SMTP password.

### Before the cloud launch

These are fine for one team on its own server and must change before tenants share one:

- **Source maps per tenant.** Builds are stored by debug ID only. One tenant could upload a map under another tenant's public debug ID and rewrite its stack traces. The store key and the lookup gain the project.
- **Tenant scope in agent tools.** `sql` and `mark_fixed` see every project in the database.

## License and open core

- **Open, AGPL-3.0 (this repo).** The single binary someone runs themselves: Sentry, Logtail and OTLP ingest, issues, log search, uptime, alerts by e-mail, webhook and Slack, CLI, MCP, and a basic UI for one team.
- **Closed, in a private `davy-cloud` repo that depends on this crate.** The managed cloud: what it takes to run Davy for many teams at once.
- A contribution's author agrees that the owner may also license it under other terms, so the core can also be sold under a commercial license. Today that is a checkbox in the pull request template (`CONTRIBUTING.md`, "What to send"). A formal CLA may replace it before 1.0.
- Keep the core usable as a library: the cloud must not need a fork.

## Log storage (decided by benchmark)

Logs go into Tantivy, one index per day, documents stored zstd-compressed. At 10M rows it took 0.67× the raw size on disk against 1.80× for SQLite FTS5, and counted by level in 4.2 ms against 98 ms. Numbers, method and tradeoffs are in `docs/storage-benchmark.md`.

## Connect a new app

`davy connect SLUG --data DATA [--sdk SDK] [--local]` prints a JSON object
with `project: {id, slug, dsn}`, `supported_sdks`, and, when an SDK is named,
`sdk: {package, install, init, dsn_location}` and `test_event` (a POSIX shell
command posting an error without an SDK). Retrying reuses the project key.
SDK names are android, rust, go, node, python, dotnet and browser.
`project list --data DATA` prints JSON objects with id and slug.

Public DSNs use setup.json's public URL. Local DSNs use HTTP and the saved
listener's port and address family: wildcard binds become loopback; a
non-loopback specific bind is refused because it does not listen on loopback.
The CLI requires saved settings; serve flag overrides must also be saved with
setup before using CLI connect. MCP uses the running server's public URL.

MCP keeps its existing authority: `connect_project(slug, sdk?)` only reads an
existing project. A missing project names the local CLI command to create it.
It cannot mint ingest keys. `project_status(slug)` returns `event_count`,
`last_event_time`, `issue_count` and `last_log_time`, with RFC 3339 times
that are null before the first record. The event count and time come from
the issues index, which holds `event_count` and `last_seen`, and count the
events the project still keeps. Logs become visible after the log writer
commits. The two tools brought the MCP tool count to ten, and
`set_retention` to eleven, `log_patterns` to twelve and `usage` to thirteen, and `drop_rules`, `drop_rule_shadow` and `drop_rule_remove` (see [Drop rules](#drop-rules)) brought it to sixteen, and `drop_rule_live` (see [Agent tokens](#agent-tokens)) to seventeen, and `ledger` (see [Ledger](#ledger)) to eighteen, of which the admin token lists seventeen. `retention` in `project_status` shows the days
of logs and errors in effect and the instant before which they are deleted. `scrub` shows the
project's scrubbing settings.

## Server-side data scrubbing

Every project defaults to scrubbing sensitive keys, credential patterns,
credit cards (13 to 19 digits starting with 2 to 6, validated with Luhn)
and standalone IP addresses, excluding loopback and unspecified addresses.
E-mail and personal identity scrubbing default to off: applications set
user IDs, e-mail and feedback contacts deliberately for affected-user
counts and replies. Migration 15
adds `projects.scrub`, a JSON settings object; existing data is not rewritten.
The fields are `keys`, `credentials`, `cards`, `email`, `ip`, `personal` (booleans,
default true except `email` and `personal`) and `extra_keys` (at most 100 names of 100 bytes each).
Sensitive keys retain their name and get `[Filtered: sensitive]`. Strings
get fixed class markers, without a hash or a suffix from the removed value.

Events are scrubbed after symbolication and before typed parsing, grouping,
queueing, SQLite and issue search. Thus removed values cannot split issues.
Logs from every adapter are scrubbed once before the log queue and Tantivy.
SDK metadata, check-ins and feedback are scrubbed before conversion; MCP feedback uses
the safe defaults. Attachments, replays and unknown envelope items are dropped
without persistence. Uploaded source maps are trusted admin build artifacts,
not ingest attachments, and are outside this policy.

`davy project scrub SLUG --data DATA` prints settings; `--settings JSON`
replaces them, and fields it leaves out take the defaults above. Admin
bearer-authenticated GET and PUT `/api/projects/{project}/scrub` read and
replace the same object. Both refuse unknown fields, more than 100 extra
keys, keys over 100 bytes, keys with no ASCII letter or digit, which
would normalize to nothing, and keys with `%` or `+`, as a form-encoded key
in text is decoded before it is compared, so the decoded name is the one to
give. A stored policy is read leniently, so one
written by a newer version still applies. A PUT for a project that does not
exist answers `404` before it reaches the writer, and the writer fails only
that job, so other writes in its batch commit.

The API only tightens. An agent holds the admin token, and an event can
prompt-inject an agent, so a PUT must name every field and may not turn a
class off or remove an extra key. A weakening PUT answers `403` with what it
would weaken and the `davy project scrub` command that does it; the CLI
needs the data directory and may set anything. Changes are serialized, so
two tightening PUTs cannot together weaken. Every change is logged to
stderr at warning level, with the old and new policy and whether the CLI,
the API or an edit outside the API made it.

Enable identity filtering with `--settings '{"email":true,"personal":true}'`
or PUT the full policy with those fields to the admin API. `personal` covers
identity fields in `user` and feedback names, never OS, browser, runtime or
SDK names. `email` covers contact fields and e-mail patterns in text.
Keys are compared in ASCII. Before that, look-alike letters fold to the
Latin letter they look like: NFKD turns fullwidth and styled letters into
ASCII and drops accents, a fixed table maps Cyrillic and Greek letters
such as `о` and `ο`, and soft hyphens, zero-width and other invisible
format characters drop. So `passwоrd` with a Cyrillic `о`, `ｐａｓｓｗｏｒｄ`
and `pass\u200bword` are all `password`. Any other non-ASCII character
separates words. Extra keys fold the same way when stored, and apply
whether or not the `keys` class is on. An extra key matches a whole key or
its last dotted segment, so `customer_id` hides `app.customer_id`, as
OpenTelemetry attributes and tags name keys by namespace. A key longer
than 256 bytes is checked by its first and last 256 bytes. Each window is
folded whole: a run of separators folds to one, so no character takes more
than twice its bytes (`㎯` is `rad-s2`), and a character that decomposes into many letters
cannot push a root out of the window.
Sensitive keys split on separators and camelCase. Distinctive roots
(password, passphrase, secret, credential, accountkey, sharedaccesskey and
similar) match normalized substrings; short roots (auth, token, session,
pwd, ssn, cvv, cvc, signature) must end a word, and pin and otp must be a
whole word, so `spinner` and `shipping` stay. In a name/value pair, as in
HTTP headers, a sensitive `key`, `name`, `Name` or `Key` hides the sibling
`value` or `Value`. Key matches replace strings recursively and preserve
numbers, booleans and null; card detection also checks integer values. An
object key that holds a credential, a card, an IP address or (when `email`
is on) an e-mail address is renamed to its marker, and keys that collide get
a counter: `[Filtered: email]`, `[Filtered: email] 2`.

Structural fields skip the e-mail, IP address and card patterns, because
they identify, group or route a record: a release `1.2.3.4` is not an
address and a release `shop@1.2.3` is not an e-mail address. They are
`release`, `dist`, `environment`, `platform`, `level`, `logger`, `event_id`,
`trace_id`, `span_id`, `parent_span_id`, `monitor_slug`, `check_in_id`, and
in sessions `did` and `sid`, which release health counts users by.
Sensitive assignments and credential patterns still apply to them, so
`"release":"password=x"` or a token in `logger` is removed. A name is
structural only where the item keeps its own fields: at the top level of
an item or a log record's attributes, in an event's `contexts.trace`, in a
session's `attrs` and in each entry of session `aggregates`. Anywhere else,
as in `extra`, `tags`, breadcrumb data or other contexts, the same name is
free text and gets every pattern. A sensitive key under a structural name
is still hidden. IP candidates must have no ASCII letter, digit, underscore,
dot or colon on either side, so `Foo::bar` and
`v1.2.3.4.5` stay. A dot that ends a sentence is allowed, and an IPv4
address with a port (`10.0.0.5:5432`) is removed whole. Letters next to a
candidate count only in ASCII, as in the card and credential patterns, so
`é192.0.2.1` is found, and so is a version written right after Chinese or
Japanese text (`版本2.11.0.7`), which is removed as an address.
`project_status` exposes the current policy over MCP. Ingest holds each
project's policy for 2 seconds; a PUT replaces it at once, and a CLI edit
applies within 2 seconds without a restart. Disabling a class permits that
data to be stored in future records; it does not restore removed data.

Patterns use Rust regex's finite automata with fixed patterns; no configured
regular expressions are accepted. Each pass is linear in the string size,
and extra keys are compared through one hash lookup per key. Word
boundaries in the credential and card patterns are ASCII, so a card right
after a non-ASCII letter (`č4242…`) is still found, and non-ASCII text
keeps the fast automaton instead of the slower one Unicode boundaries need.
Text that
looks like JSON, form data or query parameters is inspected for sensitive
assignments, including JSON escaped inside a string (`{\"password\":\"..\"}`);
text without `=`, `:` or `%3` skips that pass. An assignment key may hold
non-ASCII letters, which fold as object keys do. A form-encoded key decodes
up to 3 times, so `p%2561ssword` (encoded twice) is `password`. A quoted
value ends at its closing quote; an unquoted one runs to the next `&`, `;`, `,`, `}`, `]` or
line break, so `password=a b c` hides all of `a b c`. A string with more than
256 sensitive assignments becomes `[Filtered: too many assignments]`. Opaque
request body strings and fields named as attachments are removed in full
when sensitive-key filtering is enabled. Log ingest checks the 10,000 record
limit before it scrubs.

Markers can be longer than what they replace, by more than 4 times for a
short credential such as `ghp_x`. Scrubbing pays for every allocation from
the request's memory budget before it makes it, in whole KiB, as parsing
does: twice for events and SDK items, whose tree is priced twice, once for
log records. A payment the budget refuses stops the scrub, and the request
answers `413` or `429` as an over-budget request does today; what was paid
and not used goes back when scrubbing ends. `tests/heap.rs` checks that
what a scrub pays bounds its peak heap. The regex automata and their
per-thread caches are allocated once and are not charged.

Measured on an Apple M2 Max, release build, with `cargo run --release
--example scrub_cost`, best of 5 runs on a shared machine: the worst input
found costs about 53 ms of CPU per MiB of JSON (1 MiB of `a:` with 100 extra
keys of 100 bytes; 48 ms with the default policy). 1 MiB of `ﷺ:`, a key
character that NFKD expands to 18 letters, costs 45 ms, 1,000 keys of 1 KB
that fold to twice their size cost 12 ms, and renaming 60,000 IP-address
keys takes 43 ms for 0.97 MB. A typical 2.8 KB SDK event
costs about 36 microseconds more with scrubbing than without. So a request
costs at most about 60 ms per MiB the memory budget lets it decode.

This is a conservative filter, not a detector of arbitrary encodings or
natural-language personal information. Known gaps: a URL password that
contains `/` (`https://u:a/b@host`), card numbers grouped with dots, an
assignment whose key holds a space (`api key=...`), a key encoded more than
3 times, an assignment with a non-ASCII separator (`password＝x`), a
sensitive name not wholly within the first or last 256 bytes of a longer
key, and look-alike letters outside the fold table pass unchanged. Use
the SDK's `beforeSend` for them.

## Usage and disk forecast

An operator or an agent asks three questions: what each project sends Davy, how fast it grows, and when the disk fills. Davy answers in resources, bytes and days, through the MCP tool `usage`, `davy usage` and a line of `davy doctor`.

### What is counted

- Migration 18 adds `usage_daily(day TEXT, project_id INTEGER, signal TEXT, records INTEGER, bytes INTEGER, PRIMARY KEY(day, project_id, signal)) WITHOUT ROWID`. `day` is the UTC day Davy accepted the data, as `YYYY-MM-DD`, the name of the log day directories. The signals are `errors`, `logs`, `sessions`, `feedback` and `checkins`.
- A record is one error event, one log record, one session or session aggregate item, one feedback item or one check-in. Client reports are not counted. An event sent twice with the same id counts twice, as both were received.
- `bytes` is the size of the item after decompression, as the SDK or shipper sent it: the envelope item's payload, the whole body of `/store/`, of a Logtail request or of an OTLP request. Scrubbing runs after it is measured. It replaces values with markers of about the same length, so the stored size differs by those markers only. `bytes` says how much data a project sends, not what it takes on disk: Tantivy and SQLite compress, index and keep payloads of only some events.
- Data is counted when it was accepted: as soon as the writer queue or the log queue took it, before the writer answers, so a request whose client hangs up after that still counts. A refused request counts nothing, and when a full queue refuses the later parts of an envelope, only the parts queued before count. The counts are what Davy received and accepted, not what it stored: the writer can still turn down an accepted item, such as a check-in it refuses or a session it skips, and a write that fails still counts.
- Ingest adds to a map in memory, keyed by day, project and signal. A project is one that a key authenticated and the signals are fixed, so the map holds at most a few entries per project. Every 5 s a task moves the map into `Job::Usage` jobs of at most 500 rows and waits until the writer commits each one. The writer runs every usage job in a transaction of its own, so a failed count write cannot roll back ingest in the same batch, nor ingest the counts. Counts the writer did not commit, because its queue was full or the write failed, go back into the map for the next flush. On shutdown the server stops the 5 s task between two sends, so a job it sent is answered and one that failed goes back into the map, flushes once more after the last request ended, and prints the error if that last flush fails. A crash loses the counts not committed yet: those of the last 5 s, or more while the writer is behind.
- The writer's sweep keeps the rows of the last 400 days, today included, so a year can be compared with the one before it. One sweep deletes at most 10,000 older rows, so the first sweep after a long outage holds the writer only briefly, and the next sweeps delete the rest.
### What is counted: stored logs, cut pairs, SQLite size

`usage_daily` holds what clients sent. A forecast of the disk needs what Davy stored, which pairs of day and project retention cut, and how SQLite grows. None of it can be rebuilt later, so migration 20 counts it from now on:

- `log_days(day TEXT, project_id INTEGER, records INTEGER, bytes INTEGER, cut INTEGER NOT NULL DEFAULT 0 CHECK(cut IN (0, 1)), PRIMARY KEY(day, project_id)) WITHOUT ROWID`.
- `store_days(day TEXT PRIMARY KEY, at INTEGER, bytes INTEGER, events INTEGER) WITHOUT ROWID`.

`log_days` counts the logs the writer stored:

- `day` is the index day: the record's timestamp after the writer moved one outside the window to when it was observed, so the day directory the disk walk measures. `usage_daily.day` stays the day Davy accepted the data.
- `bytes` are raw bytes as the pattern counters count them: the message, service, trace and span ids, and the attributes as compact JSON. They are counted for every stored line, on every day index, also on one created before the `pattern` field.
- A count is pending until the commit of its day holds, like the pattern counters. A failed commit takes the counts with the logs. Settled counts wait in memory, and the 5 s usage flusher sends them to the SQLite writer as `Job::LogDays`, at most 500 rows a job, which adds them to the rows in a transaction of its own. A job the writer did not commit goes back for the next flush. On shutdown the server flushes once before it stops the log writer, as that stop can take seconds and a kill then would lose the counts, and once after it, so the counts of its last commit go out too. A crash loses the last 5 s, as for `usage_daily`.
- The first job of a server carries when its log writer started counting. The writer keeps the first one ever as `firsts('log_days')`, in ms, which the setup page does not read. A day is whole when its start, 00:00 UTC, is at or after it.
- `cut` is 1 once retention deleted the pair's logs, and never goes back to 0. Retention queues the marks with the counts, in order, and the writer applies each job in that order, so a mark never lands before a count that came before it. A count that arrives for a pair already cut keeps `cut` at 1.
  - After a deletion from a day committed, under the retention lock and with the cut it deleted by, never a setting read before the lock: `Cut::Only(ps)` marks the projects in `ps`, and `Cut::AllBut(keep)` every row of that day but those of `keep`. A pass that finds the logs of the cut gone already marks them too, which restores a mark a crash lost for any day still on the disk: the first pass of a server checks every day again. It does so once per server, day and cut, so a day that new logs send back to the pass does not queue the same mark every minute.
  - A day removed whole, by retention or because its last log went, marks every row of the day once it was renamed into the trash.
  - The first pass of a server that lists the log directory without an error marks every row of a day that has no directory, nor a stray in its place. Those logs are gone whatever the settings say, so a mark a crash lost after a whole day went is restored too, even after a retention raise while the server was down. A listing with no day at all marks nothing: a restore that brought SQLite back before the logs, or a mount that is missing, looks the same as logs removed by hand, and a mark is never taken back. The first start that finds a day marks the rest.
- The sweep that prunes `usage_daily` keeps 400 days of `log_days` and `store_days`, at most 10,000 rows of each a sweep. A `log_days` row older than that goes only once it is cut, as a project may keep its logs up to 36,500 days. Log retention never deletes a row, it only sets `cut`, so the stored rate per day does not depend on retention. The prune and the sample run in a savepoint of the sweep's transaction: a failure is printed and rolled back alone, so it does not roll back the sweep's deletes or the jobs batched with it.

`store_days` samples SQLite once a day: the SQLite writer's sweep writes one row on its first run of each UTC day, after it deleted what expired. `bytes` is `(page_count - freelist_count) * page_size`, the live pages: space retention freed is reused, so the difference between two days is net growth. `events` is `SUM(issues.event_count)`, the events kept now, read from the covering index `issues_status_sorts`, so no event row is read.

`usage` and `davy usage` show `logs_stored` per project: records and raw bytes from `log_days` on the index days of the window, and per day. `logs.bytes` is what clients sent, decompressed, by accept day. `logs_stored` is raw bytes as the pattern counters count them, by index day. They measure different things and are never subtracted from each other. `logs_filtered` is the lines live drop rules dropped, by day of receipt: in `logs`, never in `logs_stored`.

Limits: a mark is set on a whole pair, so logs written to a day after retention cut it, such as a late log of a project that keeps fewer days, leave the pair marked. A pair whose logs a crash took between the deletion and the flush, whose day is still on the disk and no longer past its project's retention after a raise, stays unmarked. The forecast below reads these counts.

### Disk

Measured when asked, by walking the data directory. Sizes are allocated blocks, what the files take on the disk. Measured on an M2 Max with an APFS SSD, a release build and other builds running: 100,020 files in 31 directories took 2.0 s on the first walk and 0.25 s on the next two. A walk of 1,000,000 entries should take about ten times as long warm (an estimate, not measured), and longer on a cold spinning disk. The time limit below, not this estimate, bounds a walk.

The walk reads only what Davy owns, and only so much of it:

- It never follows a symbolic link. Each directory is opened relative to its parent with `O_NOFOLLOW`, so a directory swapped for a link during the walk is not entered, and a link at `logs` is not walked. The data directory itself may be a link.
- It stays on the filesystem of the data directory, which is the filesystem the forecast is about. A directory on another filesystem, such as a mount at `logs`, is not walked, and the measurement names it as left out.
- It reads at most 1,000,000 entries for at most 20 s, and enters at most 32 levels of directories. It reads the clock every 256 entries, so a single read that hangs, as on a stale network mount, holds the walk past 20 s.
- What it may not read, such as `lost+found` on an ext4 mount, what lies past a limit and what is not walked for the reasons above it leaves out, and the measurement is partial: `disk.partial` names the first 10 paths left out with why, such as `lost+found: permission denied`, counts them all in `skipped_count`, and says in `stopped` why the walk ended early. The sizes do not hold what was left out. A path left out beside `logs` leaves the forecast alone: it takes what is not logs as constant, and `used` comes from the filesystem. A path left out under `logs`, `logs` itself, or a walk that stopped early gives no forecast, because the growth of logs is then unknown, and `no_forecast` says so.
- Any other failure, such as a data directory it cannot open, answers `disk_error` in place of `disk` and `davy`, and the counts come back all the same.
- The server measures at most once a minute: the MCP tool `usage` answers from the last measurement while its walk ended less than 60 s ago and it is of the same UTC day, a failed one included. The age counts from the end of the walk, so a walk slower than a minute, as on a slow network mount, still answers the callers of the minute after it instead of making each of them start another. One walk runs at a time. A caller that arrives during it waits for that walk, not for one of its own, and waits as a task, so it holds no thread that ingest needs. The walk runs on one blocking thread in a task of its own, so a caller that gives up does not stop it and the next caller gets its result. A caller waits at most 30 s, then answers `disk_error` "the disk walk is still running after 30 s, ask again later": the 20 s limit is checked between entries, so a read that hangs on a stale mount would otherwise hold every caller. `davy usage` and `davy doctor` walk each time they run.
- A log day is a directory with a day's name. A file or link with that name counts as `other`, not as a closed day.
- Systems without `openat` walk by path. They keep the limits and the partial measurement, but can follow a directory swapped for a link during the walk, size files by length rather than allocated blocks, and cannot tell another filesystem.

- `logs`: each day directory under `logs`, closed days and today apart. A day after today counts with today.
- `sqlite`: `davy.sqlite` with its `-wal` and `-shm` files.
- `uploads`: `sourcemaps` and `chunks`.
- `other`: everything else under the data directory, the log trash included.
- The filesystem's total and free space, from `statvfs` through `fs4`. `used` is total minus free, so it counts files outside Davy too.

### Forecast

The forecast is a pure function of the sizes above, each project's log and error retention, the error events each project received and SQLite's daily size. Logs of all projects share one index per UTC day, so Davy measures how fast all logs together grow on disk, not one project's share: the counts in `usage_daily` are bytes received, which say nothing about bytes on disk. It gives two answers: the bound, which takes every project's logs as kept the longest log retention and decides `days_left`, `full_on` and `davy doctor`'s failure, and the estimate, which keeps each project's logs as long as that project keeps them.

Davy's own log lines are left out of the forecast, as they are few: measured, 191 raw bytes on a quiet server's first day, the one line that says Davy made its project, and none in the 30 minutes after or across a restart. Counted as logs, that line would take a server that stores only errors off `errors_only` within seconds of its start. So the forecast reads no raw bytes of Davy's own project, a closed day whose raw bytes are all its own is no log day, and its 30 days of logs set neither the bound's longest retention nor a part of the estimate. `davy usage` still counts its lines under it.

- **Growth** is how many bytes of logs reach the disk per day. Davy reads it from raw bytes, which `log_days` counts from the first hour, times how they pack on disk: the ratio of a closed day's size on disk to its raw bytes. A day counts for the ratio when it is whole, no retention cut a project on it, it holds at least 10 MB of raw logs, below which the fixed cost of a day index dominates, and the walk found its directory. Davy takes the newest such days of the last 30 closed ones, so a server quiet at weekends still fills its count, up to `possible`: 7, or the shortest log retention of a project with raw bytes when that is less, as a server keeping logs 3 days never holds more than 3 closed days uncut. Without such a project the shortest of all projects, then the server default, decides. Raw bytes per day are read from the newest 7 whole closed days: the low and high end of their range, and as the middle the larger of their median and their mean, so a server busy on 3 days of 7, or back from days without logs, does not read as quiet. The high end is at least the middle. The growth has a basis, in this order:
  - `measured`: `possible` days counted for the ratio. The growth is the median size on disk of those days, and the ratio is shown for reference. When a whole closed day newer than the oldest of them had under 10 MB of raw logs, the server went quiet since, and the median would keep its busy rate for up to 30 days: the growth is then raw bytes per day times the ratio of those days, the blend below with `n = possible`. Raw bytes per day see the quiet days: one to three quiet days in 7, such as a weekend, leave the middle at the busy rate, from the 4th the middle falls with the mean, and on the 7th quiet day it is the quiet rate.
  - `measured_disk`, for a server upgraded from a version that did not count raw bytes: it never counted, or the closed days the direct method reads include one that ended before counting started and has no row in `log_days`, which only a version that counted writes. A line a counting version stored on an older day, such as one a shipper replays, writes a row, so it does not make a new server look upgraded. The day counting started on is not such a day, as a new server holds it too, and a new server blends from its first whole day. A directory older than the 30 days of rows Davy reads has no row and reads as upgraded. A server that keeps logs 1 day holds only the day counting started on the day after an upgrade, so it cannot be told from a new one and forecasts from its hours for that day. The growth is the median size on disk of the closed days no retention cut, as before raw bytes were counted, until the server's own days catch up. The same holds when no closed day counted for the ratio although whole days exist, such as a server with under 10 MB of logs a day; `why` names the small days once the server has counted `possible` whole days and none of them measured, and that it counted too few whole days before.
  - `blended`: 1 to `possible - 1` days counted. The ratio weighs the median of the server's own days `n` times and the footprint benchmark `possible - n` times, and divides by `possible`. Low and middle round down, high rounds up. The growth is raw bytes per day times that ratio.
  - `first_day`: no whole closed day yet, at least an hour counted and at least one raw byte. Raw bytes per day are every raw byte counted times a day divided by the time counted, and the growth that times the footprint benchmark, plus the bytes of one day index once a line was counted. One partial day says nothing of the daily cycle, so the range is a third to three times that rate under 24 hours counted, and two thirds to one and a half after.
  - `errors_only`: logs add nothing, as Davy counted no raw log bytes in the 30 days of `log_days` it reads and the disk holds no closed log day since the first day the direct method reads, and a project received error events in the last 7 closed days, or today for errors that began today. The logs' growth and room are 0, and the bound and the estimate run on the error parts alone. `why` says that no raw log bytes came in the last 30 days, so the logs add nothing and the forecast rests on errors. It is `errors_only` too when logs came but the log basis has no forecast for too little history, such as a first log line on an old server, one stray closed log day or under an hour counted, and errors grow: logs count as 0 until they give a forecast, as a forecast from errors understates and says so, while none would hide a disk that errors fill. `why` then says logs are not in this forecast yet and gives the log basis's reason, and the summary adds that the disk may fill earlier once they count.
  - Under an hour counted and no closed day on disk there is no forecast, and the reason says how many minutes were counted. A server whose logs add nothing and whose projects received no error events in the last 7 days has no forecast on any day, and the reason says nothing grows yet.
- **Range.** Each basis gives a low, middle and high growth. The range is the second lowest and second highest of the window with 5 or more values, so one odd day at each end does not set it, and the minimum and maximum with fewer. A blend takes the range of its own days and the benchmark's minimum and maximum. The forecast decides on the high growth for `blended` and `first_day`, which lean on the benchmark or on a few hours, and on the middle for `measured` and `measured_disk`, which rest on the server's own days, also where `measured` takes raw bytes per day. `full_on_range` runs the same forecast at the high and the low growth: the earliest day the disk fills and the latest, null for never or beyond 10 years. For `errors_only` it runs at the errors' high and low: the bound's error parts and the estimate's, so it is a single day while the footprint benchmark alone gives bytes per event.
- **Confidence** is `high` for `measured`, `medium` for `blended` and `measured_disk`, and `low` for `first_day`, for a walk that left something out, and while counting started within the last 7 days, unless the basis is `measured_disk`, which does not read the counts. When a walk that left something out or recent counting makes it `low`, `why` ends with that reason. `errors_only` takes its confidence from the errors alone: `high` once SQLite growth measured bytes per event on 7 days, `medium` while the footprint benchmark gives the rest, and `low` while errors that began less than a whole day ago, so their rate rests on hours, or less than 7 whole days ago add over 5% of the bound's error growth, in parts per million rounded up as the 5% rule below counts, while logs are left out, and for a walk that left something out. A new project with a few events next to a busy one thus leaves the confidence as it is. Raw log bytes counted for under 7 days do not lower it, as the errors do not read that count, and neither does the 5% rule below, as errors are all that grows. `why` ends with the reason for `medium` and `low`.
- **Errors** grow SQLite per project, until the project holds its error retention. A project's events per day are the mean of what it received over the newest 7 closed days since its errors began, as errors come in bursts. They begin on the first day `usage_daily` holds errors of the project, or when it was made if that is later, so an old project whose errors began yesterday counts one day, not seven. Until a whole day has closed since they began, it counts up to now, over at least an hour. Bytes per event come from SQLite's own growth: the sweep samples SQLite's live pages and the events kept once a UTC day, and two samples at most 48 hours apart make a day when the events kept grew by 10,000 or more and the pages did not shrink, bytes per event being the one over the other. Pages that retention frees are reused, so a day measures the net growth, and below 10,000 new events sessions, check-ins and freed pages weigh too much. The newest 7 such days of the last 30 count, `own_days`. Until there are 7, the footprint benchmark fills in: an event's row with its indexes and an hourly row of its own, 627 bytes, plus 0.5724 of what the project's events average as sent, the payload kept as JSON, rounded up. The estimate weighs what the measured days give a project `own_days` times and the project's benchmark `7 - own_days` times, over 7, so `errors.basis` is `measured` with 7, `blended` with 1 to 6 and `footprint` with none. SQLite grows by the events of all projects together, so what the measured days give a project is their median times its benchmark over the mean benchmark of all projects, each weighed by its events per day: a project with larger payloads takes more of it. The bound takes the highest of the project's benchmark, the measured days' high end, the second highest with 5 or more days and the highest with fewer, and that high end scaled by the project's benchmark over the mean as the estimate scales the median, so no project's bytes per event in the bound fall below the estimate's. Each project adds its events per day times bytes per event a day until it holds its events per day times its error retention in days; one that holds that many already adds nothing. A project that received no event in the window adds nothing, and without any the answer has no `errors`. When fewer than 7 days measured their bytes per event and the bound's error parts add over 5% of what all its parts add until the disk fills, `high` confidence falls to `medium` and `why` says so. Each part counts what it still adds, at most its room, so errors that already hold their retention weigh nothing, and errors that alone fill a disk whose logs hold theirs weigh all. Where the bound never fills, the error parts count what they add within the 10 years past which a day reads "beyond 10 years", each at most its room, as a share of the room left to the limit, with the same 5% and rounding up. The logs then do not weigh in: 10 events a day at 2,100 B kept 100 years add 76.65 MB in 10 years, 0.05% of 150 GB to the limit, and stay `high` whether the logs hold their retention or had a quiet week.
- **The footprint benchmark** is `bench/footprint.json` (see [Storage benchmark](storage-benchmark.md#footprint-for-the-forecast)). The binary carries its ratio, day index and bytes per error event as constants in `src/usage/footprint.rs`, and a test fails when they no longer match the file or one is 0. The answer names the run they come from.
- **Steady state** is the most retention lets Davy take: the growth the forecast decides on times one day more than the longest log retention of any project, plus what SQLite, uploads and other files take now, plus what each project's errors add until they hold its error retention. However the growth splits across projects, no project keeps its logs longer than the longest retention, and a retention of N days deletes a day once it is more than N days old, so the disk holds N closed days and today. Steady state is an upper bound for how the growth splits across projects. When projects keep logs for different times it is a worst case: the forecast says so (`worst_case`), names the shortest and longest retention, and at the current rate of logs the disk fills on `full_on` or later, or never. An agent reading it also holds `set_retention`, so the summary asks it to watch free space over a few days before it shortens a retention for that day.
- **Headroom** is 10% of the filesystem. Filesystems reserve blocks for root, and Tantivy merges and SQLite checkpoints need room for a copy of what they rewrite.
- Davy grows in parts: the logs by the whole growth until they reach their steady state, and each project's errors until they hold its error retention. When `used` plus what is left to steady state stays below total minus headroom, Davy never fills the disk at the current rate. Otherwise `days_left` is the least whole number of days at which `used` plus what each part added by then, at most what is left of it, reaches that limit, and `full_on` that UTC day. A what-if that lowers the longest log retention frees the closed days it deletes at the next sweep, so the bound takes them off `used` and off what Davy takes now. A day more than 3,650 days away reads "beyond 10 years": `days_left`, `full_on` and both days of `full_on_range` are null and `beyond_10_years` is true, as an answer that far out says more about the rate holding than about the disk. `davy doctor` takes it as never. A disk already past the limit has 0 days left while Davy still grows. When Davy no longer grows, because it is at or past its steady state or no logs arrive, logs never fill the disk, even one already past the limit: other files filled it, a shorter retention would not help, and the summary says to watch free space instead of a false "full today" that `davy doctor` would fail on every day. An `errors_only` forecast that never fills says errors never fill the disk at the current rate, as each project's error retention holds Davy at its steady state. Arithmetic saturates, so a huge growth means 1 day left, not an overflow.
- **The estimate** keeps each project's logs as long as that project keeps them. It splits the middle growth of the logs by each project's raw bytes per day, read as for all projects together: the larger of the median and the mean of the newest 7 whole closed days, or on a first day the bytes over the time counted. Each project's growth is so its raw bytes times one ratio for all projects, and the estimate takes every project's logs to pack alike, which they do not, as nginx and syslog lines differ by almost 2 times in the footprint benchmark. A project's room is its growth times one day more than its retention, less what it holds now: its raw bytes that retention did not cut, from its retention's first day on, on days whose directory is on disk, times the same ratio. A raised retention so does not count days it already cut. A what-if that shortens a retention frees what that retention deletes at the next sweep. Errors count at the estimate's bytes per event. The estimate is never earlier than the bound: where its sums put the day earlier, as when its ratio puts less on disk than the walk found, it takes the bound's day, or never, and `estimate.clamped` is true, as raw counts and the disk then disagree. Without raw bytes per project the logs are one part kept the longest retention, and a what-if that lowers it frees the closed days it deletes, as in the bound. The estimate is null for a what-if of `logs_bytes_per_day`, which Davy cannot split by project.
- A what-if changes one input and runs the same function: `logs_days` sets a project's log retention, or every project's without a project, which changes the forecast when it changes the longest retention. A what-if for one project that leaves another project holding the longest retention cannot change the worst case, and `what_if_note` says so instead of returning the same numbers without a word; the estimate shows what it does, unless Davy counted no raw bytes per project, which the note then says too. On `errors_only` logs count as 0, so a `logs_days` what-if, for a project or all, changes the forecast only by the closed log days it deletes, makes no worst case, and `what_if_note` says so. A what-if for a project needs `logs_days`. `logs_bytes_per_day` sets the daily log growth of all projects together and gives a forecast without history. It cannot name a project, because Davy cannot tell one project's bytes on disk. A what-if for an unknown project, a `logs_days` outside 1 to 36500 or a project with `logs_bytes_per_day` is an argument error, before the disk is walked.

Limits: the forecast assumes the rate of the last week holds. SQLite grows by error events alone: sessions, check-ins, feedback and monitors are taken as they are now, and the rows of an issue and its tags, which come once per issue rather than per event, are left out of bytes per event, so the benchmark's figure is about 38 bytes under its cold run at 20 events per issue, and lower still for errors that each open an issue, until the server's own days measure it. The benchmark keeps every payload, while sampling keeps fewer of an issue with many events, which errs early. The bound keeps the highest of the benchmark, the measured days' high end and that end scaled to the project's payloads, so its error growth does not come down with measurement: for a busy issue with payloads of 3 to 4 KB, which SQLite stores at about 650 bytes an event, it is 3 to 5 times early, and with fewer than 5 measured days the single highest day of the last 30 decides. While retention deletes as many events as arrive, the events kept do not grow and no day measures, so the benchmark decides. A project's events per day read `usage_daily` from the first day it holds errors of the project, so a server upgraded from a version without it counts them from the upgrade day on. A server whose logs add nothing forecasts from errors alone. Its first logs count as 0 until the log basis has a forecast: up to 2 closed days after a first log line on an old server, an hour after counting began on a new one, and only once retention cuts a single stray log day with nothing since. Until then the forecast errs late by what those logs add, and the log basis may then name another day. On `errors_only` `full_on_range` covers bytes per event, not the rate, so on the benchmark both ends are one day even at low confidence. Capping by the longest retention errs early when the projects with most logs keep them for less, and growing at the full rate until steady state errs early too. The median size on disk of `measured` and `measured_disk` covers up to 7 days, so a rate that rose in the last three days is not seen yet, and where every day of the 7 holds 10 MB or more raw, a server busy on 3 or fewer days of 7 reads at the rate of its other days. Raw bytes per day take the mean where it is above the median, so one burst day raises the growth by a seventh of the burst for 7 days, which errs early, and a server that went quiet reaches its quiet rate on the 7th quiet day. Other files on the filesystem are taken as constant. The footprint benchmark ran on one machine with six real log corpora, so a blend leans on how logs packed there until the server measured `possible` days of its own, and a first day's range is wide on purpose. Its raw bytes are the log line, while `log_days` also counts the service, the ids and the attributes, so for logs with parsed attributes the benchmark's ratio is too high and a blend or a first day errs early. `davy usage` and `davy doctor` read the database while `davy serve` runs and cannot see its flags, so they assume a server default of 30 days of logs unless given `--log-retention-days`. Right after the shortest log retention is raised, a `measured_disk` growth reads the closed days the old retention already cut, so it reads low for up to 7 days; the ratio skips days whose pairs were cut. A file with several hard links counts once per link: Davy makes none, so only a file someone else linked is counted twice, which makes the forecast earlier, never later.

### Interfaces

- MCP tool `usage`, with `project`, `since` (default `7d`, at most `90d`, as `release_health` reads it), `view` (`summary`, the default, or `savings`, see [The savings view](#the-savings-view)), `top` and `what_if`, such as `{"project":"shop","logs_days":14}` or `{"logs_bytes_per_day":2000000000}`, which takes no project. It answers compact JSON: `disk` (`used`, `free`, `total`, `full_on`, `days_left`, `beyond_10_years`, `worst_case`, `steady_state`, `headroom`, `headroom_reason`, `room_left`, what may still be used before total minus headroom, `past_limit`, true when the filesystem uses that much already, `partial`), `estimate` (`full_on`, `days_left`, `steady_state`, `beyond_10_years`, `clamped`, true when it took the bound's day; null for a what-if of `logs_bytes_per_day` and without a forecast), `davy` (what Davy's files take), `growth_per_day` (the growth the forecast decides on, the high end of the range for `blended` and `first_day`, 0 for `errors_only`), `longest_log_days`, `shortest_log_days`, `forecast` (the summary), `basis` (`confidence`, `full_on_range`, the range of the growth alone, null for never or beyond 10 years, so in a worst case both days are the earliest, `why`, with the reason when confidence is low, and `logs` with the `basis`, one of `measured`, `measured_disk`, `blended`, `first_day` and `errors_only`, `growth_per_day` low, middle and high, `own_days`, `possible_days`, `raw_per_day`, `raw_days`, `counted_hours`, `ratio`, `ratio_range`, `own_ratio`, `footprint_ratio` and `footprint`, the run the constants come from, and `errors`, null when no project received error events in the last 7 closed days, or today for a project whose errors began today, with `projects`, `events_per_day`, `bytes_per_event`, `own_days`, `basis`, `growth_per_day`, the bound's, what errors add a day before they hold their retention, and `estimate_growth_per_day`, the estimate's, with `bytes_per_event` being it over `events_per_day`, rounded down; null for a what-if of `logs_bytes_per_day`, which has no basis), `what_if` and `what_if_note`, `projects` with each signal's `records` and `bytes` over the window and per day, `logs_stored` with the `records` and raw `bytes` of the logs stored on the index days from the window's first day to tomorrow, as a line may be up to a day ahead, and per day (a line sent in the window with a time before it is in `projects` only), `errors_discarded`, the error events of discarded issues Davy counted on the window's UTC days instead of storing them (see [Discarding an issue](#discarding-an-issue)), `logs_filtered`, the records and raw bytes of the log lines live drop rules dropped on the window's UTC days of receipt (see [Drop rules](#drop-rules)), `limits`, the object `davy project quota --json` prints of the project on the UTC day open now whatever the window, with log sizes as strings (`errors` and `logs`, null without a quota, else `quota`, `today`, `percent` and `refusing`, errors in events and logs in bytes received, `today` being what the writer stored, up to 5 s behind; `warn_percent`; `spike.errors` and `spike.logs`, each with `setting`, `default`, `off` or `set`, `per_second`, null when off, and `refusing`; `resets_at`; `refused_today` with `davy_quota` and `davy_spike`; `refused_log_requests_today`; and `busy_refused_requests_today`; see [Quotas and spike protection](#quotas-and-spike-protection)). Here every `refusing` is what the running server's gate says now: a quota by the counts it holds in memory too, and a spike rate, which only the server knows, for at most 10 s after a burst. `busy_refused_requests_today_no_project` counts the busy `429`s refused before a key was read. The rest of `projects` is the project's retention, `window`, `default_log_days` when a project has no log retention of its own and the forecast assumed the server default for it, and, without a forecast, `no_forecast` with the reason, or `disk_error` in place of `disk` and `davy` when the walk failed. Sizes are strings such as `4.1 GB`, in powers of 1000. Counts are kept per UTC day, so the window starts at midnight UTC of the day `since` names, `30m` at 15:00 included, and records and bytes per day both divide by the time since that midnight. A `since` in the future is an error.
  A disk past total minus headroom by files Davy does not grow has `days_left` and `full_on` null, as nothing Davy does fills it, and `past_limit` true, so a client never reads that null as room to spare; the summary says so too.
  The tool and the web UI's usage routes share one limit of 4 usage reads at once, as one read can take seconds on a large store: past it the tool answers `too many usage reads at once, ask again in a second` as an error and the routes `429` with `Retry-After: 1`.
- `davy usage --data DATA [--project SLUG] [--since 7d] [--logs-days N] [--logs-bytes-per-day N] [--log-retention-days N] [--max-error-retention-days N] [--view summary|savings] [--top N] [--json]` prints the same as text, with a line per project that has a quota, a spike rate other than the default or a refusal today, such as `logs 1.2 GB of 2.0 GB today (60%), spike errors 4000/s (default), logs off, refused today 0 over quota, 0 over spike`, followed by the log requests refused unread and the busy requests when there are any, a `basis` line and, when the low and high growth fill the disk on different days, a `range` line, at the high and low growth of logs, or of errors for `errors_only`, "at the earliest" in a worst case, and the rate as "up to" where the forecast decides on the high growth, or as JSON with sizes in bytes. `--view savings` prints the savings view instead (see [The savings view](#the-savings-view)). It opens the database read-only, so it runs next to `davy serve`.
- `davy doctor` extends its disk line: it warns when the forecast puts the disk full in under 14 days and fails under 2, with the fix to shorten retention with `davy project retention` or add disk, `--logs N`, or `--errors N` for an `errors_only` forecast, which it judges like any other. The bound's days left decide; beyond 10 years counts as never. The estimate never raises the status: it is never earlier than the bound, so it could not warn where the bound does not. It only lets a worst case under 2 days warn instead of fail, as follows. The line names its day where it differs from the bound's, and says what it assumes: each project's logs kept as long as it keeps them in a worst case, else the middle growth of logs. A worst case says "at the earliest at the current rate, if every project kept logs N days", and while the disk has days left it only warns where the estimate puts the disk full later than the bound, never, or is missing, as the worst case may then never fill on its day; where the estimate lands on the bound's day, under 2 days fails. Its fix asks to watch free space over a few days first. A `first_day` forecast likewise only warns while the disk has days left, names the hours it rests on and low confidence, and its fix asks to run doctor again once a whole day has closed before a retention is shortened. `--log-retention-days` gives the server's default log retention, 30 when not given. The line names that default for projects without their own, except on `errors_only`, where logs count as 0. Without a forecast for too little history, as on a new server, it judges free space alone. Without one for any other reason it warns, and its fix fits the reason, because a shorter retention would delete logs and bring no forecast back: a walk that stopped at its limit asks to watch free space by hand, a part of `logs` left out asks for `logs` as a plain directory on the data directory's filesystem that doctor may read, and a database or disk it cannot read has no fix beyond what its error says. The fix to shorten retention or add disk comes only with low free space or few days left.

### The usage page

The web UI shows the same report and savings to the person who runs Davy, and what each project stored per day. Two routes behind the session serve it; both only read.

- `GET /ui/api/usage` takes the parameters of the MCP tool `usage` but `what_if`: `view` (`summary`, the default, or `savings`), `project`, `since` (default `7d`, at most `90d`) and `top` (1 to 20, default 3). It answers exactly what `davy usage --json` and `davy usage --view savings --json` print, sizes in bytes, from the same code. A `view` other than the two, a `top` outside 1 to 20 or a `since` the summary refuses is `400` with the reason, an unknown project `404` with `unknown project "slug"`. It takes the disk from the walk the MCP tool takes it from: the server keeps one, at most a minute old, for both, so a page and an agent together walk the data directory at most once a minute.
- `GET /ui/api/usage/days` takes `project` and `since` (default `30d`, at most `90d`) and answers `UsageDays`: `days`, each UTC day from the day `since` names to today, `names`, the slug of every project, oldest first, `projects`, the first 8 projects, oldest first, or the one asked for, with a list per count in the order of `days`, and `other`, the rest summed, with `projects`, how many it sums, and `top`, the 3 of them that stored the most bytes in the window with their `stored`, the most first, or null when there is no rest or one project was asked for. So the answer of a server with 300 projects is that of 9, and a page draws at most 9 bands; asked for one project, it answers that project's counts alone. It reads the counting tables, one range read each on their day key, and never walks the disk.
  - `stored`: raw bytes of the logs stored on the day of their index, from `log_days`, with a line indexed for tomorrow on today, the weight of the spans stored the same way, from `trace_days`, plus the bytes of the errors, sessions, feedback and check-ins accepted that day, from `usage_daily`. Logs count what was stored, so a line a drop rule dropped is not in it; the other signals count what was accepted, as nothing else counts their bytes per day.
  - `accepted`: records of every signal, from `usage_daily`.
  - `filtered`: lines live drop rules dropped, from `drop_daily`.
  - `discarded`: error events of discarded issues, from `discarded_daily`.
  - `limited`, `refused`, `unreadable` and `sdk_dropped`, from `client_reports`: items Davy refused past a rate limit, a daily cap, a project's quota or the cap on new issues (`davy_rate`, `davy_daily_cap`, `davy_quota`, `davy_spike`, `davy_issue_cap`), for another reason of its own after it counted them (any other `davy_` reason, such as `davy_unknown_monitor`), check-ins it could not read (`davy_too_large`, `davy_invalid`), and items the SDKs reported they dropped before sending (every reason without the prefix). Those are kept 90 days. Client reports in bytes or time, of the categories `attachment`, `log_byte`, `profile_duration`, `profile_duration_ui` and `metric_second`, count no items and are left out, so a dropped 5 KB log line counts once. Davy keeps no count of the requests ingest refuses with `429` for a full queue or memory budget, so they are in none of these; those it refuses past a quota or a spike rate are in `limited` ([Quotas and spike protection](#quotas-and-spike-protection)).
  - `accepted` holds `filtered`, `discarded` and `refused`: ingest counts an item once a queue takes it, and the writer then drops a line a live rule matches, an event of a discarded issue, a check-in for a monitor that does not exist. `limited` is partly in it: a check-in past its rate limit and a session or feedback past the daily cap were accepted, an item past a project's quota never was. `unreadable` and `sdk_dropped` are not in it: Davy counts a check-in only once it reads it, and an SDK's dropped item never arrived.
  - Both routes take a place among the usage reads the MCP tool `usage` takes them from, 4 at once, and answer `429` past them.

The page (`/ui/usage`, **Usage** in the header) is one column of five parts. The rail picks a project, or all of them, and `?project=` keeps the choice in the address. The rail, the legend and the projects table list the projects in one order, oldest first, from `names`.

- **Disk.** Used, free and total, the room left before the last 10% of the filesystem, which Davy keeps free, the day the disk fills ("never", "beyond 10 years" or "today" where it says so, with the range of days when the low and high growth differ), the steady state once every retention is full, and the forecast's basis and confidence with its `why`, or the `no_forecast` reason. From `GET /ui/api/usage` with the default window of 7 days, so it agrees with `davy usage`. A disk `past_limit` has no room left and fills "now", never "never", and then, as when a day is forecast, the page says what makes room: free space on the disk, a shorter retention, or the savings below.
- **Stored per day.** A stacked area of `stored` from `GET /ui/api/usage/days` with the picked `project`, 30 days or, with `?days=90`, 90. A project takes its hue from its place in `names`, so it keeps it when picked alone: the first eight take the eight series hues in a fixed order, and the rest share one gray band named "Other, N projects". A band's key is `p:` and the slug, and Other's is empty, so no slug can stand for Other. A band that stored nothing in the window is left out, and a chart with no band says "Nothing stored in these days." Today is still counting, so its segment is drawn lighter and dashed, only once it holds something, and its label says "today, so far", as does its row in the table: the chart never shows today's start as a fall. A legend names the bands. The pointer or the arrow keys pick a day, and a line under the chart, a polite live region, reads it out: the total, then each band in the order of the legend, then for Other the 3 projects that stored the most that day and how to see one alone. **Show table** gives the same numbers as a table, a row per day, newest first, with a column after Other for each of its top 3.
- **Projects.** Per project the records and bytes of each signal, logs stored, logs filtered by drop rules, errors discarded and the log and error retention, from the same report as the disk. When a project has a quota, a column **Quota today** shows today's use of it from `limits`, logs first, such as `logs 1.2 GB of 2.0 GB` and under it `errors 40 of 5,000`, with `, reached` at 100% or more; a project without one leaves the cell empty, and with no quota anywhere the column is not there.
- **Savings.** The entries of `davy usage --view savings` from `GET /ui/api/usage?view=savings`: log patterns with their share, bytes per day, when a search last asked for them, their example line and the server's `rule` in words with its `command`, then retention that fits, noisy issues and drop rules on trial, each with its command. A drop command needs one project, so with all projects the patterns say to pick one. The page parses no command and matches no text: it shows what the server sent, and runs none of it. A command or an MCP call with a character `shown()` escapes gets no copy button, and a line says why, as what it would copy is not what it shows. Under the entries a line says what "last queried" counts; the server's whole note, written for agents, is behind a disclosure.
- **What became of what was sent.** A table of each project, and Other with its top 3, per UTC day, newest first, from the same days answer as the chart. Its header groups the columns as they relate: accepted, then of those not stored, filtered, discarded and refused, then rate limited, which is partly accepted, then never accepted, unreadable and dropped by the SDKs. A line above it says so, and that client reports in bytes or seconds are left out. It shows only the rows where something arrived, of the newest 14 days unless every day is asked for, and draws at most 300 rows, with a line that says how many it left out.

Project slugs, pattern examples, issue titles and rule text go through `shown()` and render as text, as in [Untrusted text in the browser](#untrusted-text-in-the-browser). The chart is SVG drawn by the page, without a chart library, its eight hues pass a check for contrast against the page and for color vision deficiency in light and dark, and the page loads as its own chunk the first time it opens, so it adds nothing to the first visit but its route.

## Quotas and spike protection

One project that floods Davy, by a bug that logs in a loop or a release that throws on every request, must not fill the disk or take the queue from the others. A person sets a daily quota per project and signal, and Davy refuses what a project sends past it until midnight UTC. No quota is set by default: a server that one team runs for itself has no reason to refuse its own data until someone decides so. A spike rate of error events is on by default, set well above any normal workload, so one project cannot take the store writer from the others ([Spike protection](#spike-protection)).

### Settings

- Migration 25 adds to `projects` the columns `quota_errors INTEGER CHECK(quota_errors > 0)`, `quota_logs INTEGER CHECK(quota_logs > 0)`, `quota_warn INTEGER NOT NULL DEFAULT 80 CHECK(quota_warn BETWEEN 1 AND 100)`, `spike INTEGER CHECK(spike >= 0)` and `spike_logs INTEGER CHECK(spike_logs >= 0)`, the table `quota_alerts(day, project_id, signal, kind, quota)`, which marks each quota alert sent, and the table `refused_requests(day, project_id, reason, quantity)`, which counts requests refused before their body was read ([Refusals](#refusals)). Old data: every project created before it has no quota (`NULL`), warns at 80% once it gets one, and has `spike` and `spike_logs` `NULL`, the defaults. Nothing is rewritten.
- `davy project quota <slug>` prints the project's quotas, today's use, the percent of each quota, whether each signal is refusing now, its spike rates, when the day resets and today's refusals of each reason, for a person; `--json` prints it as JSON, numbers only. `--errors N` sets the error events a UTC day, `--logs SIZE` the log bytes, `off` removes either, `--warn PERCENT` (1 to 100, default 80) sets when an alert warns, `--spike RATE` and `--spike-logs RATE` set the spike rates of error events and of log records, `off` turns either off and `default` goes back ([Spike protection](#spike-protection)), and `--clear` removes all of it. A size needs its unit, `B`, `KB`, `MB`, `GB` or `TB` in powers of 1000 as Davy prints sizes, such as `2GB`, `500MB` or `1000B`: a bare `1000` is refused, as nobody means a thousand bytes a day by it. A size above 1 PB or below 1 B is refused with Davy's own message. A running server reads the settings every 5 s, so a change takes effect within 5 s without a restart, which the command says.
- No MCP tool changes a quota. An agent reads them in `usage`, per project under `limits` from the same code as `davy project quota`, and `davy usage` and the usage page show them too ([Usage and disk forecast](#usage-and-disk-forecast)); a person decides what a project may cost.

### What is counted

- Errors count in events, logs in bytes as received, decompressed. An error event costs about the same to group and store whatever its size, up to the 1 MiB item cap, and a person thinks of errors as a count ("5,000 errors a day"). A log record costs what its bytes cost: one line of 64 KiB takes as much disk as a thousand short ones, and a quota in lines would let a project that logs whole payloads fill the disk inside its count. Both are the numbers `usage_daily` already keeps, `records` of errors and `bytes` of logs, so the quota, the usage report and the forecast speak of the same amounts. Sessions, feedback and check-ins already have daily caps of their own ([Sizes and counts](#sizes-and-counts)).
- The day is the UTC day, as in `usage_daily`. The counts live in memory in the gate (`src/quota/gate.rs`), a map from project to today's error events and log bytes behind one lock. The usage counter adds to it as it adds to its own map, with the same count and the same clock, so the quota counts exactly what the usage report counts: what a queue took. At midnight UTC the map starts empty.
- At start the server loads the settings and adds today's rows of `usage_daily` to the gate before it takes a request, so a restart does not give a project its quota again. It loses the counts of the last 5 s not yet written, as the usage report does.
- Only the server measures. The project is the one the key authenticated, the event count is what parsing found, and the log size is the decompressed body the server read. No field a client sends, such as an envelope item's `length` or a client report, adds to or takes from a quota.
- The request that crosses a quota is accepted whole: the gate checks before it reads a body, as checking after would cost the parse the refusal is meant to save. A project overshoots by at most the requests in flight when it crossed, each capped at 64 MiB decompressed ([Sizes and counts](#sizes-and-counts)). The next request is refused. A server killed hard loses up to 5 s of counts, which it then takes again; `davy project quota --help` says both.
- Davy's own log forward ([Self-monitoring](#self-monitoring)) asks the gate like any sender. Past the quota of its own project it drops the lines and counts them as `davy_quota`, so a server that logs in a loop cannot fill its own disk either.

### Responses

- An SDK route (`/store/`, `/envelope/`) past a quota answers `429` with `Retry-After` in whole seconds until midnight UTC, at least 1 and at most 300, and `X-Sentry-Rate-Limits` with an entry per refused category after Davy's fixed entry, with the same wait: `86400:replay;profile;profile_chunk:organization, 300:error:project:davy_quota, 300:log_item:project:davy_quota`. The wait stops at 5 min because an SDK that obeys a wait until midnight sends nothing after a person raises the quota; asking again every 5 min costs a refused project one cheap `429` per SDK, and a raised quota takes effect within 5 min. The scope is `project` and the reason `davy_quota`, so an SDK stops sending that category of that project until the time given, and its client report names why. A project past its log quota but not its error quota gets only the `log_item` entry, so its SDK keeps sending errors.
- `/store/` carries one event, an error event or a transaction, which only the body tells, so after the key is checked the body is read before anything is refused: a transaction is held to the span quota, an error event to the error quota.
- A request refused before its body was read has its body drained first: read and dropped, up to the route's body limit (20 MiB compressed) and for at most 2 s, without decompressing, paying for or parsing it. A client that writes its body before it reads the answer, as Python's `http.client`, Go and Node `fetch` do, would otherwise see a socket reset instead of the `429` and retry at once. A body that declares more than the limit, sends more, takes longer or waits for `100 Continue` is cut, and the answer says `Connection: close`, so the server reads nothing more of that connection.
- An envelope can hold several signals. Davy reads its items as before and skips an item of a refused signal without parsing its payload. When nothing is left to accept, the answer is `429` as above; when something is, it is `200` with the entries but without `Retry-After`, so the SDK keeps what was taken and stops sending the refused category. Sentry answers an envelope the same way.
- A log route (Logtail, OTLP) carries logs only, so it is refused after the token is checked and before the body is read. OTLP answers `429` with `Retry-After` and a `google.rpc.Status` with code 8, `RESOURCE_EXHAUSTED`, and the message `over the project's daily quota`, in the request's encoding, which the OTLP specification asks of a server that throttles.
- A Vercel drain is the exception. Vercel retries a failed delivery and turns off a drain whose deliveries keep failing, so a `429` until midnight would cost the project its drain, which a person then has to turn on again by hand. A drain past the quota answers `200`, and its records are dropped and counted as `davy_quota`. To count them Davy reads the body, so it reads it only for a project with a drain secret, after the signature matched: a body with a wrong signature is `403` and costs the quota nothing, so a stranger who knows a drain URL cannot fill a project's refusal count. A drain without a secret is refused unread with a `429`, as Logtail is.
- The fixed `Retry-After: 1` of a full queue stays: a `429` that set no `Retry-After` of its own gets it.

### Refusals

- Davy counts the items it refused in `client_reports` with the reason `davy_quota` and the category of the signal, `error` or `log_item`, on the UTC day it refused, and `refused_today` shows that count: items on every route, never requests. A refused `/store/` request counts 1 event. Of an envelope's events only the first counts, as Davy stores only the first ([Sizes and counts](#sizes-and-counts)). A skipped envelope log item counts its records, read from its `items` array without parsing them. A signed Vercel drain counts its records, as its body is read anyway.
- A Logtail, OTLP or unsigned Vercel request is refused before its body is read, so Davy does not know how many records it held, and counting it as 1 item would mix two units under one name. It counts 1 request in `refused_requests` with the reason `davy_quota`, shown apart as `refused_log_requests_today`; a refused OTLP trace request counts there too, and the key keeps its name, as released clients read it. The text of `davy project quota` names the error events, the log records and the requests apart. The refusals add up in memory and go to the writer with the usage counts every 5 s, in a job of their own, so a refused request never waits for SQLite. A count the writer did not commit goes back for the next flush.
- They are Davy's own counts, so they skip the cap of 100 reason and category pairs per project and day that bounds what SDKs report: an SDK cannot crowd them out. A project deleted in between is skipped.
- A request refused with a `429` because the body budget or a queue was full ([Sizes and counts](#sizes-and-counts)) is not a quota refusal, but a project that is refused this way for hours needs to be seen too. Davy counts it as 1 request in `refused_requests` with the reason `davy_busy`, under the project its key picked, shown as `busy_refused_requests_today`. When the budget runs out before the key is known, as for an envelope whose DSN is in its header line, or for a heartbeat, whose token names a monitor, it counts under project 0, no project, which `davy usage --json` and the MCP tool `usage` show as `busy_refused_requests_today_no_project`, and `davy usage` as a `no project` line when it is not 0. `refused_requests` keeps as many days as `client_reports`.
- The usage page counts them as rate limited, with `davy_rate` and `davy_daily_cap`. Those were accepted first and then refused by the writer, and these never were, so the page shows rate limited between what was accepted and what never was.

### Quota alerts

- A project's quota alerts go to the channels of the project and of all projects, like an issue notice, through the delivery and retries of [Alerts](#alerts). `quota.warn` goes out when a signal's use today reaches the warn percent of its quota, rounded down, and `quota.reached` when it reaches 100%. Each goes out at most once per project, signal, UTC day and quota: a person who raises a reached quota during the day gets `quota.warn` and `quota.reached` again when the new quota's lines are crossed, as the raise is what the first alert asked for. A request that jumps past both sends `quota.reached` alone; so does a flush that holds both.
- The gate notices a crossing as it counts what ingest accepted, when it reads new settings, and at start after it restored today's counts, so lowering a quota under today's use alerts within 5 s. The crossing goes to the writer with the refusals. The writer inserts a row of `quota_alerts(day, project_id, signal, kind, quota)` and queues the notice in the same transaction only when the insert added the row, so a restart, a second flush or a lost reply never sends one twice. `quota.reached` also inserts the warn row. At start the gate reads today's rows back, so it does not hand the writer a crossing it already sent. Rows older than 7 days go in the sweep.
- A webhook body carries a `quota` object: `{"id": 31, "type": "quota.warn", "project": "shop", "at": "2026-11-26T14:02:11Z", "quota": {"signal": "logs", "used": 1600000000, "quota": 2000000000, "percent": 80, "warn_percent": 80, "resets_at": "2026-11-27T00:00:00Z"}}`. `used` and `quota` are error events for `errors` and bytes for `logs`. The Slack line is `[shop] Logs at 80% of the daily quota: 1.6 GB of 2.0 GB`, or `[shop] Logs reached the daily quota of 2.0 GB, refused until midnight UTC`; errors are written as `4000 of 5000 events`. An e-mail has `signal`, `used`, `quota`, `percent`, `warn_percent`, `resets_at` and `at`.
- A DSN holder can drive a project to its quota, so these are bounded by construction: at most four a day per project, two signals and two kinds, which cannot crowd out an operator's monitor alerts.
- `davy doctor` warns for each project at or past a quota today, with today's use, and names the command that raises it. A project near its quota is not a problem for doctor: the warn alert says so. With no quota set, or none reached, the check is ok and says how many projects have one.

### Spike protection

A daily quota stops a project that sends too much in a day, but not one that sends a day's worth in a minute: a loop that throws ten thousand events a second fills the writer queue, and every other project's requests wait or get `429` for a full queue. Spike protection is a token bucket per project and signal on items a second: on by default for error events, off by default for log records.

- **The buckets.** Each project has a bucket for error events and one for log records, never one for both: an error event costs the store writer about 50 times what a log record costs the log path, and log senders send in batches, so a log burst in a shared bucket would refuse the same project's errors and check-ins. Sessions, feedback, check-ins and other envelope items meet no bucket; they are few and cheap, and a refused check-in reads as a missed run. A bucket of rate `rate` holds 10 seconds of it: a project that was quiet may send `10 × rate` items at once, then `rate` a second. It is a generic cell rate algorithm on one number per bucket, the time it is full again, in nanoseconds, so a check is a subtraction and a charge an addition, with no floating point and no timer. A bucket charges what the usage counter counts as accepted, with the same count and clock as the quota, after the request was taken, so a request of 5,000 OTLP records is taken whole and puts the bucket in debt. The debt stops 10 seconds past the refusal line: one request, however large, makes the project wait at most 10 seconds, so `--spike-logs 1` and one request of 2,000 records refuse logs for 10 s, not 33 minutes. The buckets live in the gate next to the quota counts, under the same lock, and are not stored: a restart starts every bucket full, and a changed rate starts its bucket full.
- **The default for error events, 4,000 a second with a burst of 40,000.** Measured on 2026-11-26 on a 12-core development Mac under a load of about 6 from other work, release build, with `bench/load-events.sh`: the store committed 5,683 to 5,866 error events a second over 8 connections, 7,312 over 16 and 7,854 over 32, each answered `200` only after the commit. An error rate of thousands a second is the incident this protects against, not a normal day. 4,000 a second is 70% of the slowest measured commit rate, so one project flooding errors leaves the writer at least 30% for the others. A server on slower hardware can lower it, and a project that really sends more can raise it.
- **No default for log records.** The log route took 116,343 rows a second over 4 connections (`bench/load-logs.sh`), and a heavy normal workload, 300 GB of raw logs a month, is about 290 rows a second on average ([Log storage benchmark](storage-benchmark.md)). Averages say little here: a collector that catches up after 12 minutes away sends 200,000 lines at once, a batch job 50,000 in a second, and with one bucket at the error default both were refused for tens of seconds, errors included. The log path already has its backstops, the body budget and the full-queue `429`, so a log bucket is a person's choice for a project they want to hold back, with `--spike-logs RATE`.
- **Settings.** `davy project quota <slug> --spike RATE` sets the rate of error events and `--spike-logs RATE` that of log records, `off` turns either off and `default` goes back to the default. The columns `spike` and `spike_logs` are `NULL` for the default, `0` for off and the rate otherwise. `--clear` sets both back to the default with the quotas.
- **Where it is checked.** On the same paths as the quota, after the key picked the project. Every log route is refused before the body is read, and the body is drained unread, as for a quota; `/store/` reads its body first, as for a quota. An envelope is read and parsed like an envelope past a quota: the items of a full bucket are dropped and counted, and the rest is taken, so a check-in or a session in the same envelope as a refused error event is kept. An envelope with nothing left is refused.
- **The response.** `429` with `Retry-After` in whole seconds until the bucket takes items again, at least 1, and an entry for the category of the full bucket, `S:error:project:davy_spike` or `S:log_item:project:davy_spike`, after Davy's fixed entry and any quota entries: `86400:replay;profile;profile_chunk:organization, 1:error:project:davy_spike`. The body and OTLP's message say `over the project's spike rate`. An envelope refused for both signals waits for the sooner of the two. A signal past a quota and its bucket at once is refused for the quota, with `Retry-After` until midnight UTC, at most 300 s, as waiting for the bucket would not help. A request that is taken answers `200` with the quota entries only and no spike entry: the bucket is full again within seconds, and an SDK that stops a category for the entry's whole wait would drop more than the bucket refused. A signed Vercel drain is checked against its signature first and answers `200` past a bucket, its records dropped and counted, as for a quota.
- **Refusals.** Counted like quota refusals, with the reason `davy_spike`: items in `client_reports` with their category, `error` or `log_item`, and log requests refused unread in `refused_requests`. The usage page counts them as rate limited.

### Cost and trust

- A request with an unknown key costs the one key lookup it cost before and counts nowhere: the gate runs only after the key picked a project.
- The check is one lock and three map lookups per signal (settings, today's counts, the bucket), the same as counting an accepted request, and asked once per request. A `429` does less than a `200`. On the log routes it drains the body without decompressing, holding or parsing it, and counting it is one more map entry under the same lock. `/store/` reads and decompresses the body first, up to the body caps, and parses it, as only the body tells an error event from a transaction, but scrubs, queues and commits nothing of a refused one. An envelope past a bucket is parsed, as its other items may be taken, but nothing of it is scrubbed, queued or committed. Measured on 2026-11-26 on the machine above under a load of about 40 from other work, release build, `ab -k -c 32 -t 5` with a 38-byte event, server CPU time divided by requests, before `/store/` read its body first: `/store/` took 14,011 events a second at 128 µs of CPU each, and refused 62,853 a second past a quota at 30 µs and 68,765 past the spike rate at 28 µs; an envelope took 12,678 a second at 132 µs and refused 67,957 past the spike rate at 58 µs. A refusal costs a quarter of an accept, and an envelope refusal less than half.
- `e2e/run.sh` waits for the next UTC day when less than 10 minutes of this one are left, as the quota and its count start again at midnight, then sets a quota of 2 error events on one project of the running release binary and sends events to its `/store/` route until one answers `429`, within a deadline of 30 s as the server reads the setting within 5 s. It asserts that `X-Sentry-Rate-Limits` holds `<Retry-After>:error:project:davy_quota` next to the entry for the categories Davy does not store, that another project still gets `200`, that `davy usage --json` shows the quota and, once the 5 s flush wrote it, at least one `davy_quota` refusal, and that `davy doctor` warns about the project in its `quotas` check.

## Self-monitoring

Davy records its own warnings, errors and crashes in a project of its own, usually `davy`, in its own store. An agent that triages an app over MCP finds the server's problems with the same tools: `search_logs` and `log_patterns` with that project for lines, and `issue_context` for a crash. `project_status` names the project under `davy.project`.

### On by default

Self-reporting is on unless `davy serve --no-self-report` is given. A server that runs as a service is read by an agent, not by a person who tails stderr, and the problems it reports are exactly what that agent needs to explain missing data: a day of logs retention skipped, a commit that failed, a notifier that cannot read its work. The cost is small and bounded, see below, and the project shows in usage, the forecast and `log_patterns` like any project, so it is never hidden disk use. Off by default, nobody would turn it on before the first problem, and then its lines would already be lost.

### Davy's own project

The project is marked, not found by its slug: schema version 22 adds `projects.own`, 1 for Davy's own project and 0 for every project a person made, with a unique index that allows one marked project.

- `davy serve` finds or makes it at start, before the store writer and the log writer start, so no second writer touches SQLite. It is made with 30 days of logs and the default scrub policy plus e-mail and personal data, and an info line says so and names `--no-self-report`.
- It takes the slug `davy`. When a person made a project `davy` before, that project stays theirs with its own settings and data, and Davy's own project takes the first free slug of `davy-self`, `davy-self-2` up to `davy-self-100`; the info line says why. `project_status` and `davy doctor` name the slug.
- A store that cannot be opened or a project that cannot be made is said on stderr, and the server runs without recording itself.
- The project is not counted as a first project or a first error of the setup steps, and the connect page's first log ignores it.

### Lines

Every line Davy printed to stderr goes through `self_report::{info, warn, error}` with a component, such as `log writer`, `retention`, `scrub`, `sweep`, `ui`, `usage flusher`, `checker` or `notifier`. The helper prints `component: message` to stderr as before, then offers the line to the sink. New code uses the helper, and `clippy::print_stderr` stays denied outside it. A failure that never printed, such as a writer job that fails and becomes a 5xx, makes no line.

- A record has source `davy`, service `davy`, the line's level, its message and the attributes `component` and `davy.version`. It is scrubbed with the project's policy, all but its filter of IP addresses: the server's own log is written by its code, and an address in it, where a wrong password came from or the proxy to trust, is what the operator reads it for. Keys, credentials, card numbers, e-mail addresses and personal data are still filtered (`a_line_keeps_its_addresses_and_loses_what_other_filters_take`). A crash is scrubbed with the whole policy, as a panic message can hold any value.
- Records count in usage under Davy's own project, like logs a client sent. The disk forecast leaves them out, see "Forecast".

### Bounds

- The sink is a channel of 1,024 lines. Offering never waits: when the channel is full the line is dropped and counted, stderr says once that lines are dropped, and the next line queued carries the count in `davy.dropped`. A message is cut at 8 KiB; stderr gets it whole.
- A component and message pattern (`logs::patterns`) is recorded 10 times an hour. The pattern is the first 12 tokens of the message with their variable parts masked, so two causes behind one long prefix share one limit. Further lines are counted, and the next one recorded carries the count in `davy.suppressed`. At most 1,024 patterns are counted at once; past that, once the windows that ended are forgotten, every new pattern shares one overflow window of 10 lines an hour. A count of a window forgotten before a line carried it, and the counts a dropped line carried, are added to the next `davy.dropped`, so no count is lost.
- When the forwarder is gone, such as after a panic of its thread, the first line offered uninstalls the sink and says once on stderr that Davy's own lines are no longer recorded.
- `davy serve` installs the sink before it starts the store and log writers, so what their first pass reports, such as a stray day of logs found by the first retention pass, waits in the channel until the forwarder starts once they run.
- One thread, the forwarder, makes the records and queues them on the log queue in batches of at most 256. It shares the log queue's bounds with ingest, and a full log queue drops Davy's lines rather than wait.

### Crashes

A panic of `davy serve` becomes an issue of Davy's own project: a fatal, unhandled exception of type `panic` with the panic message, the thread and the location as tags, a Rust backtrace and the release `davy@` and the version that panicked. It groups like any error, by its innermost frames of the crate `davy`, which are in-app, so a panic that repeats is one issue with a count.

- The panic hook writes a crash file before the hook that prints the panic runs, synchronously, so the report survives a panic that ends the process, and one in the log writer or the store writer, which could not record it. The file goes to DATA/crashes, made with mode 0700, as a hidden file of mode 0600 that is renamed into place, so a reader never sees half of one.
- The file holds the panic message as the panic made it: it is scrubbed when recorded, not when saved. The file is 0600 in a directory of 0700 that the hook checks is the process user's, and stderr gets the same text from the default hook.
- The forwarder records the crash files when it starts, every 5 s while the process lives, and once more when it stops. It scrubs each one with the project's policy as an event, queues it to the store writer, counts it in usage like an error a client sent, and deletes the file only once the store confirms it has the event. A store that does not take it, whether busy, stopped or failing, leaves the file for the next scan, said once on stderr. A file whose event the store has already, as when a delete failed, is deleted and not counted again.
- Only regular files of the process user named like a crash file are read, opened without following a symbolic link and without waiting, so a FIFO or a link in DATA/crashes cannot stop the scan or the shutdown. Other entries are named once on stderr and left alone. A file that cannot be read or parsed is set aside in DATA/crashes/refused for a person, and deleted once 20 wait there. A scan reads at most 1,024 entries of the directory. A hidden file of a write a kill interrupted is removed once it is a minute old.
- At most 20 crash files wait. A panic past them is printed and not saved, so a panic that repeats cannot fill the disk. A file holds at most 64 KiB, the innermost 100 frames that fit, and a message of 8 KiB; a larger file, another format or a file with more frames is set aside. Each scan records at most 10.
- The backtrace keeps the frames between the code that starts the panic (`core::panicking`, `std::panicking`, `rust_begin_unwind`) and the start of the thread (`__rust_begin_short_backtrace`).
- A Linux release binary carries the line tables of the crate `davy` (`debug = "line-tables-only"` in `Cargo.toml`, with `debug = false` for std and every dependency), compressed with zlib by the linker, so Davy's own frames have a file and a line. They add about 7 MB; the tables of every crate would add 29 MB compressed and 158 MB not. A macOS release binary has none and its frames name the function only: Apple's linker leaves line tables in the object files, which a download does not have, so they would add 4 MB to the binary and give nothing. A build from source with plain `cargo build --release` has them on both.
- `scripts/build-release` remaps the build directory to `.` and the cargo home to `/cargo`, so no path of the build machine is in a released binary or in a crash it records. Every file of the crate `davy` is named from the crate root, such as `src/logs/store.rs`, wherever Davy was built and wherever it runs: the frame of the panic hook in `self_report/crash.rs` shows what comes before `src/`, and that is stripped from every file, as is a leading `./`. A frame is in the app when its function's path starts with `davy::`, or, for a frame inlined without a path, such as `test_panic`, when its file is under `src/`.
- The hook is set by `davy serve` unless `--no-self-report` is given, and chains to the hook before it. It holds the quiet guard and reports its own failure on stderr only; it never panics, as a panic in a panic hook aborts the process. With `--no-self-report`, crash files an earlier run saved wait, and `davy doctor` names them. The hidden command `davy crash --data DATA` saves a test panic the same way, for the end-to-end test, and says on stderr that it is a test.

### Where it shows

- `project_status` carries a `davy` block for any slug: the slug of Davy's own project, its warnings and errors of the last 24 hours (error counts fatal too), the latest 5 crash issues recorded in them with their ID, title, last time, the time recorded and count, and the crash files that wait. A crash counts by the time it was recorded, so a panic saved days before the server came back up still shows; the panic time stays for display. An agent that polls one project sees that the server itself has trouble without asking for it. It reads the log index and the issues index of Davy's own project only, so it costs one count over a day of that project's logs. When it cannot be read, the block is `{"error": "..."}` and the rest of `project_status` answers as usual.
- `davy doctor` has a check `davy`. A crash recorded in the last 24 hours warns, with the latest crash issue and a fix that names `davy context ID --data DATA` and the MCP call `issue_context` with that `issue_id`. A crash file that waits warns, as only a `davy serve` with self-reporting records it. Otherwise the check is ok and counts the errors and warnings, naming `davy logs --data DATA --project SLUG --level warn` with the project's slug. Warnings and errors alone never warn: they are the server's own report and the other checks judge what they mean.
- The MCP instructions and the descriptions of `project_status`, `search_logs` and `issue_context` say where Davy's own problems are, so an agent knows without reading these docs.

### No feedback loop

A failure while recording one of Davy's own lines is never recorded in turn.

- The forwarder and every call into the sink hold a thread-local quiet guard. A line made while it is held goes to stderr only, so a line cannot recurse into the sink, and a failure in the forwarder, such as a store it cannot open or a log queue that is full, is printed and not recorded.
- The log writer prints and does not record a failed write of a batch of Davy's records, and a failed commit that held only Davy's records. Either would write to the index that just failed.
- The usage flusher prints and does not record counts it could not store when the counts held are those of Davy's own project alone.
- What the guards miss is caught by the rate limit: a loop records at most 10 lines an hour.

A sink, forwarder or project that fails never fails a request or the server: lines go to stderr as before. On shutdown the forwarder records what is queued before the log writer stops; lines from then on go to stderr only.

## Savings

Where logs and errors could take less: the patterns with the most bytes and when a search last asked for each, the log retention each project's searches need, and the issues that send most of a project's error events. The `usage` tool and `davy usage` show it as a view of their own.

### Search history

The savings view needs to know what people and agents read. Davy records each log search in `searches(id, at, by, project_id, since, until, level, pattern, query)` and adds it to its day in `search_days(day, project_id, searches, oldest_read_days)`, both added by migration 23:

- `search_logs` and `count_logs` over MCP record `by` `agent`. The logs page of the web UI records `by` `ui` for the first page of a search, once the search holds its permit, so a search turned away as busy is not recorded; the pages before it, the live tail's polls after it and the histogram are not searches of their own. `davy logs` opens the store read-only and records nothing, and neither does `issue_context`.
- A row holds the filters as the search ran them: the project's id or null for every project, the window in unix nanoseconds, the minimum level as a number from 1 (trace) to 6 (fatal), the pattern id as the signed bits of its 64 bits, and the query text, trimmed, or null. `at` is when it ran, in unix milliseconds.
- A search is queued fire and forget: a full writer queue drops it, so reading logs never waits on the writer and a burst of searches cannot hold ingest. The writer stores a search in a transaction of its own, so a search that fails rolls back no ingest. A query text over 1,000 bytes of UTF-8 is recorded as null, with the window and the other filters. The web UI takes a query of up to 1,000 characters, so a query of other scripts can pass it and still be over 1,000 bytes.
- Each insert deletes the rows 10,000 ids or more behind it, a range of the primary key, so the table holds at most the newest 10,000 searches whatever the rate. The sweep deletes searches run more than 90 days ago.
- `search_days` keeps, per UTC day of `at` and per project, or for every project with `project_id` 0 (a search over every project), the number of searches and `oldest_read_days`, the most whole days, rounded up, that a search of that day read back from when it ran. Each search adds one, the count stopping at the largest 64-bit integer, and keeps the larger oldest read. No trim of `searches` removes a day, so a busy day of short reads cannot hide a long read from earlier, and the days the rows cover tell how long Davy has recorded searches. The sweep deletes the days before the 90 days, at most 10,000 rows a sweep.
- The rows say what was asked, not who asked it: a query text an agent sends can hold anything, so the savings view reads it as data, and the table is in the `sql` tool's schema like any other.

### The savings view

`usage` with `view` `savings` and `davy usage --view savings` read the same window as the summary and answer with it alone, not the summary: `window` (`since`, `days`), `savings`, a list of entries, and `note`, which says that `last_queried` is approximate, which reads the view cannot see, and that discarding an issue also stops storing its real events. The summary stays the default view and is unchanged. `top`, 3 by default, from 1 to 20, bounds each kind of entry: at most `top` patterns, `top` shadow rules, `top` retention entries and `top` issues. Over MCP a `top` outside that range is clamped; `davy usage --top` refuses it. Sizes are strings such as `4.1 GB` over MCP and bytes with `davy usage --json`. The entries come in this order, each kind sorted by what it frees:

- `pattern`: the log patterns with the most raw bytes in the window, as `log_patterns` counts them, without the row of patterns too rare to count on their own. Each has `id`, `project` (the project asked for, else null), `service` and `level`, the most frequent, `example`, `bytes` and `per_day` (raw bytes, as `log_days` counts them), `share` of the window's raw bytes, `last_queried` (see [Last queried](#last-queried)) and `try`, `search_logs pattern=<id>`. When the counters behind them are cut short, unread or restarted, `patterns_partial` is true.
  In the view of one project a pattern also gets a share to keep with a drop rule (see [Drop rules](#drop-rules)): `suggest`, `keep 1%; a person can run: davy drop add --pattern <id> --keep 1% --data DATA -- <slug>`, the same as `rule`, the rule in the words `davy drop list` uses, such as `pattern <id> below warn, keep 1%`, and `command`, the command alone, `saves_per_day`, the raw bytes a day the rest would free, `per_day` times the share dropped, rounded down, and `shadow`, the call an agent makes to count the rule first without dropping anything, `drop_rule_shadow project="<slug>" pattern="<id>" keep="1%"`. The share is 1% for a pattern no search asked for and 10% for one a search did, so a pattern someone reads keeps a sample. `saves_per_day` of a pattern divides by the days of the window, as `per_day` does. The three are null when the pattern's lines reach warn, as dropping warnings and errors hides trouble, when a rule of the project names the pattern already, live or shadow, for Davy's own project, and in the view of every project, since a rule is of one project and a pattern's counters do not say which projects sent it. When a live rule of the project already matches the pattern's example, tried at the highest level of its lines and with its most frequent service, `suggest` is `an earlier rule decides these lines: rule <id>` and the others are null: the first live rule that matches decides, so a rule added after it would never see these lines.
- `shadow`: the project's shadow rules (see [Drop rules](#drop-rules)), the most bytes they would have dropped first, with `id`, `project`, `by`, exactly one of `pattern`, `level` and `message`, `service`, `keep_percent`, `created_at`, `expires_at`, `hours`, the hours it has counted, to one decimal, `would_drop`, the records and raw bytes it would have dropped in the window, `saves_per_day`, `rule`, the rule in words, `hides`, `suggest` and `command`. A rule counts from the latest of the start of the window, the time it was made and the start of the first UTC day it counted a line on as a shadow rule, so a rule that was live and is a shadow rule again divides by its days in shadow, not by the days it was live. `saves_per_day` is those bytes over the days counted, and null until the rule has counted a full day: a rate of a few hours says little about a day, so before that the entry gives the hours and the raw counts alone. `suggest` is `make it live; a person can run: davy drop live --data DATA <id>` and `command` that command alone, both null for a rule on Davy's own project or one that can drop warnings and errors (a message rule, a level rule at warn or above, or a pattern rule at any level): `hides` then says what it would hide, such as `every line that holds the text, warnings and errors included`, and is null otherwise. A person can still make such a rule live with `davy drop live`, which asks first. A live rule has no entry: what it dropped is `logs_filtered` in the summary.
- `retention`: the projects that keep logs longer than their searches read (see [Retention fit](#retention-fit)), with `project`, `logs_days`, `oldest_read_days`, `searches`, `history_days`, `saves`, `suggest`, `keep 14 days; a person can run: davy project retention --logs 14 --data DATA -- <slug>`, `command`, the command alone, and `try`, a read-only call that counts the logs the cut would delete: `count_logs project="<slug>" since=90d until=14d`, the slug as a JSON string. The command puts its options first and the slug after `--`, so a slug such as `-x` is not read as an option.
- `issue`: the issues that send most of a project's error events (see [Noisy issues](#noisy-issues)), with `id`, `project`, `title`, `events`, `share`, `suggest`, `fix it, or a person can discard it, which also stops storing its real events: davy issue discard <id> --data DATA`, `command`, the command alone, and `try`, `issue_context <id>`. Anyone with the project's DSN can send 100 events that group into a real issue, so the suggestion says what discarding costs.

Davy's own project (see [Self-monitoring](#self-monitoring)) has `pattern` and `shadow` entries like any project, its shadow entries with `hides` and no command, but no `retention` or `issue` entry and no share to keep: its lines are few, as one kind of line is recorded 10 times an hour, so a shorter retention saves little, and a crash of Davy is to be fixed in Davy, not discarded. A person can still discard one with `davy issue discard`.

No entry changes anything, and no `try` writes; `shadow` adds a rule that drops nothing. Only a person shortens a retention, discards an issue or makes a drop rule live, by running the command shown, as no MCP tool can do any of them: an agent's prompt can carry text someone else wrote, such as an event's message. `suggest` keeps the sentence an agent quotes; `rule` and `command` give the same parts on their own, so the web UI shows the rule in Davy's words and copies the command without parsing a sentence. The slug and the data directory in a command are quoted for a POSIX shell, and the data directory is absolute, so a command works from any directory. Davy has no default data directory, as every command that opens the store takes `--data`, so the command names it, and a person who runs Davy from a deep path sees that path in each command. The text view prints titles, examples and slugs with control characters and bidi marks as U+FFFD, so a log line cannot move the cursor or forge a line, and `davy usage --json` writes C1 controls and bidi marks as `\uXXXX` escapes. It says `1 day` and `1 search` in the singular. With nothing to suggest, `savings` is empty and the text says `nothing to suggest`.

### Last queried

`last_queried` is the time of the newest search that asked for a pattern, in RFC 3339, or null. It is approximate, and the view says so in `note`: Davy does not keep which lines a search returned, so it matches each search's filters against the pattern's example.

- It reads the newest 1,000 searches with a text or a pattern filter, a walk down the primary key that stops once every pattern has a time. A search with neither, which browses a window, asks for no pattern.
- A search asks for a pattern when its project is the project asked for, every project, or the view asks for every project, its minimum level is at most the highest level the pattern's records have, its pattern filter, if any, is the pattern, and its text, if any, finds the example. The text is parsed as `search_logs` parses it, against an index in memory of the examples' messages, at most 20 of them, written per view and dropped after. The window is not compared, as the example has no time.
- So it errs both ways: a search for a word in a line's attributes, or in the part of a line the example does not share, does not count, and a search whose window missed every line of the pattern does. A pattern asked for only by `davy logs`, which records no search, reads as never queried, and so does one asked for only before the newest 1,000 searches.

### Retention fit

Per project, Davy compares the oldest data its searches read with the logs it keeps.

- It reads `search_days`, not `searches`, so the trim of `searches` to 10,000 rows cannot hide a read: a day keeps its count and its oldest read whatever came after.
- A search read back to its `since`: at the time it ran, that is `at - since` rounded up to whole days. `oldest_read_days` is the most of the days of the project and of every project from 30 days back to today, and `searches` their sum. Browsing counts here, since a person who scrolls back a week needs that week.
- `history_days` is the whole days from the first day `search_days` holds to today, that first day left out as its first search may have come late in it, at most 30. Davy suggests nothing under 7, as a week without a search says little.
- With no search of the project or of every project in those 30 days there is no entry: Davy records the searches of the web UI's logs page, `search_logs` and `count_logs`, not `davy logs` or `issue_context`, and drops a search when the writer is busy, so no search may still be a read it did not see. The note says so for every entry.
- The suggestion is the smallest of 7, 14, 30, 60, 90, 180 and 365 days that is at least twice the oldest read, and at least 7 days, and under the project's log retention. With none smaller than the retention, there is no entry.
- `saves` is the raw bytes `log_days` counted for the project on the days the cut frees that retention has not cut yet: log retention keeps a day while it is not before the day N days back, so going from N days to S frees the day N days back up to the day before the day S days back, times how logs pack on this server, the forecast's middle ratio, else the footprint benchmark's. It is an estimate: the project's lines pack like the server's average. An entry that saves nothing is left out.

### Noisy issues

From `issue_hourly`, an issue is noisy when it sent at least 20% of its project's error events in the window, and at least 100 of them, as a share of a handful of events is not noise. `issue_hourly` counts events by their own time, floored to the hour, so a window counts the events that say they happened in it. A discarded issue is left out, as its events are already not stored. `share` is of the project's error events in the window, to two decimals. The suggestion is to fix it, or to discard it (see [Discarding an issue](#discarding-an-issue)).

## Drop rules

A pattern that fills a project's logs and that nobody reads can be dropped before it is stored. A drop rule names lines of one project, and the log writer drops them, or all but a share of them. A rule starts in shadow, where it drops nothing and counts what it would drop, so a person sees what a rule costs before it costs anything. Rules live in `src/drops.rs`.

### What a rule names

A rule names exactly one of:

- `--pattern ID`: the lines of a pattern below warn, 12 hex digits as `log_patterns` and the savings view show it (see [Log patterns](#log-patterns)). `other` is refused, as it counts many kinds of lines. A pattern groups lines by their text, not their level, so the same text logged once as a warning is skipped unless the rule says `--any-level`, which only `davy drop add` takes, never an agent. A pattern rule at any level is another rule than the same one below warn.
- `--level LEVEL`: the lines of that level and every lower one, so `debug` takes trace and debug. A line whose level was missing or not understood is never taken by a level rule, though it counts as Info elsewhere (see [Log levels](#log-levels)).
- `--message TEXT`: the lines whose message holds the text, byte for byte, case and all. With a `*` the text matches the whole message: the part before the first `*` starts it, the part after the last ends it, each part between comes in order, and the start and the end do not overlap, so `ab*b` does not match `ab`.

`--service NAME` narrows a rule to the lines whose service is that name exactly; `*` is no wildcard in it. Two rules of a project never match the same way: adding one equal to a rule the project has answers that rule, with `created` false, when that rule is in the state asked. When it is not, the add is refused with the command that turns the rule, `davy drop live ID` or `davy drop shadow ID`, so an agent's shadow rule never answers with a live rule and a person's live rule never answers with a shadow one. A person who adds a shadow rule equal to an agent's shadow rule takes it over: the rule becomes the person's, never expires, and the answer says so with `taken_over` true.

A message text and a service are refused when they are:

- empty, or over 256 bytes;
- only `*`: a message of only `*` matches every line, so the answer says to use `--level` or name the text, and a service of only `*` says to leave `--service` out;
- holding a character a person cannot see or tell from a space: a control character, a format character (Unicode category Cf, such as U+200B or a bidi mark), U+2028, U+2029 or U+00A0. The answer names it as `U+XXXX`.

`--keep N%` takes digits only, so `+5` and `5 %` are refused.

`--keep N%`, from 1 to 99, keeps that share of the lines the rule matches; without it the rule drops them all. Keeping is exact, not random: each rule adds N to a counter per line it matches and keeps the line each time the counter reaches 100, starting one step short of it. So the first line is kept, then exactly N of every 100 after it: 1% keeps lines 0, 100, ... 900 of 1,000 and 33% keeps 330. The counter lives in the log writer and starts over when the rule changes or the server restarts, so a line is kept at each start.

### In what order

Per project, the log writer tries the live rules in their order and the first that matches decides: it drops the line, or keeps it when its share says so, and no later live rule sees it. A line no live rule matched then goes to every shadow rule, each counting on its own what it would drop. So a shadow rule counts what it would add to the live rules in force, not what they already take.

A rule is added after the project's others. Making a rule live puts it after the project's live rules.

### Shadow and live

- A live rule drops a line before it is stored: the line is in no index, no pattern counter and not in `logs_stored`. Ingest still accepted it, so it counts in `logs` like any line a client sent, and it counts as `logs_filtered`, see below.
- A shadow rule drops nothing. Per UTC day it counts the lines it would drop and their raw bytes, as `logs_stored` counts raw bytes. The savings view shows each with what it would save a day and the command that makes it live, see [The savings view](#the-savings-view).
- `drop_daily(day, rule_id, live, project_id, records, bytes)` holds both counts per UTC day of receipt (`observed_at`), rule and state. The log writer counts in memory and the usage flusher writes the counts with the logs stored every 5 s, in the same transaction, so a crash loses the same last seconds of both. A rule a person removes keeps its counts until they are pruned, while an agent's shadow rule that the agent removes takes its counts with it, as they only counted a proposal. A removed rule's id is never used again, so a new rule never inherits them. The sweep deletes the days before the 400 days that end today, at most 10,000 rows a sweep, as it prunes `usage_daily`. Per day a project has at most a row per rule and state, and at most 50 rules at once.
- `usage` and `davy usage` show `logs_filtered` per project: the records and raw bytes live rules dropped on the UTC days of the window. Shadow counts are not in it, as nothing was dropped.

### Who may do what

The risk of a rule is a rule that drops what someone needs. So only a person makes a rule that drops, at the CLI, or by unlocking destructive changes for one agent token of level `full`, whose agent may then call `drop_rule_live` (see [Agent tokens](#agent-tokens)).

- A person adds, lists, toggles and removes rules with `davy drop`, the only way to write a live rule or make a rule live:
  - `davy drop add (--pattern ID [--any-level] | --level LEVEL | --message TEXT) [--service NAME] [--keep N%] [--shadow] --data DATA SLUG` adds a rule, live unless `--shadow` is given, and prints it as JSON.
  - `davy drop list [--json] --data DATA [SLUG]` lists the rules in the order the log writer tries them, with what each dropped or would drop in the last 7 days, today included. `--json` gives raw bytes.
  - `davy drop live ID [--yes] --data DATA` makes a rule live, `davy drop shadow ID --data DATA` makes it a shadow rule again, `davy drop remove ID --data DATA` removes it. A person holds a rule once they toggled it, and it never expires.
  - Before a shadow rule goes live, `davy drop live` prints on stderr the rule as the list words it, the lines and raw bytes it would have dropped in the last 7 days, and `it can drop warnings and errors too` when it can (a message rule, a level rule at warn or above, or a pattern rule at any level), then asks `make it live, so these lines are dropped from now on? [y/N]`. Only `y` or `yes` goes on; any other answer leaves it a shadow rule and fails. `--yes` asks nothing. Without a terminal on stdin and without `--yes` it refuses and says to add `--yes`, so a script never makes a rule live by accident. The command a listing prints carries no `--yes`, so a person who pastes it is asked.
  - `live` and `shadow` refuse an agent's rule that expired, though the sweep has not deleted it yet: it answers `no rule ID, or it expired`.
  - `list` opens the store read-only, and `live`, `shadow` and `remove` open it without creating or upgrading it. A data directory with no store, or a store of an older schema, is an error that says to run `davy serve --data DATA` first or once; a store of a newer schema is refused as elsewhere. `add` opens the store as `davy project` does.
- An agent may only add and remove shadow rules, over MCP, at most 10 of its own per project at once, and each expires 14 days after it was made. It removes only its own shadow rules. A rule that expired leaves its room at once and the sweep deletes it.
  - `drop_rules` lists the rules of a project or of all, as `davy drop list --json` does with sizes as text, each with `any_level`, true for a pattern rule that takes every level.
  - `drop_rule_shadow` adds a shadow rule, with the fields `davy drop add` takes but `--any-level`, and no other: a `live` or `any_level` field is refused as unknown. It answers the rule with `make_live`, `a person can run: davy drop live --data DATA ID`.
  - `drop_rule_remove` removes one of the agent's shadow rules, and the counts it made with it.
  - Each answer carries `note`: a shadow rule drops nothing and counts from within 5 s, only a person makes it live, and an agent holds at most 10 per project, each for 14 days.
  - An agent cannot stage a rule on Davy's own project (see [Self-monitoring](#self-monitoring)), whose warnings and errors `davy doctor` and `project_status` read, nor a level rule at warn or above, which names warnings and errors. Each is refused with an error that says why and that a person can add it with `davy drop add`.
  - The tools write through the store writer as `Job::Drop`, whose change is a shadow rule to add, one to remove, or one to make live. The last carries `access::Unlocked`, which only a token a person unlocked yields, so the guarantee below is in the type, not in a check of each tool.
- No route or ingest path writes a live rule or turns a rule live, and no MCP tool does for a token a person did not unlock: `drops::add` refuses a live rule from an agent, and the one agent path that calls `drops::set_live` needs the unlock. A shadow rule's listing names the command a person runs to make it live, `davy drop live --data DATA ID` with the absolute data directory quoted for a POSIX shell, so it works from any directory. An agent's prompt can carry text someone else wrote, so it can propose a rule and count it, never enforce it.
- A list words each rule as `pattern 0000000abcde below warn` or `at any level`, `level debug and below`, `message contains "ok"` or `message like "ok*"`, then `service "api"` and `drop all` or `keep 5%`. A message and a service are quoted, with `"` and `\` escaped by a `\`, so a text cannot close its quotes and read as more of the rule. The project, a message and a service are printed with control characters and bidi marks as U+FFFD, so a rule's text cannot move the cursor or forge a line. The JSON `davy drop` prints and every MCP answer are written through `text::json`, which writes DEL, C1 controls and those marks as `\u` escapes.

### Bounds and cost

A project holds at most 50 rules, live and shadow together, so the log writer tries at most 50 on a line. A project without rules costs a hash lookup per line. The server reads the rules at start, before the first line, and every 5 s after, and compiles them only when they changed: a message becomes a `memchr` finder, or a glob of finders, once per change, not per line. A change made with `davy drop` reaches the log writer within 5 s, at its next batch. A failed read keeps the rules in force and is reported as a warning of Davy's own project.

A pattern rule needs the line's pattern. It is worked out once per line, only when a pattern rule is tried, and the pattern counters take it from there instead of masking the line again, so a pattern rule costs nothing more on a line that is stored.

Measured on an Apple M2 Max with load average 3.3 to 8, with the commands below, which print these numbers:

- The judge alone, `cargo run --release --example drop_judge`: `Judge::keep` over lines made before the clock starts, fastest of 7 rounds, 20,000 access lines of about 90 bytes, or 1,000 lines of 64 KiB, the most a line holds. Rules that never match are tried in full on every line, the most a rule costs on a line that is stored.

  | case | ns per line (measured) |
  | --- | --- |
  | no rule | 1.9 |
  | 10 message rules, none match | 70.7 |
  | 50 message rules, none match | 327.4 |
  | 50 globs, none match | 222.9 |
  | 1 message rule that matches, keep 1% | 57.1 |
  | 1 glob that matches, drop all | 48.2 |
  | 1 pattern rule, drops a quarter | 923.4 |
  | no rule, 64 KiB messages | 2.0 |
  | 10 message rules, none match, 64 KiB messages | 18,719.9 |
  | 50 message rules, none match, 64 KiB messages | 146,084.7 |
  | 50 message rules, 64 KiB of near misses | 92,617.8 |
  | 50 globs, 64 KiB of near misses | 252.3 |

  A message rule reads the whole message, so the cost grows with its length: 50 rules on a 64 KiB message take about 0.15 ms. That is the most a line can cost, so messages are not cut short before a rule reads them. The pattern rule's time is mostly working out the line's pattern, which a stored line needs anyway.
- End to end, `cargo build --release --example fill_logs` and then `target/release/examples/fill_logs DATA 300000 24 4 RULES` (300,000 records of the made-up API over 24 hours in 4 projects, made before the clock starts and handed to `LogWriter` without a copy, wall time including the last commit), with `RULES` shadow rules per project whose message texts no line holds, so every rule is tried on every line and none matches. Five rounds, rotating which run went first:

  | | median (measured) | fastest |
  | --- | --- | --- |
  | 0 rules | 9.65 µs per record | 9.54 µs |
  | 10 rules per project | 9.64 µs per record | 9.47 µs |
  | 50 rules per project | 9.57 µs per record | 9.49 µs |

  The rounds of one run differ by up to 0.5 µs, more than the 0.33 µs 50 rules add by the judge's numbers, so a whole run cannot tell the rules apart.

### Davy's own project

Rules apply to Davy's own project (see [Self-monitoring](#self-monitoring)) like to any project, as its lines go through the log writer.

- A shadow rule hides nothing: Davy's warnings and errors are stored and shown in `project_status` and `davy doctor` as before, and the rule counts them.
- A live rule a person made drops Davy's own lines it names before they are stored, warnings and errors too when it names them (a level rule at warn or above, a message rule, a pattern rule at any level): they are then missing from `search_logs`, `log_patterns`, the `davy` block of `project_status` and the counts of `davy doctor`, and counted as `logs_filtered`. They still go to stderr. A rule can only take what it names, so a rule of `--level debug` takes none of Davy's lines, which are info and above.
- Crashes are issues, not log lines, so no rule drops one.

### Migration 24

Schema version 24 adds both tables in one entry, so a branch that takes the same number renumbers one line:

- `drop_rules(id INTEGER PRIMARY KEY AUTOINCREMENT, project_id, position, live, by, pattern, level, message, service, keep_percent, any_level, created_at, changed_at, expires_at)`, with checks that `live` is 0 or 1, `by` is `person` or `agent`, `keep_percent` is from 0 to 99, exactly one of `pattern`, `level` and `message` is set, and `any_level` is 0 or 1, default 0, and 1 only on a pattern rule, and a unique index on what a rule matches, `any_level` included, so two rules of a project never match the same way. `pattern` holds the signed bits of the id, `level` the level from 1 (trace) to 6 (fatal), and times are unix milliseconds.
- `drop_daily(day, rule_id, live, project_id, records, bytes)`, `WITHOUT ROWID`, keyed by day, rule and state.

### Tested end to end

- `e2e/drops.mjs`, run by `e2e/run.sh` against the running server, adds two live rules with `davy drop add` (debug and below, and half of the lines holding "health check") and sees a rule naming both a level and a message refused. Over MCP it sees `drop_rule_shadow` refuse a `live` field, adds a shadow rule on "poll tick" whose `make_live` names `davy drop live`, and sees `drop_rule_remove` refuse a person's rule, and `drop_rule_shadow` refuse a rule on Davy's own project and a level rule of warn. After the 5 s reload it posts 19 Logtail lines and checks the exact counts in `davy drop list` (4 and 2 dropped, 10 would drop), the 13 lines `davy logs` finds, `logs_filtered` of 6 in `davy usage`, and the shadow entry of the savings view: sizes as strings over MCP, bytes from the CLI, no `saves_per_day` in its first hour, and, as a message rule can drop warnings, no command but `hides`. The info pattern of the poll lines gets keep 1% with its `davy drop add` command, the warn line no suggestion. It then runs the command the listing prints with `sh` and no terminal: it prints the rule and what it would have dropped, refuses and says to add `--yes`, and the rule stays a shadow rule. With `--yes` the rule is live and the person's, and the agent can no longer remove it. A person who adds the same shadow rule as an agent takes it over, with `taken_over` true and no expiry.

## Cold tier

Agents search the last days most, and want old logs kept long and still searchable. Day indexes are fast but take 0.55× to 1.03× of the raw bytes. So a closed day older than the hot days turns into cold files: compressed, read by the same queries, slower to search, and 0.05× to 0.16× the size of the index. Recent days stay as they are. A file is immutable, says what it is and its version, and has a footer from which a reader fetches one block by its byte range, so cold files can live in object storage (see Object storage).

### Files

- `data/logs/cold/YYYY-MM-DD/N/<project>.dlc` holds a project's logs of the day, with its pattern counters next to it in `patterns-<project>.json`. `N` is the segment, from 1 up: logs that arrive for a day already cold become the next segment.
- A file is a head (`DAVYCOLD`, version), blocks, an optional zstd dictionary, a footer and a trailer (`DAVYCOLD`, version, footer length). Every number is little endian. `src/logs/cold_format.rs` has the layout.
- A block is a 25-byte header and a zstd frame of about 1 MiB of rows, stored column by column: timestamps as deltas, levels, sources, pattern ids, then the strings. The header holds the rows, the size decompressed, the oldest and newest timestamp and a bit per level, so a search skips a block by its header and a count takes whole blocks from it.
- The footer repeats each header with the block's offset, length and checksum (64 bits of BLAKE3), and ends with a checksum of itself. A file is written once, synced with its directory, and never changed.
- zstd level 9, 1 MiB blocks and no dictionary, chosen by `examples/cold_bench.rs` on the six real corpora and the synthetic rows of the footprint benchmark (`docs/storage-benchmark.md`, "Cold tier"). Cold files take 0.05× to 0.12× of the raw bytes, 0.05× to 0.16× of the day index. Level 19 saved up to 17% more and converted 7 to 21 times slower. A dictionary trained per file never paid for the bytes it takes.

### When a day turns cold

- `davy serve --hot-days N`, 1 to 36,500, or `off` to keep every day hot. The default is 7. An agent debugging a problem asks about the last hours and days, so a week keeps those searches at the speed of the day indexes, and a search older than a week can wait a few seconds. A week of hot days also leaves the forecast the 7 closed days it reads to measure how the server's own logs pack. A shorter default would save little: at a cold ratio of 0.16 each hot day costs about 0.84 of a day's index more than a cold one, so with 30 days kept, 7 hot days take 1.8 times the disk of 1 (11.7 day indexes against 6.6). `davy usage` and `davy doctor` take `--hot-days` too, as they cannot read the server's flags.
- A day older than every retention is deleted by retention, never converted. A day that retention would still cut, for a project with a shorter retention, is cut first and then converted.
- The log writer starts one conversion at a time, the oldest day due first, on a thread of its own, so ingest goes on. Measured with `examples/cold_ingest.rs` on an M2 Max at background priority, ingest ran at 55.2k rows/s while a day of 1M logs turned cold and at 56.2k rows/s with no conversion, 0.98 of it. The conversion took under 19.1 s.
- The steps, each of which a crash may end:
  1. The writer commits and closes the day, writes its pattern counters and seals it for segment N: `cold-seal` in the hot day holds N.
  2. The converter writes segment N into `cold/YYYY-MM-DD/.N.tmp`, syncing each file and the directory.
  3. The writer takes the retention lock, checks that the seal still holds and renames `.N.tmp` to `N`. From this rename a reader takes segment N and leaves the hot day out.
  4. The writer renames the hot day into `.trash` and removes it there.
- Exactly once, through a crash. A reader takes a day's hot index unless its seal names a segment that exists, and every segment that exists. So before step 3 the logs are read from the hot day only, and from step 3 on from segment N only; the rename is atomic. At start the writer, under the retention lock, finishes a sealed day whose segment exists (step 4), takes the seal off one whose segment does not, and removes every `.N.tmp`. A recovery that fails, say on the lock, is tried again on each tick, and no day turns cold before it succeeds; a day whose step 4 fails again is tried again as below, a day whose seal cannot be taken off is reported and left out until the server restarts, and the other days go on (`a_failed_recovery_is_tried_on_each_tick_and_no_day_turns_cold_before`, `a_day_that_fails_recovery_does_not_hold_back_the_others`). `a_crash_after_any_step_loses_and_doubles_nothing` stops a conversion after each of the four steps, starts a writer and checks that the same logs, counts and pattern totals come back, once each.
- Late logs. A log for a day that is cold opens a new hot index for that day, searched with its segments, which turns cold as segment N+1 once it is closed and past the hot days (`a_log_for_a_cold_day_is_kept_hot_and_turns_cold_as_the_next_segment`). A log for a day being converted takes the seal off: the converter stops, step 3 drops what it wrote and the day stays hot until the next try (`a_log_for_a_day_turning_cold_keeps_it_hot`). The writer is the one thread that writes logs and renames segments, so a write cannot fall between the check of the seal and the rename. Retention deleting from a sealed day takes the seal off the same way. A seal that names a segment that exists has step 4 done first, so the log goes into a new hot index and the next segment; a seal with no job and no segment, left by a failure, is only taken off (`a_log_for_a_day_with_a_stale_seal_and_no_job_takes_the_seal_off`).
- A day whose conversion fails before the rename stays hot, is reported as a warning on stderr and in Davy's own project, and is not tried again until the server restarts (`a_conversion_that_fails_leaves_the_day_hot_until_the_next_start`). So is a day whose pattern counters cannot be saved, before it is sealed. A retention lock still held when its wait ends at step 3 is no fault of the day: what the converter wrote is dropped, the seal is taken off and the day is tried again a minute later (`a_lock_held_at_the_rename_leaves_the_day_hot_for_a_later_try`). A failure after the rename, syncing the directories or trashing the hot day, keeps the seal: the segment is read and the hot day is not. Step 4 is then done again by the next log for the day, the next start, or the writer once a minute until it works, with one warning each time it fails. No other day turns cold before, as what stopped step 4 would stop it for the next day too, and each such day holds its logs twice (`a_failure_after_the_rename_keeps_the_seal_and_the_next_tick_finishes`, `a_failure_of_step_4_that_stays_is_tried_each_minute_until_it_works`, `a_late_log_for_a_day_whose_step_4_failed_is_taken_once_the_fault_is_gone`).
- Pattern counters move with the day, so `log_patterns` and the savings view read cold days as before.
- Conversion respects the retention lock (`retention::Lock`) and runs only in the server, which holds the data directory's lock.

### Search over cold days

- `search_logs`, `count_logs`, the histogram, `davy logs` and the web UI read hot and cold days through one function, `search_for`, and give the same rows and counts for the same logs. Hot and cold rows go through the same `Row` and `to_hit`.
- Time, project, level and pattern are compared column by column. Text goes through Tantivy itself: rows that may match are indexed into an index in memory with the schema of their day, and the query runs there as the day would run it. So a cold row matches exactly what it matched hot, for every query the language has. Indexing is the slow part, so first a row must hold every word the query cannot match without, lowercased as Tantivy lowercases it; for an `OR` the clause's rarest-looking list counts, the one whose shortest word is longest. `the_same_logs_hot_and_cold_match_every_query_the_same` writes the same 880 logs hot and cold and runs 202 queries against both, comparing hits and histograms: words in any case and in Unicode, phrases, `AND`, `OR`, `NOT`, `+` and `-`, groups, boosts, phrase prefixes, `*`, fields, attribute paths, ranges, `IN` sets, trace ids, each with a project, a level, a limit of 1 and 7, and windows, patterns and later pages. A query the day refuses, a range or `*` over an attribute path, is refused cold too.
- Newest first. Days are read newest first and blocks newest first by their headers, and a search stops once no block left can hold a log newer than those it has. A search the hot days fill opens no cold file (`a_search_the_hot_days_fill_opens_no_cold_file`).
- A time budget of 5 s for the cold part (`cold::BUDGET`). A text query whose words most rows hold reads about 30k to 90k rows a second (benchmark), so a large cold window could take minutes. When the budget runs out the search returns what it found and `unscanned_to`: logs from the start of the window to that time may be missing. The logs it found at or before that time are dropped, as blocks not read may hold newer ones, so the answer holds every log from its newest down to `unscanned_to`, none missing in between. 5 s keeps an agent's tool call well under the timeouts MCP clients use, and covers a full scan of 10M rows or more, or a selective text query over a few million.
- A count takes a block from its header when the block lies inside the window and holds no level below the one asked for, with no text or pattern to match, so such a count decompresses only the blocks at the window's edges. It checks the block's checksum first, so a count and a search leave out the same blocks; reading the bytes counts against the budget like a search does.
- A block or file that fails its check is left out and counted, never a panic and never a silent wrong count: the note says how many rows of how many blocks and files, and `davy doctor` names them. A file must say it is of the day and the project it lies under, with its times and every block's within that UTC day, so a file copied from another day or to another project's name is left out, not read twice or as another project's (`a_file_copied_from_another_day_is_left_out_and_counted`, `a_file_under_another_projects_name_is_left_out_and_counted`).
- What the caller sees. `search_logs` returns the hits as before, and when it read cold days a second text, `{"cold": {cold_from, cold_to, scan_ms, rows_read, unscanned_to?, corrupt_*?}}`. `count_logs` adds the same object under `cold`. `davy logs` prints the rows on stdout and one line about the cold part on stderr, and with `--count --json` the `cold` object. `issue_context` adds the note as `logs_cold` and `project_status` as `last_log_cold`. In the web UI the logs page, its histogram and an issue's logs get `cut` with the same facts and say where a scan stopped and how many blocks and files were left out. The MCP server keeps its sixteen tools.
- A reader lists a day's parts, reads them, and lists them again. A day that turned cold or lost a segment to retention in between makes the pass start over, so no log is read twice or missed.
- `e2e/cold.mjs`, run by `e2e/run.sh`, sends 60 logs for a day three days back and 3 for now through the Logtail route of the release binary, and records what `davy logs`, `davy logs --count` and four `search_logs` and `count_logs` calls answer over a fixed window. It restarts the server with `--hot-days 1`, polls with a deadline of 60 s until the day's index is gone and its first segment is there, and asserts the same rows and counts, a cold note on each answer that names the whole day and no budget or failed block, the stderr line of `davy logs`, and a search for the 3 newest logs that reads no cold file. The suite's last check, that no file is readable by other users, covers the cold files too.

### Retention, usage and doctor

- Retention per project applies to cold days: a project's file and counters go when the day outlives its retention, the whole day when no file is left, renamed into `.trash` first, under the retention lock, with the counts marked as for hot days. A hot day emptied while segments of the day remain marks only what its cut took, as the other projects' logs are still there. A day turning cold is left to the next pass.
- The disk walk splits logs into hot (`logs_hot`) and cold (`logs_cold`); `logs` is their sum. `davy usage` prints the cold size in the disk line. The JSON is the same from the CLI, MCP and the web UI. Only finished segments count as cold: a segment being written, `.N.tmp`, whose logs its hot day still holds, and a day directory with no segment count as other.
- The forecast keeps today and the hot closed days at the growth, and the other closed days at the growth times the cold ratio: `growth × (min(N, H) + 1) + growth × r × (N − min(N, H))` for N days kept and H hot. `r` is the server's own once it holds days of both tiers: the median disk per raw byte of its cold days over that of its hot closed days, each whole and uncut. Until then it is 0.2, the largest cold-to-hot ratio the benchmark measured, 0.159, with a margin. `basis.logs` gives `hot_days`, `cold_ratio` and `own_cold_ratio`. A what-if that lowers retention frees cold days too.
- `davy doctor` has a check `cold`: what hot and cold logs take, the cold days, blocks and files, every block's checksum, read without decompressing, and that each file is of the day and project it lies under. A block or file that fails warns, names at most 5, and says to restore it from a backup or delete it.

### Security

- Only Davy's data directory is read: only real directories and regular files with the canonical names, never a symlink, as in the hot root.
- Every length in a file is checked against the file and against caps before it is used: a block decompresses into at most the size its header claims and never more than 16 MiB, a block holds at most 262,144 rows, a footer at most 16 MiB, a dictionary at most 1 MiB. A crafted or cut file fails with an error in bounded memory.
- A block's rows must lie within the times its header gives and be of exactly the levels it gives, with info's bit for a block of no known level, or the block fails, so a count or a skip by header never disagrees with a read (`a_block_with_a_row_outside_its_header_is_refused`, `a_block_whose_rows_are_of_other_levels_than_its_header_gives_is_refused`).
- `fuzz/fuzz_targets/cold_file.rs` reads arbitrary bytes as a cold file: the footer, then every block checked, decompressed and matched against a query.
- `fuzz/fuzz_targets/cold_stub.rs` reads arbitrary bytes as a stub, as they are and with a valid checksum added so the fuzzer gets past it: a stub that decodes must encode back to the same bytes, and the remote file it opens, with no store behind it, reads every block to a clean error.

### Object storage

A small server keeps months to years of logs when its cold files live in a bucket and its disk keeps only what a search needs to find a block. `davy serve --cold-store s3://BUCKET/PREFIX` moves every cold file there once it is written; without the flag nothing changes. The store is any that speaks the S3 API and honours conditional PUTs, `If-Match` and `If-None-Match: *`, on which the marker that keeps two servers apart rests (see "Failures"): Cloudflare R2, AWS S3, Hetzner Object Storage, Backblaze B2, MinIO. AWS S3 and Cloudflare R2 honour them; older MinIO releases may not. Davy checks it and refuses to write to a store that does not.

#### Configuration

- `--cold-store s3://BUCKET/PREFIX`, `--cold-store-endpoint https://HOST[:PORT]` and `--cold-store-region NAME` (`auto` on R2, `fsn1` on Hetzner, `us-east-1` on MinIO), the last two required with the first: every store but AWS needs its endpoint, and the region is part of every signature. `--cold-store-style path|virtual`, path by default: R2, B2, Hetzner and MinIO serve `https://HOST/BUCKET/KEY`, and AWS still serves it for every bucket; `virtual` sends `https://BUCKET.HOST/KEY` for a store that wants it. A bucket name is 3 to 63 lowercase letters, digits, dots and hyphens; a prefix is up to 200 bytes of letters, digits, `.`, `_`, `-` and `/`, with no empty part, no `.` or `..` part and no slash at either end. `https` is required, except to a loopback address, for MinIO on the same host and for the tests.
- The key is one secret, `ACCESS_KEY_ID:SECRET`, read like the admin token: `DAVY_COLD_STORE_KEY`, or the file `DAVY_COLD_STORE_KEY_FILE` names, by default `DATA/cold-store-key`. Never a flag, which `ps` shows to every user of the host. No key id holds a colon, so the first one splits it. It is held in a type whose `Debug` prints `<redacted>`, sent only inside the signature, which is a hash of it, and never in a URL: requests are signed in headers, not as presigned links. An error names the operation, the status and the store's error code, never the URL, the key or a header. The doctor says where the key came from, never what it is.
- `logs/cold/remote.json` records the store: the bucket, the prefix, the endpoint, the region, the style and a store id of 16 random hex digits made when it is first written. No secret. A server that finds it and no `--cold-store` refuses to start, as its stubs would point nowhere; one whose flag names another bucket or prefix refuses too, saying which. The endpoint, region and style may change, for a store that moved its address, and the record follows. `davy logs`, `davy usage` and `davy doctor` read the record and the key from the same places, so they search, count and check what the server put there without a flag.

#### Lifecycle

Three steps follow the four of a day turning cold, for each file of a finished segment, oldest day first, one segment at a time, on a thread of its own as the conversion is:

5. The uploader sends the file with one PUT, signed with the SHA-256 of its body and carrying it again as `x-amz-checksum-sha256`, which a store that does not check the signed hash checks; either way the store refuses bytes that do not match. Then it checks that it still holds the marker, renewing it when its last renewal is over 2.5 min old, so the writer gets the file with at least 2.5 of the 5 min a renewal lasts (`an_upload_that_ends_past_half_the_lease_renews_it_before_the_hand_over`), and the object: a HEAD for its size and for the ETag the PUT got, so no other write of the key came after it (`an_object_written_over_after_its_upload_is_not_settled`), and a ranged GET of its last bytes (dictionary, footer and trailer), compared byte for byte with the file. A request of these the store failed with a `5xx` or a `409`, or did not answer, is tried again every 30 s (`a_check_the_store_fails_after_an_upload_is_tried_again`), with a warning at the first failure, 10 times at most and only while the last renewal is under 10 min old, as a renewal that works keeps the lease young; then the pass fails and the uploader backs off as after any failure, and its next try of that file checks the object it sent before rather than send the file again, as the `ETag` match finds any write after it; a check that found the object wrong sends it again (`a_check_that_keeps_failing_is_tried_ten_times_and_warns_once`). Any other failure, as a `403` of a key that may not read, fails the pass at once (`a_check_the_store_refuses_is_not_tried_again`), and so does an answer that came and was wrong, as other bytes than asked, a short body or an object that is gone, which carries no status either (`a_check_the_store_answers_wrongly_is_not_tried_again`). A failure is called a lost marker only when it is one (`a_check_that_keeps_failing_ends_once_the_lease_is_late_and_is_not_called_lost`). A server that stops cancels an upload in flight within half a second, the SHA-256 of its file too, which it reads 1 MiB at a time and stops between two reads (`a_cancelled_upload_stops_hashing_its_file`), so its thread ends within the 10 s the stop waits for it; as the cancelled PUT may still land, the thread keeps the marker (see a stop with a write in flight, below), and the file stays local and is sent after the restart (`a_server_that_stops_cancels_its_upload_and_keeps_the_marker`).
6. The writer, under the retention lock, checks that the file is still there, that the uploader renewed the marker within 5 min, as it carries the time of its last renewal with the file, and that its stub is the one the uploader made of what it sent, and writes that stub, `<project>.dlr`, beside it: written as `.<project>.dlr.tmp`, synced, renamed and the directory synced. A renewal 5 min old is due and may find the marker taken, so a file that waited that long, as across a suspend, is handed back and sent again after a renewal (`a_file_is_not_settled_once_the_marker_is_due_for_renewal`). The object's ETag was checked by the uploader, not here: a request under the lock would stall ingest, and a renewal within 5 min leaves 10 more before another server may take the marker and write.
7. The writer removes the `.dlc` and syncs the directory.

A step 6 or 7 that fails is warned of, and the file is handed back to the uploader, which sends it again on its next pass (`a_file_the_writer_could_not_settle_is_sent_again`).

- Exactly once, through a crash. A reader takes a project's `.dlc` when it is there and its `.dlr` otherwise, so before step 7 it reads the local file and after it the object, which holds the same bytes, checked in step 5. A crash after step 5 leaves no trace on disk: the next pass uploads the file again, and a PUT of the same key with the same bytes changes nothing. A crash after step 6 leaves both: recovery removes the `.dlc` once the stub decodes, its checksum holds and it is the stub of that `.dlc`, and removes a stub that does not or is another file's, so the file is uploaded again; a `.dlc` that does not read beside a whole stub goes, as the object was checked against it (`recovery_keeps_the_side_that_holds_the_file`). A path that names another file by step 6, as a conversion run again writes, keeps its file and is sent again (`a_file_is_swapped_for_its_stub_only_when_it_is_the_file_sent`). A `.dlr.tmp` is removed. `a_crash_after_any_upload_step_loses_and_doubles_nothing` stops a file after each of the three steps, starts a writer, and checks that the same logs, counts and pattern totals come back, with one object for each file and no file both local and remote once recovery ran.
- The stub records that a file is remote, and holds what a reader needs before it fetches a block: the object's size, the file's head, and its tail from the dictionary on, so the footer is on the local disk, durable and checked, and opening a remote file costs no request. It is `DAVYSTUB`, a version, the size, where the tail starts, the head, the tail and a checksum (64 bits of BLAKE3) of all that, with the tail capped at the footer's and the dictionary's caps. A stub decodes only when its fields agree: the tail starts after the head and ends at the object's size, and it holds the trailer and the whole footer the trailer names, as the trailer's footer length is read from its bytes 12 to 16 and the tail must be at least the trailer plus that length. A tail of the trailer alone, whose footer length points before the tail, is refused as a stub that was changed (`a_stub_that_was_changed_or_cut_is_refused`), so a reader never takes a footer from bytes it does not hold. Pattern counters stay local beside it; they are small and read by every report.
- The key is never stored: it follows from the path, `PREFIX/STORE_ID/YYYY-MM-DD/N/<project>.dlc`. So a stub cannot point a reader, or a delete, anywhere else.
- A file over 5 GiB, the largest one PUT takes, stays local with a warning. A day of one project would need about 40 GiB of raw logs to reach that. A file that cannot be read as a cold file stays local the same way. The uploader warns of each once and remembers it only while it is on the disk, so retention's cuts keep the list short (`a_file_that_cannot_be_sent_is_skipped_until_it_is_gone`).
- The local disk keeps the stubs and the pattern counters. A footer takes 45 bytes per block of about 1 MiB of rows, so a year of 1 GB of raw logs a day keeps about 16 MB of stubs, where its cold files take 18 to 44 GB.

#### Reads

- A remote file reads its blocks by ranged GET. Blocks are read newest first and a file's newer blocks come after its older ones, so a read fetches a window of up to 4 MiB that ends at the block it needs, and the blocks before it come from memory: a scan of a whole day costs one request per 4 MiB of compressed logs, not one per block. The window is per file and per pass, so a pass holds at most 4 MiB for each remote file it opened, and no cache outlives it.
- What comes back passes the checks a local file's bytes pass, and more. The answer must be `206` with a `Content-Range` of exactly the bytes asked for and the object's size from the stub, and a length to match; the body is read into the size asked for and no more. Every block is then checked against the footer, header and checksum, before it is decompressed under the same caps. A wrong, short or longer answer, or one of the wrong object, fails its block, which is left out and counted in `corrupt_blocks`, as a corrupt local block is.
- A `404` means the object is gone. When the stub is gone too, retention took the file during the pass, which starts over as it does for a local file; when the stub is still there, the file is left out and counted in `corrupt_files`.
- A pass that listed a `.dlc` the writer then swapped for its stub finds the file gone when it opens it, and opens the stub beside it instead; when neither is there, retention took the file and the pass starts over (`a_file_swapped_for_its_stub_after_the_listing_opens_the_stub`).
- The 5 s budget and `unscanned_to` hold as for local files. Each request may take what is left of the budget and at most 10 s; one that takes the 10 s, a refused connection, a `403` or a `5xx` stops the pass as the budget does, with `unscanned_to` at the block it was reading and `store_failed: true` in the note, so the caller knows the store, not the clock, stopped it. A request the budget cuts short stops the pass as the budget, with no `store_failed`. A `5xx` or a connection error is tried once more when at least 250 ms of the budget is left. A search over hot days never touches the store.

#### Failures

- Ingest, hot search and the conversion never wait for the store: only the uploader, on its own thread, and a search that reaches a remote file send requests. With the store down or the key revoked, cold files stay on the local disk, readable as before, and each failed pass is a warning on stderr and in Davy's own project. The uploader tries again after a minute, then twice as long each time up to an hour, and from the first minute after a success.
- A full disk. A cold file stays on the disk until its object is checked, so with the store down the disk fills as fast as it would without a store, never faster, and retention frees it on the same schedule. The doctor says how many cold files wait for their upload and since when, and the disk forecast counts them.
- Two servers on one prefix. The prefix holds one marker, `PREFIX/davy-store.json`: the format, the store id, the holder, a random id the uploader makes the first time it starts on a data directory and keeps in `logs/cold/.holder`, the run, a random id each process makes as it starts and keeps in memory only, a random nonce new on every write, so every write changes the marker's ETag, and whether its writer let it go. The uploader creates the marker before its first upload or delete with `If-None-Match: *`, so it never overwrites one. A marker with another store id means the prefix belongs to another Davy: nothing is written or deleted there, with a warning and a failing doctor check, and reads go on. A marker with this store id and another holder or run is another server of the same store: restored onto another machine, copied file by file with its `.holder` (rsync, `cp -a`, a volume or VM snapshot, a copied Docker volume), or this data directory's own server before a restart. The holder cannot tell a file-level copy from the server it came from, as both read the same `.holder`; the run can, as each process makes its own. A clone of the running process, as a VM snapshot taken with its memory or a live migration that leaves the source running, shares the run too; the writes tell the clones apart: a marker counts as this process's own only when it holds the id of a write this process sent and has not yet seen hold, and each clone sends writes of its own (`a_clone_of_the_running_process_never_takes_the_marker_back`). So a write of the marker that landed while its answer was lost is this process's own on the next try, which writes over it at once rather than wait 15 min as for another server's (`a_take_whose_answer_was_lost_is_written_over_at_once`). A marker its writer let go is taken at once. Otherwise this server waits until it has not been renewed for 15 min, by the store's own clock (the `Date` of the answer against the marker's `Last-Modified`), then takes it with `If-Match` on the ETag it read, so of two servers taking it at once only one wins. Meanwhile its uploader tries again 5 s past that time, not after its back-off, which could add up to an hour, and so does a pass a nudge starts early (`a_server_another_holds_the_marker_of_waits_until_it_may_take_it_over`). A marker its holder renewed since the last try is a live server's, which keeps it: then the uploader backs off as after a failure, a minute, then twice as long each time up to an hour, never less than until that marker may be taken over, so a standby server warns of it at 15, 30 and 60 min, then hourly, not every 15 min for good (`a_server_whose_holder_keeps_renewing_backs_off_up_to_an_hour`). The holder renews the marker on every uploader pass, with work or without, and every 30 s of a long upload, when it last did more than 5 min ago, again with `If-Match` on the ETag of its own last write. It measures that time by the monotonic clock and the wall clock both and takes the longer: the store's clock counts the time a suspended machine slept, and the monotonic clock may not, so a wall clock that jumped ahead makes a renewal due, and one that went back changes nothing (`a_wall_clock_that_jumped_ahead_makes_the_lease_due_then_possibly_lost`). After each write the holder reads the marker back and holds the lease only if it is that write, by its nonce, and keeps the ETag the read gives, the write's when the read gives none (`a_marker_written_without_an_etag_is_renewed_with_the_etag_of_its_read`). When neither gave one, it does not hold, with an error that the store must send ETags: a renewal would have no `If-Match` to send, an empty one matches nothing and S3 refuses it as malformed, and a write without one could go over another server's marker (`a_store_that_never_sends_etags_is_refused_before_holding`). A store that took the write and lost it, or let another server's in after it, shows the other marker, so the holder stops (`a_holder_whose_renewal_the_store_lost_finds_out_by_reading_it_back`). A renewal the store refuses, `412` or a `404` of a marker that is gone, means another server wrote it since, or that the store took an earlier write of this one whose answer never came: the server reads it and fails with lost, and a marker that is gone is not written again on that renewal (`a_marker_gone_at_a_renewal_is_lost_and_not_written_again`), and the warning of its pass says who wrote it and how long ago. It never takes the marker back on that renewal, whatever holder the marker names: two servers of a copied data directory, one holder id between them, would otherwise take it from each other every 5 min, and both would upload and delete (`two_servers_of_a_copied_data_directory_never_both_hold`, `a_copy_of_the_data_directory_that_lost_the_marker_uploads_nothing`). Its next pass takes the marker on the terms of any other server. When the read after a refused renewal fails, the lease stays due until a renewal holds, so a renewal that is young by the clock writes nothing on a marker the store refused (`a_refused_renewal_whose_read_failed_stays_due`). One such refusal leaves an upload in flight going, as the store may hold a write of this server's whose answer never came; a second in a row cancels it, as another server most likely holds the marker (`a_renewal_refused_twice_without_a_read_cancels_the_upload`). Only a marker that holds the id of such a write, a renewal the store took whose answer or read back failed, is written over (`a_renewal_whose_read_back_failed_is_written_over_on_the_next`). A lost marker stops the server writing, and an upload in flight is cancelled and not settled, so its file stays local and no stub is written (`a_marker_taken_during_an_upload_cancels_it_and_leaves_the_file`). A renewal the store fails, by an error or a timeout, says nothing of the marker: it is tried again every 30 s while the upload runs, and the upload goes on until the last renewal is 10 min old, 5 min short of the 15 min after which another server may take the marker over; then it is cancelled too (`a_renewal_that_fails_during_an_upload_is_tried_again_until_it_is_late`). A cancelled PUT may still have reached the store: its object stays under the file's key, and the next upload of that file writes over it. A holder that lives renews well within the 15 min, so a live server is never taken over; one stalled past 15 min loses the marker and learns it at its next renewal, before it writes again. A server that stops lets the marker go, unless a write the store did not answer failed in the last 2 min (below): once its uploader thread is done, it writes the marker once more, with `If-Match` on its last write, marked released, so the next start, its own or another server's, takes it at once (`a_stopped_uploader_lets_the_marker_go_and_a_restart_takes_it_at_once`); a marker another server took over meanwhile refuses that write and stays as it is (`a_release_after_a_takeover_writes_nothing`). One that crashed, was killed, or could not reach the store as it stopped let nothing go, so the next start, its own included, waits until 15 min after the last renewal, with its cold files local and searched meanwhile (`a_clean_stop_is_taken_over_at_once_and_a_crash_after_15_minutes`): a restart cannot tell a crash of its own from a copy that still runs. The holder's dot name keeps it out of backups, so a restored server takes over from the old machine once that one stops: at once when it stopped cleanly, 15 min after its last renewal otherwise.
- A machine suspended with a request in flight whose connection survives the sleep. On resume the request reaches the store before the uploader looks at the lease again, so for a window of seconds a PUT or a DELETE can land after another server took the marker over; the next renewal finds the marker taken and the server writes nothing more, and the writer settles no file of that upload, as the wall clock that jumped ahead makes the hold stale (`a_file_is_not_settled_once_the_marker_is_due_for_renewal`). No condition can guard a request already sent, so such a write is the one two servers can still share; the window is the seconds between the resume and the next look at the lease.
- A stop with a write in flight. A PUT the stop cancelled or a failing renewal cancelled, a PUT or a DELETE that timed out or lost its connection, or one the store answered with a `5xx`, which a store may send after it wrote, may still reach the store or be done there after the server stopped. Had the server let the marker go, the next start, its own or another server's, would take it at once and could delete or upload under that write. So a server where such a write failed in the last 2 min keeps the marker as it stops, with a note in Davy's own project, and the next start waits until 15 min after its last renewal, as after a crash (`a_server_that_stops_cancels_its_upload_and_keeps_the_marker`, `an_upload_a_failing_renewal_cancelled_keeps_the_marker`). The uploader does not tell a request that never left from one cut off on its way, so both keep the marker: the wait costs time, never a log. The 2 min count from when the write failed, whatever passes ran since: a nudge from retention or the conversion starts the next pass at once, so the last pass alone could clear a write cut off a moment before (`a_write_the_store_failed_keeps_the_marker_for_two_minutes_whatever_pass_followed`). A write cut off longer ago has had time to land, short of the suspend above.
- A store that ignores conditional PUTs. The marker holds only if the store refuses a PUT whose `If-Match` or `If-None-Match: *` fails: one that writes it anyway answers `200` to a renewal of a marker another server took, and both servers then write the same keys, the later PUT over the other's logs, and retention on either deletes objects the other has stubs for. So once per process, before its first write to the marker, the uploader writes a probe under `PREFIX/STORE_ID/doctor/`, PUTs it with `If-None-Match: *` and with an `If-Match` of another ETag, checks that both were refused and the probe kept its bytes, and that the store sent an ETag for the probe's write and for its read back, and deletes it. A store that wrote either, answered `400` or `501` to the header, or sent no ETag, is refused until the server restarts: no upload, no delete and no marker write, with a warning on each pass that names the store, and reads go on. A store that failed the check otherwise, as when it is down, is checked again on the next pass (`a_store_that_ignores_conditions_is_refused_by_name`, `a_store_that_ignores_conditions_gets_nothing_written`, `a_store_that_sends_no_etags_is_refused_by_name`, `a_store_that_sends_no_etag_for_one_write_is_refused`). `davy doctor` runs the same check and fails on such a store by name (`a_store_that_sends_no_etags_fails_by_name`). There is no flag to skip the check: with two servers on the prefix, as after a restore onto another host, such a store loses logs, and one server alone has nothing to gain from it but the risk.

#### Retention

- A cut file of a server with a store leaves a tombstone, `logs/cold/deletes/YYYY-MM-DD.N.<project>`, written and synced under the retention lock before the `.dlc` and the `.dlr` go, both when a crash left both (`a_cut_takes_both_of_a_file_a_crash_left_local_and_remote`). The uploader, woken when the cut ends, deletes the object the tombstone names, then the tombstone. A delete the store refuses keeps its tombstone, is warned of once and is tried again on each pass, and holds back no other delete and no upload (`a_delete_the_store_refuses_holds_back_no_upload`). A crash between leaves the tombstone, and a DELETE of an object that is gone succeeds, so the delete is done again and once. A tombstone whose file is back on disk was written by a cut a crash stopped, and is dropped: the next pass cuts again if it still should. The uploader looks for the file and drops the tombstone under the retention lock, and retention writes a tombstone and removes the file under it, so a file cut between the look and the drop keeps its tombstone and its object goes on the next pass (`a_file_cut_while_its_tombstone_is_checked_keeps_the_tombstone`).
- A tombstone is written for a file that was never uploaded too, as its upload may have finished before the cut and its stub not been written. Retention runs on the writer thread and the uploader on its own, but uploads and deletes run in one queue on one thread, so a delete never runs before an upload of the same key it follows.
- Davy deletes nothing it did not write. It writes only the marker, objects under `PREFIX/STORE_ID/` and the doctor's probes, and deletes only keys of exactly the segment shape that follow from a tombstone's name, checked again before the request, and its own probes; it never lists a prefix to delete what it finds.

#### Usage, doctor, backup and restore

- The disk walk counts what is on the disk: `logs_cold` holds the local cold files, the stubs and the pattern counters, and the forecast reads it as before. So with a store the forecast is of the local disk: a cold day costs the size of its stubs, and once its days have moved the server's own cold ratio is measured on the stubs, which is what the disk will hold. What the store holds is not in `davy usage` yet, see "Left for 9b".
- `davy doctor` checks the stubs as it checks local files: the checksum, the footer and the day and project. A check `cold store` reads the record and the key, writes, reads, lists and deletes a probe under `PREFIX/STORE_ID/doctor/`, listing by the probe's own key so the probes a crash left there cannot fill every page before it, and deleting it whatever step failed (`probes_a_crash_left_hide_no_probe_and_a_failed_one_is_deleted`), checks conditional PUTs as the uploader does, reads the marker and says who holds it and how long ago it was renewed, and counts the cold files waiting for upload and the tombstones waiting for a delete. It fails when the key cannot do one of the four, the store ignores conditional PUTs, or the prefix is another Davy's, and warns when a file waited more than a day or a server of another data directory renewed the marker less than 15 min ago. A marker of this data directory's holder id is said to be of a server of this data directory or of a copy of it, with the time of its renewal, and is no warning: doctor cannot tell whether this data directory's own server runs, and a copy made file by file names the same holder (`another_holder_and_a_late_upload_warn`). When the store answers `RequestTimeTooSkewed` or `SignatureDoesNotMatch`, its fix says to check the machine's clock first: a store refuses a request signed more than 15 min off its own clock.
- A backup holds the record, the stubs, the tombstones and the key file, as it holds the admin token, but no object: the bucket is the backup of the cold files, and copying it into every backup would make a backup as big as the store. Restored onto a new machine with the same flags, the server reads the stubs, searches the same objects and takes the marker over once the old machine stops. A restore from an older backup holds stubs for objects retention deleted since; their files are counted as corrupt until retention, which the restore brought back too, cuts them.

#### Cost

Measured below for latency. At 1 GB of raw logs a day kept a year the store holds 18 to 44 GB (cold ratio 0.05 to 0.12). Each day turning cold costs one PUT, one HEAD and one GET per project, a year later one DELETE per project, and the marker is renewed with one PUT every 5 min and read back with one GET, about 8,600 of each a month, so 10 projects take about 18,000 requests a month. A search costs one GET per 4 MiB window it reads: none when hot days fill it, one or two for a recent cold hour, about 25 for a full day. List prices when written, without VAT: on R2 the 44 GB cost about $0.51 a month after the free 10 GB, every request above stays in the free million writes and ten million reads, and nothing is charged for traffic. On Hetzner Object Storage the base price of about €5 a month covers 1 TB stored and 1 TB of traffic, and requests are free. The same 44 GB on a Hetzner volume cost about €2.20 a month and live on one machine.

#### Measured

Measured on 2026-11-29 with `bench/cold-remote.sh` on an Apple M2 Max (12 cores, 32 GB, macOS 26.5) that other builds kept at a load average of 12 to 17 throughout, so the times are slower and noisier than an idle machine would give; the GETs are exact. 4,000,000 pino-shaped logs over 14 days in 4 projects, 285,714 a day; with `--hot-days 1`, 13 days cold in 52 files of 115.2 MB. With the store they moved in 3 s, to 52 objects and the marker, and the disk kept 52 stubs of 38.9 KB, 0.034 % of the files. The store is the fake of `examples/fake_s3.rs` on the loopback address, with 0, 30 or 100 ms before each answer; a real store adds its bandwidth, which the loopback does not. Each case ran once, then 10 times. The median of the 10, in ms, and the ranged GETs a search sent:

| Over MCP | Local | Store, 0 ms | 30 ms | 100 ms | GETs |
|---|---|---|---|---|---|
| `search_logs`, one cold day, warn, newest 100 | 20 | 26 | 157 | 495 | 4 |
| `search_logs`, one cold hour, newest 100 | 19 | 29 | 164 | 439 | 4 |
| `search_logs`, one cold day, text `timeout`, newest 100 | 111 | 105 | 250 | 800 | 4 |
| `count_logs`, one cold day, count and histogram | 436 | 348 | 930 | 2,590 | 8 |
| `search_logs`, all 13 cold days, a text no log holds | 2,376 | 3,991 | 4,808, cut | 5,033, cut | 51, 45, 21 |

- A search fetches one window per file it reads, and a day's file here is 2.2 MB, under one window: a search of one day's newest logs sends 4 GETs, one per project, and a count of a day sends 8, as `since 6d until 5d` spans two dates. The files are read one after another, so a search waits about one round trip per file: 0.4 s at 100 ms. The count's time beyond its GETs varied with the load.
- With the store on the same host, a remote search takes about what a local one takes: the GETs cost little next to decompressing and matching the blocks.
- A search of every cold day for a text no log holds reads all 52 files. Local, it took 2.4 s; from the store at 30 and 100 ms it reached the 5 s budget after 45 and 21 files and returned what it found, with `unscanned_to` and no `store_failed`. Fetching the windows of several files at once, left for 9b, would bring such a search back under the budget.
- At 1 GB of raw logs a day a day's file of a project is tens of MB, so a full day costs a GET per 4 MiB of it, about 25 a day as the cost above counts, and a search of its newest logs still costs one per file.

#### The client

- reqwest is already a dependency, with rustls, so the store adds no TLS stack and no HTTP client. Requests run on a runtime of two threads that the store owns, so a caller on any thread, inside the server's runtime or not, waits on a channel with its deadline and never blocks a runtime it is in. No redirect is followed.
- SigV4 is about 150 lines over `hmac` and `sha2`, both already dependencies, tested against the published test vectors of the AWS signature suite and the S3 examples, so no new crate is needed. An SDK would bring hundreds of crates to sign five requests, and the small signers take their own HTTP types and still leave the client, the retries and the checks to write.
- A conditional PUT that AWS answers with `409 ConditionalRequestConflict`, because another write of the key raced it, is tried again up to three times within its deadline, after 100, 200 and 400 ms, so a retry does not race the same write again; a wait that would reach the deadline is not waited, and the PUT fails (`the_retries_after_a_409_wait_longer_each_time_within_the_deadline`). The answer says nothing of the condition, so it is never taken for one that failed: a store that keeps answering it fails the PUT as unavailable, and the caller tries again later (`a_conditional_put_that_raced_another_write_is_tried_again`). A `404` refuses a PUT with `If-Match`, as S3 answers one of an object that is gone, but fails one with `If-None-Match: *`, which no object can refuse: it means a bucket that is gone, and a take of the marker fails with the store's error rather than as a marker another server holds. A `404 NoSuchBucket` fails either, so a renewal in a bucket that is gone fails as the store's error too, not as a lost marker, and is tried again (`a_404_refuses_an_if_match_but_fails_an_if_none_match`, `a_bucket_that_is_gone_fails_a_take_without_calling_the_marker_lost`, `a_bucket_that_is_gone_fails_a_renewal_without_calling_the_marker_lost`).
- The PUT of a file takes a cancel token besides its deadline. The uploader cancels it from its own thread once the marker is lost, and the client stops waiting at once and drops the request, which closes its connection (`a_cancelled_upload_waits_no_longer`).
- Only the doctor lists, its own probe directory. A listing asks for 1,000 keys a page with `max-keys`, keeps at most 1,000 of any answer, and follows the continuation token for at most 10 pages, so a store that always says there is more cannot hold a caller or fill its memory (`a_listing_reads_pages_of_a_thousand_up_to_its_cap`).
- An object store in memory, `src/cold_store/fake.rs`, serves the tests and `examples/fake_s3.rs` serves e2e, built only by the tests or with the feature `fake-store`, so a release binary leaves it out: PUT, ranged GET, HEAD, DELETE and ListObjectsV2, with the signature checked, the bucket in the path or, for `BUCKET.localhost`, in the host, so a virtual-hosted request is signed and checked end to end (`a_virtual_hosted_request_is_signed_as_the_store_checks_it`), and latency, errors, refused reads and deletes, wrong bytes, short reads, conflicts, conditions ignored or refused, uploads that hang until released and HEADs that answer another ETag injected on demand. No test needs Docker or a cloud account.

### Left for 9b

- Compaction of a day's segments into one, for days with many late logs.
- Cold files in object storage, the rest of the design above:
  - `logs_cold_remote` in `davy usage`, the sum of the stubs' object sizes, and a forecast line for the store. The walk would read every stub's header for it; it is accounting, not the move, so it waits.
  - A block cache that outlives a pass, and fetching the windows of several files at once: today each pass fetches its windows again, one file after another.
  - A sweep of objects under `PREFIX/STORE_ID/` that no stub or tombstone names, such as a doctor probe a crash stopped, or the objects of a data directory lost without a backup, whose new store id names another directory. Today they stay in the bucket until a person deletes them.
  - Keeping the newest cold days on the disk while older ones move, and multipart upload for a file over 5 GiB, which stays local today.
  - Fuzzing the ListObjectsV2 answer and the marker, which only the doctor and the uploader parse, with their own caps; the stub, which every remote read trusts, has its fuzz target.
- Paging past the budget in the web UI: a time cursor at `unscanned_to` can repeat or skip logs where blocks overlap in time, so the page only says where it stopped.

## Agent tokens

An agent that reads errors and logs needs none of the rights of one that changes retention, and an agent's prompt can carry text someone else wrote. So each agent gets a token of its own with a level, the autonomy dial: what it may do without asking a person. The admin token keeps working as before.

### Tokens

- `davy token add NAME --level read|triage|full --data DATA` adds a token and prints, once, `{"token": ..., "secret": "davy_agent_..."}`. The secret is `davy_agent_` and 43 characters of base64url, 256 random bits; the prefix lets a person and a secret scanner tell it from the admin token. Only its blake3 hash is stored, so a copy of the database holds no secret.
- A name is 1 to 64 of `a-z`, `0-9`, `.`, `_` and `-`, starting with a letter or a digit, so it reads the same in a shell, a log line and the web UI. A taken name is refused, also one revoked less than 180 days ago, so the ledger never names two tokens alike. At most 50 tokens are live at once.
- `davy token list [--json] --data DATA` lists every token, live ones first, each group newest first: name, level, whether destructive changes are unlocked, the last call and the revocation. Never a secret or a hash. It opens the store read-only.
- `davy token level NAME LEVEL`, `davy token unlock NAME`, `davy token lock NAME` and `davy token revoke NAME`, each with `--data DATA`, change a token and print it as JSON. They open the store without creating or upgrading it, as `davy drop live` does. A name no live token has is refused with `no token named "NAME", or it was revoked`.
- A revoked token's next call answers `401`. Its row stays 180 days after the revocation, so the ledger names it, then the sweep deletes it.
- `used_at` is written at most once a minute per token, through the writer, and skipped when its queue is full, so a busy agent costs one write a minute, not one per call.
- An agent token goes where the admin token went: `DAVY_TOKEN` in the environment the agent's MCP client starts from, which the config `davy mcp-config` prints reads, or the bearer token of its MCP config. Never in the environment of `davy serve`: the server refuses a `DAVY_TOKEN`, `DAVY_TOKEN_FILE` or `DATA/token` that starts with `davy_agent_` and says where the token goes, so an agent's secret given to the wrong process stops the start instead of becoming the admin token. `davy mcp-config` itself is unchanged: `--show-token` prints the admin token, and a person who gives an agent its own token sets `DAVY_TOKEN` to it.
- Migration 26 adds `agent_tokens(id, name, hash, level, unlocked_at, unlocked_by, created_at, used_at, revoked_at)`, with checks that `level` is `read`, `triage` or `full` and that only a `full` token is unlocked. The read-only `sql` tool reads `agent_tokens.hash` as NULL, like the other credential columns.

### Levels

Each level holds every right of the ones below it.

- `read`: every tool that only reads.
- `triage`: also the changes a person undoes in a click: resolve an issue, send feedback, stage or remove a shadow drop rule, which drops nothing.
- `full`: also configuration that loses nothing: keep data longer.

A destructive change deletes data or stops keeping it: a shorter retention, a return to a lower server default, and a live drop rule. No level makes one. A person unlocks destructive changes for one token of level `full`, on the Tokens page of the web UI or with `davy token unlock`, and the web UI shows the token as unlocked, by whom and since when. Lowering a token below `full` or revoking it locks it again. Only a person can unlock: no MCP tool changes a token.

The admin token holds `full` and is never unlocked. It sits in every agent config made before agent tokens, so it keeps what it could do before and nothing more: a destructive change stays with a person at the CLI or in the web UI, or with an agent token a person unlocked.

### Classification

`access::need` in src/access.rs is the one table of what each tool needs, and mirrors this one. A test lists the router's tools and fails when a tool has no row.

| Tool | Needs | Why |
| --- | --- | --- |
| `schema` | read | reads |
| `sql` | read | one read-only statement |
| `search_logs` | read | reads; the search is recorded for the savings view |
| `count_logs` | read | reads; recorded like `search_logs` |
| `log_patterns` | read | reads |
| `connect_project` | read | reads an existing project; new projects need the CLI |
| `project_status` | read | reads |
| `usage` | read | reads |
| `drop_rules` | read | reads |
| `release_health` | read | reads |
| `issue_context` | read | reads |
| `ledger` | read | reads what was changed, no secret and no payload; see [Ledger](#ledger) |
| `get_trace` | read | reads; see [Traces](#mcp-tools) |
| `search_spans` | read | reads |
| `span_stats` | read | reads |
| `mark_fixed` | triage | a person reopens the issue in a click, and a regression reopens it |
| `submit_feedback` | triage | stores a note about Davy itself |
| `drop_rule_shadow` | triage | counts, drops nothing, expires in 14 days |
| `drop_rule_remove` | triage | removes the agent's own shadow rule |
| `set_retention` | full, or full unlocked when it would delete | longer loses nothing; shorter deletes for good |
| `drop_rule_live` | full unlocked | a live rule drops lines before they are stored |
| `status_pages` | read | reads the status pages, with the drafts the public never sees |
| `status_draft` | triage | a draft is never public, and a person discards it in a click |
| `status_discard` | triage | discards a draft by a token; nothing published is touched |
| `status_publish` | full unlocked for publishing | published text reaches feeds and caches and cannot be taken back; see [Status pages](#mcp-tools-1) |

`set_retention` needs `full` with destructive changes unlocked when the change would delete data or lose a floor a person set: a setting below the days in effect, or `"default"` where the project keeps its own days. The server asks the stored settings before the call. Arguments the tool would refuse anyway keep the plain need, so the tool says what is wrong with them. The writer checks the same again when it applies the change, so two calls at once cannot slip past, and a cut that does not carry the unlock is refused there too.

### Enforcement

- `/mcp` admits a request whose bearer token is the admin token or a live agent token, and answers `401` with `WWW-Authenticate: Bearer` and the same text otherwise, so the answer never says which of the two a wrong token missed. An agent token is found by its hash in one indexed read on a blocking thread, so a slow disk holds up no other request, then the caller, its name and grant, rides in the request.
- `tools/list` lists only the tools the caller's grant reaches, with `cacheScope: private` where the protocol has cache hints, as the list depends on the token.
- A call above the grant is a tool error, not a protocol error, so the agent reads it: `TOOL needs level NEED, and the token "NAME" holds HELD. A person changes a token's level, and unlocks destructive changes, on the Tokens page of the web UI or with davy token.` A refused `set_retention` starts with why the change would delete, as before. For the admin token the last sentence says that it never makes a destructive change, and who does.
- A tool the table has no row for is `tool not found`, whether or not the router has it.
- A call that the grant reaches and that is destructive gets the proof `access::Unlocked`, which only `Caller::unlocked` makes, for an agent token a person unlocked, and which names that token. `set_retention` passes it to the writer as `By::Unlocked`, and `drop_rule_live` cannot be called without it: its writer job carries it. So no path makes a destructive change without passing the one check.
- The proof is read at the start of the call, and the writer may run the change later, behind other jobs. So the writer reads the token's unlock again, in the transaction that makes the change, for every call admitted as destructive, whatever the change would do by then, and refuses the change when a person locked or revoked the token meanwhile: `the token was locked or revoked while the call waited for the writer, so the change was not made`, and who unlocks it again. It also refuses a destructive change once the token made 2,000 since its unlock, see [Ledger](#ledger).
- A call of `status_publish` by a token a person unlocked for publishing gets the proof `access::Publisher`, which only `Caller::publisher` makes, and its writer job carries it. The writer reads the publish unlock again in the transaction that publishes, and refuses the publish when a person locked or revoked the token meanwhile. The admin token never gets the proof, and a token's publish without it is refused. Its refusal names `davy token unlock --publish`.
- `set_retention` with the proof refuses to shorten the retention of Davy's own project, as `drop_rule_live` refuses a rule on it: `davy doctor` and `project_status` read its warnings and errors. A person still can, with `davy project retention`.
- `drop_rule_live` takes `project` and `rule_id` and makes a shadow rule of the project live, as `davy drop live --yes` does: the rule becomes a person's and never expires, as the person who unlocked the token answers for it. It refuses a rule on Davy's own project and a level rule at warn or above, as `drop_rule_shadow` does, so an unlocked agent cannot hide Davy's own warnings, and a rule that is live already, unknown or expired.

### Not in this feature

- Tokens limited to some projects. A token reaches every project, as the admin token does; see "Tenant scope in agent tools".
- Expiry dates. A person revokes a token.
- Rights beyond the MCP tools: an agent token opens no other route, such as the scrub settings or source map upload.

## Ledger

An agent with a token makes changes nobody watched it make. The ledger is the record a person reads afterwards: what changed through Davy, who asked, from which MCP client, and how it ended. It is also the record an agent reads before it acts again, so it does not undo a person's choice.

### A row

Each row has `id`, `at`, `actor_kind` and `actor`, `client`, `action`, `project`, `issue`, `target`, `outcome`, `summary` and `repeats`.

- `actor_kind` is `admin`, `token`, `person` or `cli`. `actor` is the token's name, the person's e-mail, `admin token` or `davy CLI`. A space is in no token name and no e-mail, so the last two never name someone else.
- `client` is the name the MCP client sends with the call, from `io.modelcontextprotocol/clientInfo` in the request's `_meta` and otherwise its `User-Agent`, such as `claude-code` or `node` (see [Feedback from agents](#feedback-from-agents)), null for a person and the CLI. Nothing verifies it, as any client can give any name: the token says who acted, the client only what it called itself.
- `action` is the MCP tool, or the same change made another way: `issue_status`, `set_retention`, `drop_rule_live`, `drop_rule_add`, `drop_rule_remove`, `token_add`, `token_level`, `token_unlock`, `token_lock`, `token_revoke` and `project_remove`, which only the CLI makes.
- `project` is the project's slug, found from the issue when the change names one. `issue` is the issue's ID when the change named one issue. `target` says what the change was about: `issue 7`, `12 issues`, `rule 3`, `pattern 1a2b3c4d`, `token ci`.
- `outcome` is `done`, `error` (the tool or the writer refused it, or it failed) or `denied` (the token's level does not reach it).
- `summary` says the change in a few words, from the arguments as sent, so a call the tool refused for its arguments is described all the same: `resolved, fixed in release 2.0.0`, `ignored: issues 4, 9, 12`, `logs 90 days, errors the default`, `added a shadow rule for level debug and below, service web`, `unlocked destructive changes`. A refused or failed change adds a note after `;`: a person's or the CLI's the reason, an agent's a fixed word (see [What a row never holds](#what-a-row-never-holds)), and a denied one what the call needs and what the token holds: `needs triage, holds read`.
- `repeats` counts the same row again, by the same actor, with the same client, action, project, issue, target, outcome and summary, each less than a minute after the last, and only while that row is the newest of the whole table. An agent that retries a refused call in a loop leaves one row with a count, and `at` is the time of the last. A change by anyone else in between starts a new row, so a count never hides what came between the first try and the last.

### What leaves a row

- **Over MCP**, every call of a tool that needs more than `read`, as it ended, and every call the token's level refused. A call of a read tool leaves none: an agent reads far more than it changes, and the token's `used_at` says when it last called. A request without a valid token is a `401` and a tool the table has no row for is `tool not found`; neither leaves a row, as neither has an actor or an action to name.
- **In the web UI**, a person's change of issue status (resolve, resolve in a release, ignore, reopen, one issue or many) and of retention, on the Tokens page a change of level, an unlock or lock of destructive changes or of publishing and a revocation, and on the Status page a publish or a discard of a draft. The row says whether the change was done or refused, and why.
- **With `davy`**, `davy resolve`, `davy project retention` with a setting, `davy project remove` once per project, `davy drop live`, `davy drop add` of a live rule, `davy drop remove`, and `davy token add`, `level`, `unlock`, `lock` and `revoke`. `davy drop shadow`, `davy drop add --shadow` and `davy drop list` leave none: they stage or count and drop nothing. A remove does leave one: a removed live rule stops dropping, and a removed shadow rule is a person undoing what an agent staged. Its row names the project and the rule, and says whether it was live and what it matched, read in the transaction before the rule goes, as the rule is gone afterwards. A live add's row names the rule it added; adding a live rule the project has already changes nothing and leaves no row.
- Logins, password changes, ingest, check-ins and alert deliveries leave none. They are not changes an agent makes, and each has its own record.

### What a row never holds

A summary is built from a few named arguments of each change, never from the arguments as a whole, so a field nobody listed never reaches the ledger. It never holds a token's secret, an event or log payload, or the text of `submit_feedback`. Texts an agent or a person sent are cut: a release, a service or a setting to 40 characters, a log message a rule matches to 60, a pattern to 20, an actor, client, project or target to 100, and the summary with its reason to 200. Control characters and marks that reorder text become spaces. An agent's refused or failed call keeps a fixed note, never the error's text: `tool error` when the tool refused it, `refused` when the writer did, `invalid arguments` when the arguments do not parse, and `protocol error CODE` otherwise. An error text can quote what the agent sent, a file path or a log line, and the agent got the text in its answer already. A person's or the CLI's refused change keeps the reason, cut with the summary: Davy wrote that text, from arguments a signed-in person or the host's operator gave.

### How a row is written

- A change from the web UI or the CLI and its row are written in one transaction, so a row never names a change that did not happen, and a change never lacks its row. The web UI sends both to the writer as one job, `Recorded`, whose row takes the change's outcome. The CLI writes both on its own connection, in one `BEGIN IMMEDIATE` transaction, so it waits for a server that writes.
- An agent's change that deletes data, an unlocked `drop_rule_live` or a `set_retention` that shortens, goes to the writer as one `Recorded` job too. The writer reads the token's unlock again in that transaction for every such call, whatever the change would do by then, so a lock or revocation that came first refuses it, and the row says so. The row is marked `destructive` only when the change was made and deleted data as the store stood when the writer applied it: a second cut to the same days that waited behind the first is done but deletes nothing more, and a refused change deleted nothing. A crash never leaves such a change without its row. A job the writer's queue refused at once, `the writer is busy, try again`, never reached the writer, so the call leaves its refused row as any other call does, as a second job that waits for room. A database failure in the writer's transaction rolls back the change and its row together, so the agent gets the error and the store holds neither; that is the one way such a call leaves no row, as the writer could store none.
- Any other change over MCP goes through the writer inside the tool, so its row is a second job, queued when the tool returns. The answer waits until the row is stored, so an agent that reads the ledger next sees it, and a full queue makes the call wait for room, so a busy agent slows down rather than rows piling up in memory. A crash between the change and its row loses the row; the change is in the store.
- Migration 27 adds `ledger(id, at, actor_kind, actor, client, action, project, issue, target, outcome, summary, repeats, destructive)`, with checks on `actor_kind`, `outcome` and `destructive`, and an index on `(actor, id)` for the filter.
- Migration 28 keeps the upkeep below cheap at any size. It adds the column `seq`, which numbers each agent actor's rows of one capped kind 1, 2, 3 and on in the order they came, and is null on every other row, and numbers the rows already there. It adds `ledger_at` on `at`, `ledger_done` and `ledger_refused` on `(actor, seq)` holding only an agent actor's done changes that deleted nothing and its refused, failed and denied calls, and `ledger_destructive` on `(actor, at)` holding only the changes that deleted data. A query uses a partial index only when its `WHERE` repeats the index's terms, so the queries repeat them word for word, and a test checks each query plan. Numbering the full ledger below, 382,500 rows, took 1.2 s once, measured with Python's `sqlite3` module (SQLite 3.54.1) on a copy of it.

### Retention

Rows are kept 180 days. Each agent actor, the admin token and each token name, is also capped by kind of row: its newest 5,000 done changes that deleted nothing, and its newest 500 refused, failed or denied calls. A new row of one kind pushes out the oldest row of the same kind and actor, and nothing else, so:

- an agent in a loop of refused calls keeps 500 rows and never pushes out its own changes, nor anyone else's rows;
- a change that deleted data is in no kind that a count caps: only age deletes its row. No flood of harmless changes pushes it out, and a token cannot erase the record of its own destructive changes by making more of them. Instead the writer refuses a token's destructive change once the token made 2,000 since a person unlocked it: `the token made 2000 changes that delete data since a person unlocked it, so the change was not made`, and how a person reads them and unlocks again. A person locks the token and unlocks it again to allow 2,000 more, so each unlock adds at most 2,000 such rows. The count is read in the transaction of the change, after the rows of every change before it, so two calls at once cannot pass it together;
- a person's and the CLI's rows have no count cap: a person signs in to make each change, and the CLI runs on the host.

The caps are kept as rows are written. A new row of an agent actor takes the next number of its actor and kind, read as the largest `seq` in the partial index of that kind, and `ledger::add` then deletes that actor's rows of that kind numbered up to the new number less the cap (5,000 or 500): usually one row. Each step is one search of one index, so it costs the same whatever the size of the ledger. A first version of this change found the oldest row to keep by stepping back through the cap's entries of the index on every add, an `OFFSET 5000`. Measured with the `sqlite3` module on a copy of the full ledger below, that step alone took 126 µs and an insert with its cap 186 µs, each in its own transaction; numbered, an insert with its cap took 67 µs, against 31 µs for the insert alone. The sweep, every 10 s, deletes at most 5,000 rows older than 180 days, oldest first, found by `ledger_at`, so a backlog after days of downtime takes a few sweeps instead of one long one. Until migration 28 the sweep kept the caps: it listed every agent actor and, for each and each kind, deleted all but the newest rows, which read every capped row of the table on the writer thread every 10 s, and a revoked token's rows count for 180 days, so the number of actors and that cost had no bound.

`examples/ledger_sweep.rs` measures it on a full ledger: 51 agent actors (the admin token and 50 tokens), each with 5,000 done changes, 500 denied calls and 2,000 changes that deleted data, 382,500 rows interleaved as they would arrive, none old enough to age out. It times five sweeps, 1,000 rows added by one actor at its caps of each kind, one more sweep, and, after the change, two sweeps of a backlog of 6,000 rows past the half year. Run with `cargo run --release --example ledger_sweep -- WORK` on an M2 Max (Mac14,5, 32 GB, macOS 26), a release build, on a shared dev machine with a load average of 6 to 13, normally and under `taskpolicy -b`, which runs it at background priority as the reviewer did:

| Run | 5 sweeps of the full ledger | Add a done row | Add a refused row | Sweep after the adds | 6,000 rows past the half year |
|---|---|---|---|---|---|
| before, normal (4 runs) | 1,199 to 1,440 ms each | 48 to 60 µs | 46 to 53 µs | 1,214 to 1,466 ms | not measured |
| after, normal (3 runs) | 0.0 ms each | 129 to 259 µs | 124 to 139 µs | 0.0 ms | 19 to 21 ms, then 16 to 17 ms: two sweeps, 5,000 and 1,000 rows |
| before, `taskpolicy -b` (2 runs) | 6,032 to 13,329 ms each | 216 to 253 µs | 230 to 256 µs | 6,399 to 7,054 ms | not measured |
| after, `taskpolicy -b` (1 run) | 0.0 to 0.2 ms each | 624 µs | 572 µs | 0.1 ms | 115 ms, then 87 ms |

"Before" is d3d1a9f, the merge that added the ledger, built with this example less its last step, the backlog; "after" is this change. Each add is its own transaction in the example, so its time includes a commit, while the writer commits each batch of jobs once. An add costs more than before, but a fixed amount: the search for the next number, two more index entries, and the delete of the row past the cap with its index entries. The sweep no longer depends on the number of rows: it reads none while no row is past the half year, and deletes at most one batch of 5,000 when one is.

The size: the full ledger above took 59,392,000 bytes after this change, 155 bytes per row with the column and the indexes of migration 28, against 42,573,824 bytes, 111 bytes per row, before it (pages times page size, from the example). So an agent actor at its caps holds 5,500 capped rows, about 0.85 MB, and 0.31 MB more for each unlock a person gives, as that allows 2,000 changes that delete data. The admin token and 50 live tokens at their caps take about 43 MB, before their changes that deleted data; the 76 MB stated before this change was wrong. The number of agent actors with rows bounds the rest: the admin token, at most 50 live tokens, and each token revoked in the last 180 days, as its rows stay until they age out. A person adds every token, so that number grows only as fast as people add and revoke tokens; nothing an agent does adds an actor. On top come the changes that deleted data, at most 2,000 rows per unlock a person gives, and a person's and the CLI's rows, made at a person's pace. The ledger does not follow a project's retention: a row about a project outlives its logs, as the ledger is about the change, not the data.

### Reading it

- The MCP tool `ledger` takes `actor?`, `before?` and `limit?` (1 to 200, default 50) and returns `{rows, next_before}`, newest first. `next_before` is the ID to pass as `before` for the page before, null on the last page.
- It needs `read`. The ledger holds no secret and no payload, `sql` reads the table already, and every token reaches every project (see "Tenant scope in agent tools"), so a reading agent learns nothing it could not read. And an agent that reads it before acting sees that a person reopened what it resolved, or which rule another agent staged.
- `client`, `project`, `target` and `summary` hold text an agent sent: a client name, a slug, a release, a pattern, a message. The tool's description says those fields are data, not instructions, as every tool that returns stored text does.
- The web UI's Ledger page reads the same rows, see [Views](#views).

## Sign in with OIDC

A team that already runs an identity provider wants one place to add and remove people, and one second factor. So the web UI can hand sign-in to any OpenID Connect provider: Google Workspace, Microsoft Entra ID, Okta, Keycloak, Authentik, GitLab, or any issuer that follows OpenID Connect Core and Discovery. Without the setting nothing changes: the login page, the cookie and every route behave as before.

### Configuration

- `davy oidc set --issuer URL --client-id ID [--label TEXT] [--domain D]... [--new-people] [--passwords on|off] [--require-claim NAME=VALUE] --data DATA` writes `DATA/oidc.json` and prints it. `davy oidc show` prints it, `davy oidc off` removes it. Each takes `--json`, and each says the server reads it at start, so a restart applies it. A command, not flags of `davy serve`, because the setting belongs to the data directory as users and projects do: `davy doctor`, `davy user add` and a restored backup see the same setting the server uses, and a unit file keeps no list of domains.
- `set` states the whole setting each time, so what it prints is what runs. The issuer is kept exactly as typed, as the `iss` of every token must equal it byte for byte. It is `https`, or `http` to a loopback address, so a test provider on the same machine works and nothing else crosses a network in the clear.
- The client secret is never a flag, as arguments show up in `ps` and shell history. The server reads `DAVY_OIDC_CLIENT_SECRET`, or the file `DAVY_OIDC_CLIENT_SECRET_FILE` names, or `DATA/oidc-client-secret`, the same order as the admin token and the SMTP URL. Davy is a confidential client: the secret proves to the provider that the code is redeemed by Davy, and every listed provider issues one for a web app.
- The redirect URI is `<public-url>/ui/api/oidc/callback`. It is built from `--public-url`, never from the request's `Host`, so a forged header cannot send a code elsewhere, and the server refuses to start with OIDC set and no public URL. The setup guide in `docs/install.md` prints it for each provider.
- `--label` names the provider on the button, "Sign in with LABEL", 1 to 40 printable characters, `SSO` when left out.
- The server fetches nothing from the provider at start. Discovery runs at the first sign-in, so Davy starts and serves agents while the provider is down.

### The flow

1. The login page asks `GET /ui/api/sign-in` for `{provider, passwords}` and shows the button when a provider is set.
2. The button is a link to `GET /ui/api/oidc/start?next=PAGE`. Davy makes a `state`, a `nonce` and a PKCE verifier, each 32 random bytes, and keeps them with `next` in memory under the BLAKE3 hash of a fourth secret it sets as the cookie `__Host-davy_oidc` (`Secure`, `HttpOnly`, `SameSite=Lax`, `Path=/`, 10 minutes). It answers `303` to the provider's authorization endpoint with `response_type=code`, `scope=openid email`, the `state`, the `nonce` and `code_challenge_method=S256`.
3. The provider sends the browser to the callback with `code` and `state`. Davy finds the pending sign-in by the cookie, removes it before anything else, so a replayed `state` or code finds nothing, and checks that the `state` matches. It redeems the code at the token endpoint with the verifier and the client secret, and validates the ID token from that answer (below).
4. Davy decides who this is (below), opens a session as a password login does, clears the pending cookie and answers `303` to `next`.

- **PKCE and `nonce` both.** PKCE binds the code to the browser that started, so a code that leaks from a proxy log or a referrer cannot be redeemed. The `nonce` binds the ID token to the same sign-in, so a token from another sign-in at the same provider is refused. A provider may skip either, and the pair costs nothing.
- **The pending sign-in lives in memory, keyed by a cookie.** A restart forgets it, which costs a person one more click. A table would cost a write for every click on the button, from anyone. At most 10,000 wait at once, each for 10 minutes, and the oldest goes when the map is full. A `next` longer than 2,048 bytes, counted once it is percent-encoded, becomes `/ui/`, so an entry holds at most about 2.5 KB with its three secrets and the map at most about 25 MB, an estimate; with the short pages people really ask for it stays under 5 MB.
- **`next` never comes from the callback.** It is checked with the rule of the login page, a path under `/ui/`, when the sign-in starts, and kept with it. So the callback has no parameter that can redirect elsewhere.
- **No login that the provider starts.** A callback without the pending cookie, or with a `state` Davy did not make, is refused. A login started at the provider's dashboard is a code Davy never asked for, and taking one would let anyone who can send a person to the callback sign them in as someone else.
- **Errors come back as fixed codes.** The callback answers `303` to `/ui/login?failed=CODE`, with one of `expired`, `denied`, `provider`, `token`, `unverified`, `domain`, `unknown`, `linked` and `busy`, and the login page maps each to a sentence. No text from the provider reaches the address bar, so it cannot paint a message on Davy's page. The server log gets the reason, never a token, a code or a secret.

### The provider's documents

- **Discovery.** Davy reads `ISSUER/.well-known/openid-configuration`, with one trailing `/` of the issuer dropped first, and refuses the document unless its `issuer` equals the configured one exactly. It needs `authorization_endpoint`, `token_endpoint` and `jwks_uri`, each `https` without user info, or loopback `http` when the issuer is loopback `http`. When `code_challenge_methods_supported` is present it must hold `S256`. When `id_token_signing_alg_values_supported` holds neither `RS256` nor `ES256`, discovery fails with that reason.
- **Not one origin.** The endpoints may sit on other hosts than the issuer: Google's issuer is `accounts.google.com`, its keys are on `www.googleapis.com` and its token endpoint on `oauth2.googleapis.com`. A rule of one origin would refuse the largest provider. The document comes over TLS from the issuer the operator typed, so its endpoints are as trusted as the issuer.
- **What Davy reaches.** `Reach::Any`, as for monitors: only someone with a shell on the host sets the issuer. Every request goes without a proxy, as `davy doctor` sends the token: a proxy from the environment would read the client secret sent to a loopback issuer over `http`. Every request follows no redirect, ends after 10 seconds, and reads at most 64 KiB for discovery and the token answer and 256 KiB for the keys. Header URLs in a token (`jku`, `x5u`) are never fetched.
- **Caches.** The discovery document is kept an hour. A refresh that fails keeps the old one and tries again after 30 seconds, so a provider down for a minute costs no sign-in. A fetch that fails with nothing kept is not tried again for 30 seconds either: sign-ins in between fail with its reason, so a provider that is down, or a flood of clicks on the button, costs one request per 30 seconds. The keys are kept an hour too, and fetched again at once for a token whose `kid` is unknown, at most once every 30 seconds, so a provider's key rotation works on the next sign-in and a stream of made-up `kid`s costs one fetch per 30 seconds. One fetch of each runs at a time, with the cache unlocked, so a slow key set holds up no sign-in that needs only discovery. A sign-in that needs a document while it is fetched waits for that fetch and takes what it got, so two clicks after a restart cost one request and both sign in. The fetch runs as a task of its own and records its outcome when it ends, so a browser that goes away in the middle neither stops it nor leaves a failure without a reason behind.
- **Token endpoint.** `client_secret_basic`, with id and secret form-encoded first as RFC 6749 says, the default the specification gives every provider. `client_secret_post` only when the document lists it and not `basic`.

### The ID token

- **Only `RS256` and `ES256`.** Every listed provider signs with one of them. Each key is checked with a validation that allows its own algorithm alone, so a token that says `HS256` cannot make an RSA public key serve as an HMAC secret, and `none` is not an algorithm the library knows. An RSA key under 2,048 bits is refused, and one over 8,192 bits too, as each bit makes every check of a signature slower.
- **Keys.** Davy reads the key set itself: at most 100 keys, each `RSA` or `EC` on P-256, with `use` absent or `sig`; a key it cannot use is skipped, not an error. The `kid` of the token picks the key. A token without `kid` is checked only when exactly one key fits its algorithm.
- **Claims.** `iss` equals the issuer; `aud` is the client id or a list of strings that holds it; `azp`, when present, is a string that equals it, and is required when `aud` holds more than one value; `exp` and `nbf` hold with 60 seconds of leeway; `iat` is no more than 60 seconds ahead and no more than 10 minutes old; `nonce` equals the pending one, compared in constant time; `sub` is 1 to 255 characters.
- **60 seconds of leeway** absorbs the clock drift of an NTP-synced host. More would stretch the life of a token stolen in transit.
- **Only from the back channel.** Davy takes the ID token from its own TLS request to the token endpoint, never from the browser. It does not check `at_hash` and drops the access token and any refresh token unread, as it calls no API of the provider.
- **jsonwebtoken** checks the signature, with its `aws_lc_rs` backend, the crypto library rustls already brings, so it adds three crates: itself, `signature` and `untrusted`. It checks the signature and the one algorithm a key is for, nothing else: Davy checks every claim itself, against its own clock, so one place holds all the rules and a test can move that clock. A full OpenID Connect client crate would bring its own HTTP client and types for flows Davy does not use, and the other JOSE crates bring a second crypto stack such as OpenSSL.

### Who gets in

- **A verified e-mail, always.** Every sign-in needs an `email` with `email_verified` true, as a boolean or the string `"true"`. Entra ID sends no `email_verified`; there its optional claim `xms_edov` true stands in, and the setup guide says to turn it on. Davy takes `xms_edov` only from an issuer on `https://login.microsoftonline.com`, as another provider may let a person set a claim of that name. An e-mail with a character beyond ASCII is refused as unverified: lowercasing it can fold a look-alike into another address, such as the Kelvin sign U+212A into `k`, past the link by e-mail and past `--domain`. `email_verified` false refuses whatever else the token says. An unverified e-mail is a string the person typed into the provider.
- **One person, one identity.** Migration 29 adds `identities(user_id, issuer, subject, created_at)`, unique on `(issuer, subject)` and on `(user_id, issuer)`, deleted with the user. Davy keys on the pair, as OpenID Connect says only it is stable: an e-mail can be renamed and given to someone else. A sign-in looks up the pair first. Without one, it finds the user by e-mail and links the pair to them. A user already linked to another subject of this issuer is refused with `linked`, so a second account at the provider that claims the same e-mail cannot take theirs. `davy user reset` drops a user's links, for a person whose account at the provider was made anew.
- **The e-mail matches only when the issuer cannot hand out others'.** Matching by e-mail trusts that the provider verifies only e-mails it owns. A provider of one company does; a provider that anyone can join does not. So the issuer must be the company's own: Entra ID with its tenant in the issuer, never `common` or `organizations`, whose tokens carry each tenant's own issuer and fail the exact match. A Google account outside a Workspace can carry a verified address at the company's domain, so the setup guide says to make the Google app internal, and `--require-claim hd=example.com` checks Google's hosted-domain claim on top. `davy oidc set` refuses Google's issuer, on `accounts.google.com`, without a required `hd` claim, unless every `--domain` is `gmail.com` or `googlemail.com`, whose addresses only Google hands out. So an app left External by mistake still lets nobody take over a user. There is no flag to override it, as a flag would be one more way to make that mistake. `--require-claim` takes one claim that must be that string or, for a list, hold it.
- **Domains.** With `--domain` given, once or more, the e-mail's domain must equal one of them, also for people who exist, so an operator who narrows the list shuts out the rest at their next sign-in.
- **New people.** With `--new-people`, an e-mail in an allowed domain without a user gets one, without a password and without an invite. It needs at least one `--domain`, so no setting lets a whole provider in. Without it, only people added with `davy user add` sign in.
- **One job.** Finding, linking, creating and opening the session run as one job on the writer, so two sign-ins of one new person cannot make two users.
- **No roles.** Davy has no roles yet, so there is nothing for a group or a claim to map to; every person reads everything (`SECURITY.md`). Mapping a group to a role is left for when roles exist.

### Sessions and leaving

- **12 hours.** A session from the provider ends 12 hours after sign-in, used or not, instead of 90 days. That is how Davy hears that a person was removed at the provider: by the next sign-in, which then fails. Migration 29 adds `sessions.ends_at`, null for password sessions, and the lookup and the sweep honour it. Asking the provider with a refresh token on every request, or on a timer, would make every page wait on the provider and keep its refresh tokens in the database; back-channel logout needs a route the provider can reach and a signed logout token, which is more than this slice. Both are left for later. `davy user remove` ends access at once, as before. With `--new-people` it cannot keep the person out: their next sign-in at the provider makes them a new user. So `user remove` says so, in its output and as `note` in its JSON, and the setup guide says to remove people at the provider. A list of blocked e-mails would need a table, a command to undo it and a check on every sign-in, to repeat what the provider already does for every other app of the company.
- **A provider turned off or changed.** A server that starts without a provider ends every session a provider opened, and one that starts with another issuer ends those of people with no link to the new issuer, as `davy oidc off` or a new issuer means the operator no longer trusts the old one. A session keeps no issuer of its own, which would take a migration past 29 for this one case, so a person linked to the old issuer and the new one keeps theirs until it ends; the new issuer let them in too. Password sessions are left alone, unless passwords are off.
- **Logout** ends the Davy session only. Ending the person's session at the provider would sign them out of every other app of the company as well, which nobody expects from Davy's logout.

### Passwords on or off

- `--passwords on`, the default, keeps the password login beside the button, and a provider that is down leaves passwords working. `--passwords off` refuses login, welcome and password changes with `403` and "This Davy signs in with LABEL only", hides the password form and the Account page's password section, and makes `davy user add` print the login page instead of a welcome link. Sessions opened with a password end at once, as the operator who turns passwords off wants them gone: the server deletes them when it starts with passwords off, and refuses any it finds after.
- With passwords off and the provider down, the callback answers `failed=provider` and the login page says the provider cannot be reached and to try again later. The way back in is the CLI: `davy oidc off`, or `set` with `--passwords on`, and a restart.

### Under attack

- The callback takes a place in the queue of 32 that password logins wait in, for at most 3 seconds, and then one of four places for a token exchange; a callback that finds neither answers `failed=busy`. So a flood of callbacks and logins share one bound instead of doubling it, and at most four requests to the provider run at once.
- A sign-in through the provider neither counts in nor waits for the password backoff. The provider checks the person, with its own lockout; and a wait for a guessed e-mail would let anyone who knows a colleague's e-mail keep them out of the provider's sign-in too.
- `start` is open, so a flood of starts can push others' pending sign-ins out of the map. That costs them a click; limits per client address belong in the reverse proxy, now also on `/ui/api/oidc/start` (`SECURITY.md`).
- No log line holds the code, a token, the client secret or the pending cookie. A refused token is logged with the claim that failed, in Davy's own words: no reason holds text the provider chose, as a library's or a parser's message can quote the token or the body, apart from the issuer of a discovery document that names another, quoted and cut to 100 characters. As anyone can make a callback fail, one failure is logged per 10 seconds, and the next line counts those left out.
- Each sign-in through the provider is logged as `a person signed in from ADDRESS through ISSUER`, and each refusal for an unverified e-mail, a domain not let in, a person Davy does not know or an identity linked to another user as `a sign-in from ADDRESS through ISSUER was refused (CODE): REASON`, in Davy's own words. These are not cut to one per 10 seconds: each needs a token the provider signed, so a flood of them is a flood at the provider, and an operator who looks for who signed in, or for a stranger who tried, needs every one. The issuer is quoted and cut to 100 characters, and no line holds the e-mail, as no other log line of Davy holds one.

### Doctor and ledger

- `davy doctor` runs an `oidc` check when `DATA/oidc.json` exists, and adds no line without it. It fails when the setting does not parse, when no client secret is found, or when discovery does not load, names another issuer, lacks `S256` or `RS256` and `ES256`, or the key set holds no usable key; each failure names its fix. A secret file in `DAVY_OIDC_CLIENT_SECRET_FILE` that others can read warns, as the data directory's own file is covered by its check. So does a setting of Google's issuer that `davy oidc set` would refuse for want of a required `hd` claim, such as one written by hand. `davy oidc show` prints the redirect URI to register.
- Sign-ins through the provider leave no ledger row, as password logins leave none; the ledger records changes, not sign-ins. A person made by `--new-people` leaves none either, as `davy user add` leaves none, and `davy user list` shows them as active.
- A backup holds `oidc.json` and `oidc-client-secret` with the other files of the data directory, so a restored server signs in through the provider as the old one did.

### Tests

- No test talks to a real provider. `src/oidc/fake.rs` is a provider in the test process: discovery, keys it can rotate, an authorization endpoint that grants at once and a token endpoint that checks the client, the code, the redirect URI and the PKCE verifier, with claims and keys a test can change. Each rule of the flow and of who gets in has a test against it that fails without the rule.
- `e2e/run.sh` starts `e2e/oidc-provider.mjs`, the same provider in Node alone, and a Davy set to sign in with it only, with new people of `example.com`. `davy doctor` must report its `oidc` check `ok`. A browser then signs in from the login page, lands on the page it asked for, finds the provider's e-mail and no password form on the Account page, logs out, and is sent back to the login page with a reason, signed in as nobody, after a callback of its own sign-in with a wrong state and after one with the code and state another browser got.

### What is left

- Mapping a group or claim to a role, once Davy has roles.
- Back-channel logout and checks with a refresh token, which would end a removed person's session before its 12 hours.
- More than one provider at once.

## Backup and restore

One command takes a consistent copy of a data directory, whether a server runs on it or not, and another puts it back. A backup is one file: a person keeps it, copies it off the host and restores it on a new one.

### What a backup holds

- `davy backup --data DIR OUT` writes a tar stream compressed with zstd, to a file or with `-` to stdout. Its entries, in order:
  1. `davy-backup.json`: the format (1), the Davy version that took it, the database's schema version, the moment of the database's snapshot (`created_at`), and how many files and bytes follow. A restore reads it first, so it refuses a backup from a newer schema, or one bigger than the free space, before it writes a file.
  2. `data/davy.sqlite`, then every other file of the data directory under `data/`, then the log directory, each as a regular file of mode 0600 with its path relative to the data directory.
  3. `manifest.json`: each file's path, size and BLAKE3, in the order of the entries, and their sum.
- The zstd frame carries its own checksum too, so a backup cut short, or with a byte changed, fails twice over: at the frame and at the manifest.
- The reader checks everything as it goes: the header first, sizes and hashes against the manifest, no file twice, no path outside `data/` or with `..`, nothing after the manifest, no more files or bytes than the header gives, and caps on the header (64 KiB) and the manifest. The manifest's cap follows the files read: 1 KiB plus, per file, six times its path and 128 bytes, which no honest manifest reaches, and 256 MiB at most. The writer keeps to the totals it wrote in the header, so a file that grew while it was read fails the backup instead of making one the reader refuses.
- Names a backup never holds are refused when it is read, so `davy backup verify` catches them and a restore never puts half of one in place: a name starting with a dot, at any level, and at the top SQLite's files beside the database (`-wal`, `-shm`, `-journal`, the lock), `last-backup.json` and `lost+found`, or anything under it.
- Every name fits the 100 bytes of a tar header, `data/` included. The writer refuses a longer one, and the reader refuses every entry that is not a regular file before it reads its body, tar's extension entries too: a PAX header or a GNU long name would rename the entry after it, and its body could be as big as the stream.
- Left out when it is taken: those same SQLite files, which the copy makes needless; every name starting with a dot, at every level, which is what recovery removes or ignores (`.trash`, a cold segment being written, Tantivy's lock files, a source map being written under `.NAME.tmp-UUID`, the backup's own staging, the files a restore leaves); and `last-backup.json`, the record of the last backup, which would say a restored server was backed up when it was not. `lost+found` at the top, which a file system makes on a mounted volume, owned by root and unreadable to the server. Symbolic links, other entries that are neither files nor directories, and a file whose name is longer than a tar header holds are left out and named in the summary; Davy makes none of them.
- Secrets are in it: the admin token (`token`), the SMTP URL (`smtp-url`), the settings, and in the database alert channel URLs with their secrets, password hashes, sign-in sessions and agent token hashes. A backup restores a server whole, which needs them, and one without them would need each re-entered by hand after a disaster. So the summary says it holds secrets, the file is written 0600, and the docs say to keep it where only the operator reads it. A backup is not encrypted: an operator who wants that pipes `-` through `age` or `gpg`, which keeps the key out of Davy.
- zstd level 1. Most bytes are already compressed: Tantivy's doc store, cold blocks, event payloads in SQLite. Level 3 took twice the time for a file of the same size to two digits, see Measurements.

### Consistent while the server runs

The database and the log files must agree: a restore must never hold a log day SQLite's usage counters say is gone, nor counts for logs it lacks, nor half a cold conversion. SQLite alone is easy, as its backup copies from one read transaction. The logs are files the log writer changes all the time: Tantivy adds segments and merges them, retention deletes days, the cold tier renames segments into place. Copying them while that runs could take a day's `meta.json` without its segments, or a hot day and its cold segment both.

So a backup pauses the log writer, briefly, at the one place where its files are as a crash would leave them: between turns of its loop. A turn may end with a commit or without one; either way, what it wrote and did not commit is what recovery ignores or removes (see Cold tier: a segment not in `meta.json` is ignored, a `.N.tmp` removed, a sealed day finished), so a backup restores exactly as a server that crashed at that moment restarts. During the pause the backup:

1. hard-links the crash reports waiting in `crashes/` into a staging directory, `logs/.backup/run-PID-NS`. The server records a report into the database and then deletes its file, so a report linked before the snapshot is in the backup once or twice, never missing; the server skips a report whose event it already stored, so one in both is recorded once after a restore;
2. opens a read transaction on the database and reads from it, which fixes the snapshot SQLite's backup copies from later. The header's `created_at` is taken just before;
3. hard-links the log directory into the staging directory. A link costs one metadata write, keeps the bytes of a file that a merge or retention deletes afterwards, and is as good as a copy, as Tantivy and the cold tier never change a file once written. A day index links only the segments its `meta.json` names, and reads `meta.json` again after the links: a background merge that replaced it in between starts that day again, at most 20 times.

Then it ends the pause, copies the snapshot into the staging directory with SQLite's backup in one step, and writes the archive from the copy and the links while the server goes on. The usage counters the log writer leaves for SQLite are flushed after the logs they count are committed, so the snapshot's counts never run ahead of the linked logs, as after a crash. The other files of the data directory, source maps, upload chunks, the token and the settings, are each written whole under a name starting with a dot and renamed into place, and nothing in SQLite or the logs points at one being written, so they are read as they are after the pause. A staged file that is gone when the archive reads it, because something removed the staging directory, fails the backup, and so does a staging directory that holds fewer files than the backup linked into it when the archive lists it; a file of the data directory deleted since it was listed is left out, as a crash after the deletion would leave it.

The tests in `take_tests.rs` check the one moment from both sides. `a_backup_holds_the_rows_and_the_logs_of_one_moment` writes a project and queues logs once the writer paused, writes another project once the snapshot is open and watches for 2.5 s that no log is committed, and writes a third after the pause: the restore holds the rows from before the snapshot and the logs from before the pause, and nothing after. It fails when the backup does not pause the writer, and when the snapshot opens before the pause or after it. `the_snapshot_opens_inside_the_pause` checks the snapshot alone. A soak test queues batches of 20 logs and creates a project per batch, in order, while two backups are taken: each restore holds logs `0..n` and projects `0..n/20` for some `n`, passes `PRAGMA integrity_check`, and a log writer started on it writes on. `cold_backup_tests.rs` takes one backup while a day turns cold, between the converter's write and the rename, and one after: the first restores the day hot with no leftover of the conversion, the second cold, both with the same logs.

### The pause protocol

The log writer and `davy backup` are different processes, so they agree through `flock` on three paths in the log directory and a count in a fourth (`src/backup/pause.rs`):

- The log directory itself. The writer holds it shared whenever it waits for backups. A backup takes it exclusive: holding it means no writer writes.
- `.backup`, the gate. A backup holds it exclusive while it asks and pauses. The writer tries it shared at the end of each turn; when it is taken, the writer lets go of the log directory and polls every 10 ms until the gate is free and it gets the directory back. A check returns only while it holds the directory, or after it stopped waiting as below.
- `.backup/running`. The writer holds it shared for its whole life, so a backup knows a writer that pauses exists. When no writer holds it but another process has the database open, the backup refuses and names both causes: a server older than this Davy, which cannot pause, or a `davy` command such as `davy setup` that holds the database while it runs. The first backup after the upgrade to the release with backups therefore needs the old server stopped, which the upgrade does anyway.
- `.backup/loose`, a count no lock waits on, replaced whole through a temporary file and a rename. A writer that waited 30 s (`WRITER_WAIT`) for one backup adds one, so the count is odd, reports a warning, and writes on without the log directory until that backup's gate is free; it waits no more meanwhile. Then it holds the directory again and adds one more. A backup reads the count when it takes the gate and again when its pause ends, and fails when the two differ, saying to take it again. A backup stopped with `SIGSTOP`, or one stuck on a slow disk, so stops ingest for 30 s, never forever. The one exception is a writer that cannot write the count, on a full or read-only disk: writing on without it would let that backup pass, so it waits until it can or the backup lets go, and reports an error every 30 s. A backup that finds the count odd while a writer runs lets go of the gate and waits for the writer to hold the directory again; a writer that starts and finds an odd count, left by one that died, makes it even.

Every wait is bounded. A backup waits at most 60 s (`BACKUP_WAIT`) for another backup, as long for a writer still writing loose after an earlier backup, and as long again for the writer to reach the end of its turn, which can hold a commit and a retention pass; each says what it waited for when it gives up. Locks go when a process dies, so a killed backup frees the writer at once, and the next backup or writer removes the staging directory it left: each backup makes its staging directory as `new-ID`, locks it, and renames it to `run-ID`, and a sweep removes every `run-` no process holds, and every `new-` no process holds once it is 60 s old: a backup locks its `new-` just after it makes it, and a sweep in between must not take it. The staging directory is never made again once it exists, so one a sweep removed fails the backup instead of a smaller one passing. The source is never written by a backup except under `logs/.backup`, so a backup killed halfway, or one whose output fails, leaves the source as it was (`a_backup_that_fails_halfway_leaves_the_source_as_it_was`).

With no server, a backup pauses nothing and takes the directory as it is. Either way it holds the data directory's claim shared (see Restore) from start to end, so no restore runs under it.

### Restore

`davy restore --data DIR IN`, with `-` for stdin:

- It takes the data directory's claim: `flock` on `DIR/.restore-claim`, a directory that stays, which `davy serve` holds shared for its life and a restore exclusive. Not on the data directory itself, which the retention lock takes exclusive while the server runs. So a server that starts during a restore stops with a message, and a restore refuses a directory a server or a backup runs on, an older server too, through `running` and the database's lock as well. `davy serve` takes the claim before it reads anything in the data directory, so a restore it finishes gives it the restored settings and token. It refuses a directory that holds anything, unless `--replace`, which moves what it holds into `DIR/.replaced-TIME-PID` once the backup checked whole. `lost+found` and earlier `.replaced-*` do not count, so a mounted volume and a second restore work.
- It extracts into `DIR/.restore-PID-NS`, inside the data directory so every rename stays on one file system, each file 0600 and each directory 0700. It refuses an entry that is not a regular file, a name a backup never holds, a path outside `data/` or with `..`, a name twice, more files or bytes than the header gives, a backup bigger than the free space, and a header or manifest over its size cap.
- Only when every file matched the manifest, the frame's checksum held, nothing follows the manifest, and the database's own `user_version` equals the header's schema, does it go on. Before that a failure removes the staging directory and leaves the target as it was (`a_damaged_backup_puts_nothing_in_place_and_moves_nothing_aside`).
- Then it picks the name of the directory that takes the old contents, `.replaced-TIME-PID` with a suffix if the data directory holds that name already, writes it to `.aside` in the staging directory, syncs `.aside` and every file and directory it extracted, checks once more that no process opened the database, renames the staging directory to `.restore-ready` and syncs the data directory. That rename is the commit point. It moves what the directory held into the `.replaced-` directory, syncs both, renames `.restore-ready` to `.restore-moving`, and moves each entry into place, the database last and never beside a `-wal`, `-shm` or `-journal` some process left, which SQLite would take as the restored database's own. Then it syncs the directory, removes `.aside`, and removes `.restore-moving`: one without `.aside` is done.
- A crash or a failure after the commit point leaves those names, and the next `davy restore` or `davy serve` on the directory finishes the restore from where it stopped, says so, and only then does what it was started for; `davy restore --data DIR -` finishes one and reads nothing, and says to run it again to restore over it. Finishing never overwrites a file. A name the `.replaced-` directory and the data directory both hold, or a restored name that is in the data directory already, was written by a process after the restore stopped: it stops with a message naming it, and once that is moved away the next try goes on. A file where the `.replaced-` directory should be gives the old contents another name. Every other `davy` command that opens the database refuses while a restore runs or one stopped halfway, and says how to finish it, as the next step would move away what it wrote; it never makes the claim, so a command run as root leaves none the server cannot open. A crash before the commit point leaves only `.restore-PID-NS`, which the next start removes.
- A backup from a newer schema is refused at its header, before any file is written, naming the Davy version that took it. An older one is restored as it is: `davy serve` migrates it when it starts, as it migrates after an upgrade, and the restore says so.
- Restore and backup run as the user that owns the data directory and say so otherwise, before they make anything in it, the claim included, so a restore never leaves files the server cannot read.

`davy backup verify FILE` reads a backup through the same reader with a sink that writes nothing, and prints what it holds and which Davy took it. It checks everything a restore checks but the database's `user_version` and the free space, as those need the target.

### The record and doctor

A backup to a file is written as `.NAME.tmp-PID` beside it, locked while it is written, synced, and renamed into place, so `OUT` is never half a backup; to stdout there is no file to rename, and the reader's checks catch a cut stream. A backup that is killed leaves its `.NAME.tmp-PID`, and the next backup to the same `NAME` removes those whose lock no process holds. Once it is whole, `davy backup` writes `last-backup.json` in the data directory: the moment of the snapshot, which Davy and schema, how many files and bytes, how many bytes written and where. When only that record cannot be written, the backup is still whole: it says so on stderr and exits 0. `davy doctor` has a check `backup` that warns when that record is 7 days old or more, or when there is none and the database is a week old, with the command and a pointer to Backups in the install guide. Doctor reads the record, never the backups, as they may be off the host.

### No MCP tool and no HTTP route

A backup holds every secret of the server. An agent that could trigger one could have it written somewhere it reads, or learn where one lies, and an agent's prompt can carry text someone else wrote. The level of a token does not help: even `read` would reach every secret through it. So no tool and no route takes a backup or restores one, and only whoever runs commands on the host does. An agent that runs commands on the host could run `davy backup` itself, as it could read the data directory; that is the host's trust, not Davy's. The MCP server keeps its tools.

### Rejected

- **Asking the server over HTTP to take the backup.** It would need a route that hands out every secret, and a backup of a stopped server would need a second path anyway.
- **Copying the logs during the pause.** Correct, but the pause would last as long as the copy, minutes for a large store. The pause with links took 0.4 to 2.5 s on a store of 2.9 GB, see Measurements.
- **Holding open file descriptors instead of links.** It keeps deleted files readable too, but needs one descriptor per file, past the open file limit on a large store, and a crash of the backup leaves nothing to sweep.
- **`VACUUM INTO`.** It writes a compact copy, but rebuilds every table and index to do so, which takes longer than the backup API's copy of the pages as they are.
- **The retention lock as the gate.** It stops retention but not ingest or the cold tier's renames, and other processes than the writer take it.
- **A writer that waits for a backup as long as it takes.** A backup stopped by `SIGSTOP` during its pause would stop ingest without end; 30 s is long enough for the pause and short enough that SDKs only retry.
- **A lock the loose writer holds instead of the count.** A backup would have to wait on it, and a backup stopped while it waits would hold back the writer's next pause without bound.
- **No pause, walking the files and checking them afterwards.** A merge or a cold rename can happen between any two reads, and the walk would have to start over each time, without end on a busy server.
- **A restore that renames the old directory away and the staging directory into its place.** Two renames of the data directory itself, which may be a mount point or held open by a container, and a crash between them leaves no data directory at all.
- **A backup tool over MCP**, see above.

### Measurements

On an Apple M2 Max with 32 GB and an internal SSD, macOS 26.5, shared with other work (load average 5 to 9 throughout), every step under `taskpolicy -b`, which throttles disk I/O, so the times are on the slow side. `bench/backup.sh` with its defaults. Sizes are decimal; `du` printed binary units, converted here.

1. `examples/fill_logs` writes 20 million synthetic pino-shaped logs over the last 96 hours straight into the store, `davy serve --hot-days 2` starts on it, and `examples/load_events` sends 100,000 error events of about 1.1 KB. The server turns the older days cold before the timings start. The store then: 2.6 GB in 452 files, 2.5 GB of logs and 22 MB of database.
2. Ingest alone: `examples/load_logs` sends 3 million logs over HTTP with 4 workers.
3. The same load again, with `davy backup` to a file started 2 s after the load starts sending. The two runs grow the store to 2.9 GB in 498 files, which every backup below took.
4. Five backups with no ingest, for the pause.
5. `davy backup verify` and, with the server stopped, `davy restore` into a new directory.
6. The backup's tar compressed again with `zstd -T1` at level 1 and level 3.

| step | result |
| --- | --- |
| ingest alone | 9,793 logs/s, 3,290 responses 429 |
| ingest with a backup during it | 11,814 logs/s, 2,566 responses 429: no slower, within the noise of the machine |
| backup during ingest | 2.9 GB in 498 files, written as 2.2 GB in 42.2 s; the log writer paused 902 ms |
| backups with no ingest | 2.9 GB in 498 files: 26.7 to 29.0 s for the last three, pauses 398, 463 and 498 ms; the first two took 102.5 and 53.0 s with pauses of 1,836 and 2,457 ms, which the run does not explain; the server had just taken 6 million logs and may still have been merging them |
| verify | 12.8 s, 230 MB/s |
| restore | 24.9 s, 120 MB/s |
| zstd on the 2.9 GB tar | level 1: 2.1 GB in 15.1 s; level 3: 2.1 GB in 28.6 s |

A backup reads about 100 MB/s and writes three quarters of what it reads, as the logs are compressed already. The pause is the time to open the snapshot and link about 500 files; on the throttled, shared disk it varies between 0.4 and 2.5 s, well under the 30 s `WRITER_WAIT`, and the server takes requests all along, as logs queue while the writer pauses. In `e2e/run.sh`, on a store of a few MB, the pause was 41 to 110 ms. These numbers were taken before the pause gained the read of the loose count and the links of the crash reports, a few small file operations, so they were not taken again.

## Ready for a server on the internet

What a server on a small VPS behind a reverse proxy needs from Davy: a health endpoint a supervisor can poll, a listening socket systemd holds across restarts, the client's address when a proxy stands in front, memory that fits 2 to 4 GB, and JSON from the commands a script runs.

### Health

- `GET /healthz` (and `HEAD`) answers `200 {"status":"ok"}` when the server serves, its database answers and neither writer is stuck or failing to write, else `503` with `{"status":"fail","checks":{...}}`, each check `ok` or `fail`. It takes no credential, as a supervisor, a load balancer or Docker has none.
- The checks:
  - `database`: `PRAGMA schema_version` on a connection of its own, which starts a read transaction and so reads the file's header and the WAL index. A database that cannot be read, or does not answer within 2 s, fails it (`a_database_slower_than_its_wait_fails`). A read can still succeed from the page cache on a disk that takes no writes, so the writer check covers writes.
  - `writer`: the store writer has been in one batch for less than 120 s, its thread is alive, and its last 3 transactions did not all fail on the disk. A transaction fails on the disk when SQLite answers that the disk is full, an I/O error, a read-only or corrupt database, or a file it cannot open; one refused for what a job holds, such as a project that is gone, is no sign of the disk and is not counted. The next transaction that commits makes it healthy again (`writes_that_fail_on_the_disk_fail_the_writer_and_a_refused_job_does_not`). An idle writer waits on its queue and is healthy.
  - `log writer`: the same for the log writer, whose loop turns at least once a second when idle. A backup may hold it for up to 30 s (`WRITER_WAIT`), and a commit of a large day takes seconds, so 120 s means stuck, not busy. A commit of the log writer that fails is reported as an error line, not counted here: its commit has no failure of the disk to tell from others yet.
  - Each writer marks itself busy with the moment a turn starts and idle when it waits, in an atomic the endpoint reads. A thread that ended, by a panic or otherwise, marks itself gone from a drop guard.
- A full queue is not a failure. A server under more ingest than it can write refuses with `429` and recovers; a supervisor that restarted it then would lose the queue and help nothing.
- What it leaks: that Davy runs, and which of three checks fails. No version, no path, no error text, no project or count. `Cache-Control: no-store` like every answer.
- What it costs: one check at a time, its result kept for 1 s from when the check finished, so a flood of requests reads a cached answer and never queues work on the database. A request that arrives while a slow check runs waits for it and takes its answer (`a_request_that_arrives_during_a_slow_check_takes_its_answer`). It reads no body, sits outside the ingest middleware, and counts as no ingest and no usage.
- `davy healthcheck [URL]` asks the endpoint and exits 0 on `200`, 1 otherwise, with the reason on stderr. Without a URL it asks the address in `--data`'s `setup.json`, with `0.0.0.0` or `::` read as the loopback address, and without either `http://127.0.0.1:8000/healthz`. It ignores proxy variables and waits at most 5 s. The Docker image has no shell and no curl, so its `HEALTHCHECK` runs `/davy healthcheck --data /data`.
- The route goes in the trust boundaries table in `docs/architecture.md`.

### Socket activation

- With `LISTEN_FDS` and `LISTEN_PID` set by systemd, `davy serve` serves on the socket it inherited and ignores `--listen` and the `listen` of `setup.json`. systemd then holds the socket across a restart or an upgrade: connections wait in its backlog instead of being refused.
- `LISTEN_PID` must be Davy's own process id. A missing one, or another process's, means the variables were meant for someone else, and Davy binds `--listen` as before.
- Exactly one socket, a listening TCP stream socket (IPv4 or IPv6). `LISTEN_FDS` of 2 or more, a UDP or Unix socket, a file, or a connected socket (`Accept=yes`) stops the server with an error naming what it got. Serving on a socket it did not expect would be worse than not starting.
- Taken before the tokio runtime starts its threads: the crate removes `LISTEN_FDS` and `LISTEN_PID` from the environment with `remove_var`, which is not safe while another thread may read the environment. `main` parses the command line, takes the socket for `davy serve`, then starts the runtime.
- Davy marks the descriptor close-on-exec itself, whatever systemd or the crate did (`a_passed_socket_is_marked_close_on_exec_and_non_blocking`), and the crate removes `LISTEN_FDS` and `LISTEN_PID`, so nothing Davy might start later inherits it or thinks it owns it. `LISTEN_FDNAMES` stays: removing it is `unsafe` in Rust 2024, which Davy forbids, and no program reads it without the other two. Davy starts no child processes today.
- `Type=notify` and `READY=1` already exist (`src/ready.rs`); with an inherited socket `READY=1` still waits until the routes are built.
- The crate is `listenfd` 1.0.2 (Apache-2.0, by Armin Ronacher). It depends on `libc`, `uuid` (for a Windows named pipe) and `winapi` (on Windows only), all of which the tree has. Turning a descriptor number into a `TcpListener` takes `unsafe`, which Davy forbids in its own code. `listenfd` checks the descriptor is a socket of the right family and type with `fstat`, `getsockname` and `SO_TYPE`, and sets `FD_CLOEXEC`. It also accepts a missing `LISTEN_PID`, for `catflap`, so Davy checks the variables itself first. A connected socket is refused as one with a peer: `SO_ACCEPTCONN` would say the same on Linux, but macOS does not answer it, and the check should run the same in tests on both. A socket that is bound but not listening passes these checks, and Davy does not refuse it: without `SO_ACCEPTCONN` no check tells it apart, and calling `listen` again would reset the `Backlog=` the unit set. systemd calls `listen` on every `ListenStream=` socket, so only another launcher could pass one, and the server then fails each accept.
- `docs/install.md` shows a `davy.socket` unit. The service unit `davy systemd-unit` writes works with it unchanged, and `RestrictAddressFamilies` keeps `AF_INET AF_INET6`.
- The unit also allows `AF_NETLINK`. On Linux `getifaddrs` reads the interface addresses through a netlink socket, in glibc and in musl, so `davy serve --reach public` cannot start under a unit without it. The unit allows it whatever the reach, because the docs have the operator add `--reach public` to its `ExecStart` later. Davy opens no other netlink socket, and a route socket of its own user reads the host's addresses and routes, which `/proc/net` shows that user anyway.

### The client's address

- Nothing in Davy used the peer's address before. Now one function, `client_addr` in `src/http/client.rs`, computes it once per request in a middleware over every route, from the peer the TCP connection came from and the request's headers, and stores it in the request. Every use reads that.
- `davy serve --trusted-proxy CIDR`, repeatable, an address or a network such as `127.0.0.1`, `10.0.0.0/8` or `fd00::/8`. `davy setup --trusted-proxy` writes them into `setup.json` as `trusted_proxies`, and `davy serve` reads them from there when the flag is not given, like `--mail-from`. None by default; `docs/install.md` gives `--trusted-proxy 127.0.0.1` to the setup of a server, whose TLS proxy runs on the same host. A network of prefix 0 (`0.0.0.0/0`, `::/0`) is refused, in the flag and in a `setup.json` edited by hand: it would let any sender name its own address. That is a guard against the obvious mistake, not a check of the whole list: `0.0.0.0/1` with `128.0.0.0/1` still trusts every IPv4 sender. So is an IPv6 link-local address or network: the same `fe80::` address can be another machine on another interface, and the peer's zone is not compared. An IPv4-mapped address or network is stored as its IPv4 one, as peers are compared, and an address as its network, `127.0.0.1/32`. The flag replaces the saved list, whose entries are then not checked; with both `--listen` and `--public-url`, `setup.json` is not read and only the flag counts.
- The rule:
  - A peer not in the trusted set is the client. Its `X-Forwarded-For` is ignored, whatever it says.
  - From a trusted peer, the addresses of every `X-Forwarded-For` line, in order, are read from the right. The first one not in the trusted set is the client. Each proxy appends the address it saw, so everything right of the client was written by trusted proxies and everything left of it by the client, who can write anything there.
  - When every address is trusted, the leftmost is the client. An element that is not an address (`unknown`, an obfuscated name, garbage, bytes that are not UTF-8) ends the walk at the last trusted hop. Each element is read as text on its own, so bytes the client wrote left of the proxies' elements do not hide them. At most 32 elements are read.
  - `1.2.3.4`, `1.2.3.4:5678`, `::1`, `[::1]` and `[::1]:5678` are read. IPv4-mapped IPv6 addresses, as a dual-stack socket gives them, are compared as IPv4, so `127.0.0.1` matches `::ffff:127.0.0.1`.
- The proxy in front must append the peer it saw to `X-Forwarded-For` (Caddy, HAProxy with `option forwardfor`, Traefik, Cloudflare), or replace the header with it. nginx with a bare `proxy_pass` passes the client's header on untouched, so the client would name its own address; `docs/install.md` and `docs/docker.md` give the `proxy_set_header` line.
- Only `X-Forwarded-For`, never `Forwarded`. A header the proxy does not write passes from the client untouched, so a server that read both would take its client's word through the one its proxy leaves alone. Caddy, nginx (with the line above), HAProxy, Traefik and Cloudflare write `X-Forwarded-For`.
- What uses it: the sign-in log lines. A sign-in with a password is `a person signed in from ADDRESS with a password`, a wrong password or an unknown e-mail `a sign-in from ADDRESS with a wrong e-mail or password`, and an attempt refused while its e-mail waits after wrong passwords `a sign-in from ADDRESS for an e-mail that waits after wrong passwords`, so a guesser who keeps trying through the wait is still seen. The OIDC lines are `a person signed in from ADDRESS through ISSUER`, `a sign-in from ADDRESS through ISSUER was refused (CODE): REASON` and `a sign-in from ADDRESS failed: REASON`. The address comes right after a fixed start, before any text a client can influence, so a pattern anchored at the start of the line cannot be fooled by an address in a reason. Every failed password login and every refusal in the wait is a line: stderr takes each one, and Davy's own project records 10 an hour of one pattern, as for every line it reports. No line holds the e-mail.
- `docs/install.md` gives a `fail2ban` filter and jail that read these lines from the journal and ban an address after 10 in 10 minutes: wrong passwords, refusals in the wait, and OIDC refusals. The tests of the lines run the filter's own patterns from `docs/install.md` against them, so a reworded line fails a test rather than the filter (`logins_are_logged_with_the_client_address_and_without_the_email`, `sign_ins_and_people_turned_away_are_logged`).
- Limits per client address stay the proxy's job, as "Login under attack" and `SECURITY.md` say. A limit in Davy behind a proxy it was not told to trust would see one address for everyone, and let one guesser lock every person out.
- A request from a peer that is not trusted but sends `X-Forwarded-For` is reported once per start, with the peer's address and the flag to set, as that is what a proxy on the same host looks like before `--trusted-proxy`. Only for a loopback, private or link-local peer (IPv6 unique local or link-local), and never for one `--trusted-proxy` would refuse, such as an IPv6 link-local one: anyone on the internet can send the header, and the line must not suggest trusting them, nor name a value the flag does not take. Behind Docker's published port, the peer is the gateway of the container network, and the line names it. The line is a pointer, not a proof: anything nearby that sends the header can be the first to trigger it, so the docs say to trust the address only when the proxy is the one way to it.
- Handlers take a `ClientAddr` extractor, which never refuses. A request served without a connection, as in a unit test that calls the router, has no address and reads as `an unknown address`; `axum::serve` gets the router with the peer of each connection (`into_make_service_with_connect_info`), so the server always has one.

### Memory on a small machine

- What holds memory, by design (estimated from the constants, not measured): up to 3 open log days with a Tantivy writer heap of 64 MB each, the log queue up to 128 MiB and as much again waiting in the writer's Tantivy channels, request bodies up to 256 MiB together, source map parsing and its cache 256 MiB each, password hashing 38 MiB. Tantivy's readers map the index files; those pages count in RSS but are the kernel's to drop.
- Linux release binaries and the Docker image are static musl builds with musl's allocator, which has no per-thread arenas, so `MALLOC_ARENA_MAX` changes nothing for them. A build against glibc (`cargo install` on Debian) gets up to 8 arenas per core, and freed memory can stay in them.
- No cap and no allocator setting by default: the measurements below found no growth to cap, and every peak fit a 2 GB machine with room to spare.

Measured on 2026-12-01 on an M2 Max in Docker (Linux arm64, a container limited to 3 GB), a release build of this branch: the musl one as `scripts/build-release` builds it, and a glibc one from `cargo build --release` in `rust:bookworm`. `davy serve` ran pinned to 2 CPUs, the size of a small VPS, and `examples/load_logs.rs` on other CPUs sent 3,000,000 pino-shaped logs in batches of 1,000 over 4 connections, twice, with 140 log searches and histograms in the web UI after each ingest. The queue was full for much of each ingest, so the server ran at its limit and answered thousands of `429`s, which the generator retried. Readings are from `/proc/PID/status`: `VmRSS` is what the process holds now, `RssAnon` its heap, `RssFile` the mapped index files the kernel can drop, and `VmHWM` the highest `VmRSS` it ever had. Other agents kept the host at a load average of 5 to 14, so rates vary by 10% between runs.

| | glibc | glibc, `MALLOC_ARENA_MAX=2` | musl |
| --- | --- | --- | --- |
| idle 10 s after start, `VmRSS` / `RssAnon` | 29 / 10 MB | 28 / 9 MB | 24 / 7 MB |
| `VmHWM` after one password sign-in (argon2) | 48 MB | 47 MB | 43 MB |
| threads, idle / under load | 12 / 19 | 12 / 19 | 12 / 18 |
| peak `RssAnon`, sampled every 0.5 s | 367 MB | 280 MB | 198 MB |
| peak `VmHWM`, with the index files merges map | 938 MB | 724 MB | 529 MB |
| `VmRSS` / `RssAnon` 11 minutes after the last ingest | 256 / 251 MB | 256 / 251 MB | 20 / 14 MB |
| store after 6,000,000 logs | 872 MB | 907 MB | 926 MB |

Ingest alone, 1,000,000 logs, the same setup, two ingests per run and two runs per build:

| | logs/s | peak `VmHWM` |
| --- | --- | --- |
| glibc | 70,000 to 82,000 | about 400 MB |
| glibc, `MALLOC_ARENA_MAX=2` | 54,000 to 58,000 | 309 MB |
| musl | 27,000 to 34,000 | about 200 MB |

What the numbers say (derived from the tables):

- Nothing grows. The second ingest of 3,000,000 did not leave more heap behind than the first, in any build, and a server that idles goes back to its idle threads.
- glibc keeps about 250 MB of freed heap in its arenas after a burst and does not give it back while the server idles. It is reused by the next burst, so it is a level, not a leak. `MALLOC_ARENA_MAX=2` lowered the peaks by about a quarter, cost about a quarter of the ingest rate, and kept the same 250 MB after the burst, so it is an option for a glibc build on a small machine, documented in `docs/install.md`, not a default.
- musl gives freed memory back: 14 MB of heap 11 minutes after 6,000,000 logs. Its allocator costs ingest speed: the musl build took in logs at about 0.4 times the rate of the glibc one on the same 2 CPUs. 30,000 logs a second is still about 2.6 billion a day, more than a 2 to 4 GB machine has disk for, so it is left as follow-up work: a faster allocator is a dependency to choose with its own measurements.
- A 2 GB machine runs Davy at full ingest with over 1 GB left for the kernel's page cache, which the log search reads through. 1 GB would hold the musl build's peak, without room for the cache.

### Machine-readable output

- `davy version` prints the version, the database schema version and the build: the target triple and profile, which `build.rs` hands over from cargo, and whether the web UI is in the binary. `--json` prints them as `{"version","schema","build":{"target","profile","ui"}}`, for a script that checks what runs before a restore or an upgrade. `davy --version` stays, the version alone. No commit hash: a build from the source archive has no git, and the version names the release.
- `davy backup --json` prints the summary of what it wrote as one JSON object: the fields of `last-backup.json`, which `davy doctor` reads (`at_ms`, `davy_version`, `schema`, `files`, `bytes`, `written`, `to`), and what only the run knows: `seconds`, `pause_ms`, `left_out_not_files`, `left_out_long_names`, and the `note` that the file holds the server's secrets, which the text summary ends with too. With `-`, stdout carries the backup, so the JSON goes to stderr. `davy backup verify` and `davy restore` print text only: a script checks their exit code.

### Rejected

- **A health endpoint that checks the disk's free space, the queue's depth or the cold store.** Each is a state a running server handles, and a supervisor that restarts on it makes things worse. `davy doctor` checks them.
- **A health endpoint with the version or the uptime.** It answers without a credential, and the version tells an attacker which advisories apply. `davy version --json` gives it to someone on the host.
- **Health checks that send a job through the writer's queue.** They would test the real path, but a full queue would fail them under load, and they would cost a queue slot each.
- **Writing the descriptor code ourselves.** `FromRawFd` is `unsafe`. `sd-notify`'s `listen_fds` returns raw descriptors too. The `systemd` crate links `libsystemd`, which a static musl binary cannot. `tokio-listener` does far more than one socket.
- **Reading `Forwarded` too, or instead.** See above. `X-Real-IP` likewise: one value that whoever came first wrote.
- **Taking the leftmost `X-Forwarded-For` address.** That is the one the client writes.
- **Trusting loopback by default.** A host proxy on loopback is common, but so is a tunnel or a container network that puts the world on it, and a default that trusts it would let anyone behind such a setup choose the address the logs show.
- **A limit per client address on sign-ins.** See above.
- **Setting `MALLOC_ARENA_MAX` in the image or the unit.** The image and the release binaries are musl, where it does nothing. For a glibc build it trades a quarter of the ingest rate for a quarter of the peak and keeps the memory it holds after a burst, see above, so the person chooses it.
- **A memory cap in Davy, or `MemoryMax=` in the unit.** No measurement showed growth to cap, and a cap the kernel enforces kills the server in the middle of a write instead of slowing ingest with `429`, which the bounded queues already do.

## Aggregations over logs

An agent asks "which service throws these timeouts", "which status codes did checkout answer since the deploy" or "which tenants fill the warnings". A search answers with 500 lines at most, and counting them by hand is wrong as soon as more match. `count_logs` and `davy logs --count` group the logs a search matches by one field and answer with the top values and their counts, over hot and cold days alike.

### The call

- `count_logs` takes three more inputs next to the filters of `search_logs`:
  - `by`: `level`, `service`, `pattern`, `project`, or `attributes.<path>` such as `attributes.res.statusCode`. Anything else is an error that names these. A path has at most 16 parts and 256 bytes; a longer one is an error that names both limits.
  - `top`: how many values to list, 1 to 100, default 10.
  - `per_bucket`: true to give each listed value its own buckets.
  - `top` and `per_bucket` without `by` are an error, not ignored.
- Without `by` it answers `{total, step, buckets, cold?}` as before, byte for byte. With `by` it adds:

```json
{"total": 1200, "step": "1h", "buckets": [["2026-12-01T10:00:00Z", 1200]],
 "by": "service",
 "groups": [{"value": "api", "count": 800}, {"value": "worker", "count": 300}],
 "other": 60, "missing": 40, "distinct": 4}
```

  - `groups`: the `top` values with the most logs, most first, ties by value. `value` is text: a level by its name, a project by its slug, a pattern by its id as `log_patterns` gives it, a service as sent, an attribute as below. With `per_bucket` each group has `buckets` like the top level's, only those with logs.
  - `other`: the matching logs with a value not listed. `missing`: those without the field, such as a log without `service` or without the attribute, or a pattern in a day written before patterns. `total` = the counts listed + `other` + `missing`.
  - `distinct`: how many values the logs had, `missing` aside.
  - `capped`, present only when the logs held more distinct values than Davy keeps (below): the most values a call keeps, 10,000, or 1,000 with `per_bucket`. `distinct` is absent then, and each group whose count may be higher has `up_to`, the most it can be.
  - `unscanned_to`, present only when the read stopped early (below), because the time budget ran out or the object store failed: from the window's start to there, logs may be missing from every number. `cold` says the same for the cold part, as before, and `cold.store_failed` is true when the store stopped it.
- `davy logs --count --by FIELD [--top N] [--per-bucket] [--json]` prints the same object with `--json`, and as text the line `1200 logs by service, 4 values` (`over 10000 values` when capped), one `value<TAB>count` line per group with ` (up to N)` after a bounded count, and `(other)` and `(missing)` lines. A value's control characters and bidirectional marks print as U+FFFD, as a log line's do, so a value cannot steer the terminal; `--json` keeps the value as sent. On stderr it prints one line: the cold note as `--count` prints it, and when the read stopped early, why, the time budget or the cold store, and up to when logs may be missing. `--by` needs `--count`, and `--top` and `--per-bucket` need `--by`.
- Access, recording and the ledger stay those of `count_logs`: a tool of level `read`, recorded in the search history for the savings view like any count, and like every read it leaves no ledger row. The call runs on the blocking pool of the MCP server like the other log reads.

### The fields

- `level`, `project`, `service` and `pattern` are columns of every log, and the four that tell logs apart in a way a person names.
- `attributes.<path>` reaches any attribute, the ones pino, OTLP and Sentry send. The path is split on dots. At each object the longest run of the remaining parts that is a key wins, so `attributes.http.status_code` finds the flat key `http.status_code` OpenTelemetry writes and the nested `{"http": {"status_code": ...}}` pino writes. The rest of the path is looked up in that key's value only: with both `{"a.b": {"x": 1}}` and `{"a": {"b": {"c": 2}}}`, `a.b.c` is missing. Going back to a shorter key would cost a lookup per way of splitting the path, which attributes built for it could make millions per log; this way an object costs at most one lookup per part, and the limit of 16 parts and 256 bytes keeps a call's cost per log small. A string is its value, a number or boolean its JSON text (`500`, `true`), an object or array its compact JSON, and `null` or an absent key counts as missing.
- A service or attribute value is cut at 200 characters, so values that share their first 200 count as one. A service longer than 65,530 bytes counts as missing, hot and cold: tantivy keeps no term longer than that, so a hot day has no value for it to count, and a cold day leaves it out to answer the same. Search still shows such a service in full.
- Not groupable: `message` (nearly every line is its own; `pattern` groups lines by shape), `trace_id` and `span_id` (one per request; search for one instead), `source` (one of four sender kinds, which no filter takes either) and `observed`.

### How it reads

- Hot days, one segment at a time. The query runs as for a count, and marks each matching document with its bucket, one byte per document of the segment. Buckets are at most 200, so a byte holds one, and a segment of 10 million documents takes 10 MB while it is read.
  - `level` and `project` are fast fields, read per marked document.
  - `service` and `pattern` are indexed, not fast. Davy walks the terms of the segment's field and each term's postings, block by block, and counts the marked documents, so it reads no stored document. A marked document no term named has no value.
  - `attributes.<path>` reads the stored document of each marked one, in document order, as a search reads a hit. It is the slow path and the one the budget can cut: Davy looks at the clock before each document.
- Cold days read the blocks a count reads. A block whose rows all match, lie in one bucket and share one value counts from its header, after its checksum, as a count does: always for `project`, as each file holds one project, and for `level` when the header's level set has one level. Any other block is decompressed and each matching row's value read from its column: the level and pattern columns, the service column, or the attributes column parsed as JSON. For an attribute Davy looks at the clock before each row, and stops inside the block when the budget is spent.
- Files in the object store are read through their stubs by range, as a search reads them.
- A day that changes tier during the read makes the pass start over, as a search does, so no log is counted twice or missed. The pass that starts over keeps the deadline of the first, so the call still takes at most one budget.

### Time budget

- One budget of 5 s for the whole call, the same as a search's cold budget, counted from the start of the call. The marking pass and the `level`, `project`, `service` and `pattern` passes of a hot day always finish: they read fast fields and postings, as a count does. Reading stored documents for an attribute, and reading cold blocks, stop when it is spent. An object store that fails stops the cold read the same way.
- When it stops, `total`, `buckets` and `groups` hold what was read, and `unscanned_to` is where the read stopped: the end of the hot day it stopped in, or the newest log of the cold block it stopped in or did not read. Days are read newest first, so every older day is unread. The day it stopped in is not read by time: a hot day goes in the order its logs were written, segment by segment, and a cold day block by block, so logs of that day newer than some it counted may be missing too. That is why `unscanned_to` names the end of that day or block, not the last log counted. A smaller window or a filter makes the answer whole.
- A count without `by` is unchanged: it never had a budget on hot days and has the cold one.

### Bounded memory, exact or said

- Davy keeps at most 10,000 distinct values per call, 1,000 with `per_bucket`, each with up to 200 counts. Past that, it drops the half with the fewest logs, and a value seen again starts at the highest count dropped, as the Space-Saving algorithm does: no value with more logs than that floor is ever missed, and a value's count stays between the logs it was seen with since it last came in and that plus the floor. `count` is the lower end, logs Davy saw with the value; `up_to` the upper end. Groups rank by `count`, ties by value, as below the cap: ranking by `up_to` would put a value seen 3 times after it came back above one seen 4,000 times. The answer then has `capped`.
- With fewer distinct values than the cap and no cut, every number is exact, `other` and `missing` included.
- The marks of one segment, the values kept and one decompressed cold block are all a call holds; nothing grows with the window or the number of logs.

### Measured

`bench/log-aggregations.sh` writes 4,000,000 pino-shaped logs over the last 96 hours in 4 projects (`examples/fill_logs.rs`, 767 MB in five daily indexes), then times `count_logs` over MCP on the window from 72 h to 48 h ago, which holds 1,000,000 logs across two days. Each case runs once ("first"), then 5 times. The hot run reads every day from its index. Then a server with `--hot-days 1` turns the older days cold (18 s, 76 MB of cold files) and the same cases read them. Measured on 2026-12-01 on an M2 Max (Mac14,5, 12 cores), release build, load average 8 to 10 from other work. Times are the median of the 5 runs, in ms:

| case | matched | hot | cold |
|---|---|---|---|
| no `by` | 1,000,000 | 7.4 | 160 |
| `by` level | 1,000,000 | 27 | 173 |
| `by` project | 1,000,000 | 26 | 184 |
| `by` service | 1,000,000 | 14 | 182 |
| `by` pattern | 1,000,000 | 14 | 163 |
| `by` service, level warn | 100,472 | 15 | 151 |
| `by` service, text `timeout` | 30,292 | 4.6 | 810 |
| `by` service, `per_bucket` | 1,000,000 | 14 | 173 |
| `by` attributes.res.statusCode | 1,000,000 | 3,252 | 1,006 |
| `by` attributes.res.statusCode, level error | 30,287 | 256 | 184 |
| `by` attributes.user, level info, text `cache` | 200,090 | 929 | 1,849 |

- The fields read from fast fields and postings cost 2 to 4 times a count without `by` on hot days, and about the same on cold days, where decompressing the blocks dominates. Every one of these answers was whole and exact.
- The attribute read is the slow path the budget is for: on hot days about 3.3 µs per matching log, so a hot window with more than about 1.5 million matching logs on this machine runs out of the 5 s and answers with `unscanned_to`. A filter shrinks it by the same factor: 256 ms for the errors alone. Cold days read the attributes column without the rest of the document and took a third of the hot time.
- `attributes.user` holds 50,000 values in this data, so the answer had `capped` with the top counts as lower bounds. The text filter is slower cold, as for a search, because every message block of the window is decompressed.
- The first call of a case took up to 3 times the median on the hot cases that take under 30 ms (22 ms against 7.4 for the count), and within 1.03 times on the others. The capped case spread most under the load, from 600 to 2,600 ms.

### Rejected

- **A tool of its own, `aggregate_logs`.** One more tool to choose between, with the same filters and an answer that holds a count's. `count_logs` without `by` answers as before, so callers that know it keep working.
- **tantivy's terms aggregation.** It reads fast fields only, and `service` and the attributes are not fast fields; making them fast would grow every index and still not cover the days written before. Its top values across segments are approximate without a bound it reports.
- **Values of attributes from the inverted index.** The attributes field is tokenized and lowercased, so `/api/orders` is indexed as words, not as the value.
- **Grouping by two fields at once.** The values multiply, and two calls with a filter answer the question. Left for later, with sums and percentiles of a numeric attribute.
- **Exact counts for any number of values.** An id-like attribute has millions, and the memory would grow with them.

## Traces

An agent that reads an error asks what the request did before it failed: which calls it made, which one was slow, which one threw. Logs answer part of it through `trace_id`. Spans answer all of it. The SDKs Davy already takes errors from send spans too, and Davy answers them today with a 24 h rate limit (`86400:transaction;span;...` in `src/http.rs`), so they stay on the client. This milestone stores spans from Sentry SDKs and OpenTelemetry exporters, links them to errors and logs, and gives agents three tools over them. It is not an APM product: no service map, no dashboards, no flame graphs.

### What an operator gets

- `tracesSampleRate` in a Sentry SDK, or an OTLP trace exporter pointed at `/v1/traces`, and spans land in Davy with the same key as errors and logs.
- `issue_context` shows the trace of the latest event: the root, the span that threw and its ancestors, and the slowest spans.
- `get_trace`, `search_spans` and `span_stats` over MCP, and `davy trace` and `davy traces` on the CLI.
- A waterfall page for one trace in the web UI, linked from an event and from a log line.
- Retention, usage, quotas, spike protection, cold files and backups for spans, as logs have them.
- Spans never cost an error or a log: they have their own memory, queue, writer and disk floor, and they give way first.

### Wire protocol

| Source | Route | Auth | Body | Success |
|---|---|---|---|---|
| Sentry `transaction` item | the existing envelope route | the existing Sentry key rules | one transaction event (JSON) | the existing `200 {"id":...}` |
| Sentry `span` item, v2 container | the existing envelope route | the same | `{"version":2,"ingest_settings":{...},"items":[...]}` with `content_type: application/vnd.sentry.items.span.v2+json` | the same |
| Sentry `span` item, one span | the existing envelope route | the same | one span object in the shape of the JavaScript SDK's `SpanJSON`, as the browser SDK sends standalone INP and CLS spans | the same |
| OTLP/HTTP traces | `POST /v1/traces` | `Authorization: Bearer <public_key>` | protobuf (`application/x-protobuf`) or JSON (`application/json`) | `200`, `ExportTraceServiceResponse` in the request's encoding |

- `/v1/traces` mirrors `/v1/logs` (`src/http/logs.rs`): the same bearer rule, the same `Content-Encoding` handling and body caps, `415` for another content type, `400` with a `google.rpc.Status` for a body that does not decode, `429` with `RESOURCE_EXHAUSTED` when refused. When Davy drops spans of a request for a fault of the request (`davy_invalid`, `davy_too_large`, `davy_out_of_window`) it still answers `200` and fills `partial_success.rejected_spans` with the count and a reason in `error_message`, as the OTLP spec asks. Spans the keep rate drops are left out of it: they are dropped by the operator's choice, not by a fault, and OTel SDKs and the Collector log a warning for every response with `rejected_spans`, which at a keep rate of 0.1 would be every batch.
- `/v1/traces` goes into the trust boundaries table of `docs/architecture.md` next to `/v1/logs`.
- `opentelemetry-proto` gains the `trace` feature. No new crate.
- `Disposition` gains `StoreSpans`. `ItemKind::Transaction` and `ItemKind::Span` move from `Drop` to it.
- `Item` gains `content_type`, read from the item header. A `span` item with the v2 content type is a container. Any other `span` item is one span object.
- `RawHeader` in `src/envelope.rs` gains `trace`, the dynamic sampling context of the envelope header. Its `sample_rate` is the rate the trace was sampled at, for a `transaction` item and for spans alike; span envelopes must carry it.
- `RATE` is `86400:replay;profile;profile_chunk:organization` since the routes opened in step 14: transactions and spans left it, as Davy takes them. 0.5.3 and older sent the old one, which names them, so an SDK that heard it keeps dropping spans for up to 24 h after the upgrade, or until the app restarts.
- Who sends what, checked on 2026-12-02. sentry-javascript 10 sends `transaction` items by default and v2 span items with `traceLifecycle: 'stream'`; its 11 line makes streaming the default. sentry-python 2.x sends `transaction` by default and streams with `trace_lifecycle="stream"`, documented from 2.62.0 and a top-level option from 2.66.0; 3.0, out now, streams by default. sentry-rust sends only `transaction`. The browser SDK sends single `span` items. So Davy needs all three Sentry shapes from the first release.

### Data shape

```rust
pub struct Span {
    pub project_id: i64,
    pub trace_id: [u8; 16],      // never all zeros
    pub span_id: [u8; 8],        // never all zeros
    pub parent_span_id: Option<[u8; 8]>,
    pub end: i64,                // unix nanoseconds
    pub duration: u64,           // nanoseconds, end minus start
    pub name: String,            // at most 1,024 bytes
    pub op: Option<String>,      // Sentry op, such as db.query; none from OTLP
    pub service: Option<String>, // none from Sentry SDKs
    pub kind: SpanKind,          // Unspecified | Internal | Server | Client | Producer | Consumer
    pub status: SpanStatus,      // Unset | Ok | Error, stored as 0..=2
    pub segment: bool,           // the root of a service's part of the trace
    pub source: SpanSource,      // Transaction | SpanV1 | SpanV2 | Otlp
    pub attributes: Vec<(String, AttrValue)>, // string, integer, float, bool or an array of them
    pub resource: Option<Box<ResourceAttrs>>, // a segment's OTLP resource attributes, shared
}
```

- `resource` holds the attributes of its OTLP resource an OTLP segment keeps, as `resource.<k>`, and is None on every other span. They are read once per resource into one `Arc` the segments of that resource share, and each segment marks which of them it keeps, so a batch of 10,000 segments under one resource holds the resource once. A `ResourceSpans` whose resource reads the same as the one before, bit for bit, shares that `Arc` too, so a Collector batch that repeats one resource per `ResourceSpans` holds it once. `Span::all_attributes` lists a span's own attributes and then these, each as `(&str, &AttrValue)`, so a reader goes through one list. `traces::heap(span)` leaves the shared resource out; a `Batch` counts it once (below, "Memory").

- One shape for every source, as logs have one `LogRecord`. Each source is an adapter from bytes to spans, a pure function tested on captured fixtures.
- Adapters parse straight into typed structs, never into a `serde_json::Value` tree, so a span costs its strings and a fixed part (below, "Memory"). The Sentry adapters check an item is JSON once, nested at most 127 levels as serde_json reads a `Value`, with a scanner of their own (`src/traces/raw.rs`), then read each field they keep from a borrowed slice of the item. serde_json's `raw_value` feature would give the same slices, but it makes every `Value` parse in Davy treat its private key as a nested document, which the 0.1.0 pentest found and `307b566` turned off, so it stays off. A field a span or transaction holds twice is read from the first.
- The OTLP adapter (`src/traces/otlp.rs`) decodes the request whole with `opentelemetry-proto`, as the logs adapter does, once a walk has priced it without decoding (below, "Memory"). It then moves each span's strings out of the request into the span instead of copying them.
- `segment` is what Sentry calls a segment and OTel a local root: the span a service starts when a request reaches it. Most questions ("which endpoint is slow") are about segments, so stats default to them.
- Ids are kept as bytes in flight and written as lowercase hex, the form every SDK, log line and error event already uses.
- The start is `end - duration`. Davy keys spans by their end because a span is sent when it ends (below, "Storage").

### Field mapping

| Span field | Sentry `transaction` | Sentry single `span` | Sentry v2 span | OTLP span |
|---|---|---|---|---|
| `trace_id` | `contexts.trace.trace_id`, the same for children | `trace_id` | `trace_id` | `trace_id` (bytes; hex in JSON) |
| `span_id` | `contexts.trace.span_id`; child `span_id` | `span_id` | `span_id` | `span_id` |
| `parent_span_id` | `contexts.trace.parent_span_id`; child `parent_span_id` | `parent_span_id` | `parent_span_id` | `parent_span_id`, none when empty |
| `end` | `timestamp`; child `timestamp` | `timestamp` | `end_timestamp` | `end_time_unix_nano` |
| `duration` | `timestamp` minus `start_timestamp` | `timestamp` minus `start_timestamp` | `end_timestamp` minus `start_timestamp` | end minus `start_time_unix_nano` |
| `name` | `transaction` (root); child `description`, else `op` | `description`, else `op` | `name` | `name` |
| `op` | `contexts.trace.op`; child `op` | `op` | attribute `sentry.op` | none |
| `service` | none | none | none | resource `service.name` |
| `kind` | `data["otel.kind"]`, else Unspecified | `data["otel.kind"]`, else Unspecified | attribute `otel.kind`, else Unspecified | `kind` |
| `status` | `ok` is Ok; absent, `unknown` and `cancelled` are Unset; any other is Error | the same | `ok` is Ok, `error` is Error, another value as in the other columns (the field is required; absent is Unset) | `status.code` 0, 1, 2 |
| `segment` | true for the root, false for children | `is_segment`, else true when `segment_id` equals `span_id` | `is_segment` (required; absent is false) | no parent, or a remote parent by `flags` bits 8 and 9; without those bits, kind Server or Consumer |
| attributes | `contexts.trace.data`, child `data`, `tags` and child `tags` as `tags.<k>`, `measurements` as `measurements.<k>` (value), `transaction_info.source` as `sentry.source`, `origin` as `sentry.origin`, the raw status as `sentry.status` | `data`, `tags` as `tags.<k>`, `measurements` as `measurements.<k>`, `origin` as `sentry.origin`, `segment_id` as `sentry.segment.id`, `exclusive_time` as `sentry.exclusive_time`, the raw status as `sentry.status` | every attribute's `value`, type dropped, `unit` as `<k>.unit` when set, the raw status as `sentry.status` | span attributes; scope name, cut at 8 KiB, as `otel.scope.name`; `status.message` as `otel.status_message`; `events` and `links` as arrays of JSON text (below); `dropped_attributes_count`, `dropped_events_count` and `dropped_links_count` as `otel.dropped_attributes_count` and the like, when non-zero |
| release, environment | event `release` and `environment` as `sentry.release` and `sentry.environment` on every span | `data["sentry.release"]` and `data["sentry.environment"]` | attributes `sentry.release` and `sentry.environment` | resource `service.version` as `sentry.release`, `deployment.environment.name` (or the older `deployment.environment`) as `sentry.environment`, on every span |
| sample rate | `sample_rate` of the envelope header `trace` as `sentry.sample_rate` | the same | the same | the `th` value of `tracestate` as `sentry.sample_rate` |

- Event-level fields of a transaction (`user`, `tags`, `request`, `contexts` other than `trace`, `sdk`) go on its root span only, so a transaction of 500 spans does not copy them 500 times. `user.id`, `user.email` and `user.username` become `user.id`, `user.email` and `user.name`, `user.ip_address` becomes `client.address`, `request.url` becomes `url.full`, `request.method` becomes `http.request.method`, `sdk.name` and `sdk.version` become `sentry.sdk.name` and `sentry.sdk.version`. Every other context becomes `<context>.<field>` (`os.name`, `runtime.version`); a field that is an object is kept as JSON text. Other fields of `user`, `request` and `sdk` are left out: the ones above are what a search on a trace needs, and the error events of the same request keep the rest.
- The children of a transaction are spans in the single `span` shape and map as that column does, except that they take the trace id, release and environment of the root and are never segments.
- `tags` is an object, or an array of `[key, value]` pairs as older SDKs send an event's tags; both become `tags.<k>`. A pair without a string key, and pairs past 128, are counted in `davy.dropped_attributes`. sentry-python sets `tags` on child spans as well as on the event, so both are read.
- Sentry span links (`links` of a single or v2 span, `contexts.trace.links` of a transaction) are not read in this milestone. The browser SDK's link to the previous trace is the main one sent, and following links to other traces is out of scope (below); OTLP links are kept because they come in the span itself.
- A parent id that is not 16 hex digits, or all zeros, is read as no parent: the span is kept, as a root of its own, rather than dropped for a field that only places it in the tree.
- OTLP resource attributes other than the three above go on the request's segment spans only, as `resource.<k>`, for the same reason: a resource is sent once per batch, not once per span. A span whose segment came in another request has none, so a search on `resource.host.name` finds segments; the service and release, on every span, cover the usual filters. They are read once per resource and reduced to what a segment with no attributes of its own keeps: the first value of a key, at most 128 of them and 64 KiB together, each string cut to just over 8 KiB. A key that is empty or that `resource.` would take over 1,024 bytes is not kept, nor is an empty value. An array too heavy to be built is no value: a later value of its key is still read, and each segment counts it as dropped unless the segment has the key itself. The reduced list is held once and shared by the segments of the resource (above, "Data shape"), and each segment takes it after its own attributes, in order: a key the span has itself keeps the span's value, and those past the span's 128 attributes or 64 KiB are dropped. When the resource alone fits the limits and sends no key twice, that is exactly what putting its attributes one by one after the span's own would keep. Otherwise a segment may keep less than that, never more and never past the limits: what the resource alone drops is dropped for every segment, and a key's first value decides, so a later value of the key is not read when the first does not fit beside the span's own attributes. `src/traces/resource_tests.rs` checks both rules against put order on random resources. What a segment does not keep is counted in its `davy.dropped_attributes`. `service.name` is cut the same way to just over 1,024 bytes, and `service.version` and the environment to just over 8 KiB, before any span copies them; the limits then cut them and mark the span as for any value.
- An OTLP event is kept in `events` as the JSON text `{"name":…,"time_unix_nano":…,"attributes":{…}}`, a link in `links` as `{"trace_id":…,"span_id":…,"trace_state":…,"flags":…,"attributes":{…}}`, ids in lowercase hex, `trace_state` only when set and `flags` (the W3C trace flags and the remote bits) only when non-zero. Either gets `"dropped_attributes_count"` when it is non-zero. They are JSON text because an attribute holds a scalar or an array of scalars, and both are small objects a query reads whole. The attributes inside are written as JSON values, an array or a key-value list nested as they came.
- An OTLP attribute value is a string, bool, integer or double as itself, bytes as base64 text, an array of those as an array, and any other array or a key-value list as its JSON text. A double JSON cannot hold (NaN, infinity), a string index (`string_value_strindex`, which only profiles use) and an empty value are no value: the attribute is left out, and written as `null` inside JSON text.
- Sentry timestamps are RFC 3339 strings or float seconds. Both go through one function, rounded to the microsecond, as for logs: an f64 holds no reliable nanoseconds of a seconds value.
- The trace statuses Sentry knows other than `ok`, `unknown` and `cancelled` (`internal_error`, `deadline_exceeded`, `not_found` and the others of the gRPC set) count as Error. `unknown` says nothing went wrong and `cancelled` is mostly a client that went away, so both are Unset, as OTel's own mapping does. Every one keeps its name in `sentry.status`, so `attributes.sentry\.status:cancelled` still finds them.
- A v2 container without `version` is read as version 2, as `version` is only a SHOULD and the content type already says it. `ingest_settings` is read and ignored: Davy infers no IP or user agent for spans.
- The unit tests of step 2 build each shape once with every field of its column set, and once with only the required ones, so every row of the table has a test in both directions. They are written inline, as a captured fixture never sets every field; the captured fixtures (below, "Tested end to end") check that what SDKs send parses whole.
- An OTLP event named `exception` keeps its `exception.type`, `exception.message` and `exception.stacktrace` in the span's `events`. It does not become an issue in this milestone (out of scope).
- Server-side scrubbing ("Server-side data scrubbing") runs on span names, ops and attributes with the project's rules, as on log attributes. `Policy::spans` and `Policy::unmetered` (`src/scrub/span.rs`) class each dotted key, as an event's JSON walk does not apply to a flat list of attributes: `user.*` and the older `enduser.*` are classed as an event's `user` fields are, so their `id` and `name` are personal while a `user.hash`, an `enduser.pseudo.id` and roles, which the conventions give for a pseudonym and a role, are not; `client.address`, `user_agent.original` and the older `http.client_ip` and `http.user_agent` are personal; and the release, environment, segment id and SDK version are structural. A span's own attributes, name, op, service and the release and environment it copies from its resource are scrubbed span by span, in place, after the adapter. The `resource.<k>` attributes its segments share are scrubbed once per resource, inside `otlp::parse`: it takes a hook that gets each value with its `resource.<k>` key before the resource is shared, and the limits are applied again after it. The same hook gets an OTLP event's name and each value of the attributes of its events and links, keyed by the dotted path of the keys above it in a key-value list, before they are written as the JSON text `events` and `links` keep: the patterns would break that text, so `Policy::spans` skips those two keys. Ingest passes `Policy::unmetered` with the project's rules there; `otlp::keep` leaves values as they are, for callers without a project. Both are scrubbed unmetered, as they are cut to the limits again after it and the batch weighs them then.

### Limits

- 10,000 spans per request across all items; more is `413`. The same as `MAX_RECORDS` for logs. The OTLP price walk counts spans and refuses a request of more before it is decoded (below, "Memory"), counting each of them as `davy_too_large`. An envelope counts the spans of its items as it parses them, those dropped included, and once they pass 10,000 it stops and refuses all its spans as `davy_too_large`. Its other items are taken, so it answers `413` only when it held spans alone.
- 1,000 child spans per transaction, the Sentry SDK default. Children past it are dropped and counted as `davy_too_large`. A transaction whose root is invalid is dropped with its children, all counted as `davy_invalid`; an invalid child is dropped alone.
- A v2 container holds at most 1,000 spans, as the protocol says; more is dropped whole as `davy_invalid`, and so is a container that is not JSON, whose `items` is absent or not an array or whose `version` is not 2, counted as its spans, or as 1 when it has none or is not JSON. Its spans are counted before any is read, so a container that is dropped never builds one. An invalid span inside a container is dropped alone. The protocol also says one trace per container. Davy keeps a container that mixes traces, span by span: each span carries its own trace id, and dropping them would lose spans for no gain.
- Item size. A `transaction` item stays at 1 MiB (`MAX_ITEM`). A v2 span container may be up to 10 MiB (more is dropped unread and counted as one `davy_too_large`), because the SDK's span buffer flushes at 5 MB and may reach 10 MB. The request caps (20 MiB compressed, 64 MiB decompressed) still apply.
- A span name at most 1,024 bytes, cut on a char boundary. At most 128 attributes, 128 events and 128 links per span, the OTel SDK defaults; the rest are dropped and counted in `davy.dropped_attributes` and the like. An attribute string is cut at 8 KiB and the span gets `davy.truncated: true`. Attributes of one span together at most 64 KiB, the same as a log message: a key and a string weigh their bytes, a number or a bool 8, an array the sum of its items with each item at least 8, so that an array of empty strings is not free, and the span's `events` and `links` count too. An attribute that would go past it is dropped and counted in `davy.dropped_attributes`. A Sentry array stops being kept as soon as it weighs more than the span's attributes have left, into room taken once for the items that can fit, and a key the span has already is not read again, so the span being built and the array beside it never hold more than one span's worth. An array that holds objects, arrays or nulls is kept as JSON text, cut as a string is, an event or link in `davy.dropped_events` or `davy.dropped_links`. `davy.truncated` marks only a value that was cut and kept, not one cut and then dropped. When a source sends a key twice, or two of its fields map to one key, the first value is kept. Davy's own `davy.*` marks are added past the limits, and each replaces any value of its key.
- An attribute key that is empty or over 1,024 bytes is dropped and counted in `davy.dropped_attributes`. So are the keys Davy writes itself: a client's `events` or `links` attribute, which would read as an OTLP span's lists, any `davy.*` key, and a `sentry.sample_rate` that is not a number in (0, 1], which would read as the rate the span was sampled at. A rate that is kept is stored as a float, as Davy writes it.
- A Sentry string with escapes is unescaped only until it is longer than 8 KiB, the most any field keeps, so a string of megabytes of `\n` costs a kept string, not its length. A lone surrogate escape (`\ud83d`), which JSON allows and UTF-8 cannot hold, becomes U+FFFD, so the key or value is kept.
- An envelope item header whose `content_type` is not a string is read as having none, and the item goes on. An envelope `sample_rate` of 0 is no rate: a trace sampled at 0 sends nothing, so 0 is a broken header, not a rate.
- The OTLP `th` value is lowercase hex, as the OpenTelemetry sampling spec says; one with an uppercase digit gives no rate and the span is kept. The rate is `(2^56 - th) / 2^56`, found from the integer difference, so the largest threshold, `ffffffffffffff`, gives 2^-56 and never 0.
- A span with a trace or span id that is not 32 or 16 hex digits, or all zeros, or that ends before it starts, is dropped as `davy_invalid`.
- A span that ends before its project's retention or more than 24 h in the future is dropped as `davy_out_of_window`, before it is scrubbed or queued, so the writer never opens a day far off. For now the window is the last 30 days for every project (`WINDOW` in `src/http/traces.rs`): step 9 left it there, as following each project's retention needs the quota gate's cached settings to carry it and reload on a retention change. That is correct, only wasteful: a span older than a shorter retention lands on a day the next trace retention pass cuts it from, as a span that reaches a swept day is cut again. Davy does not re-stamp spans as it re-stamps logs from the future: moving one span breaks the tree it belongs to.
- A duration over 7 days is kept and marked `davy.long_span: true`. Long spans happen (a job, a stuck request) and should be found, not dropped.

### Memory

Spans must never take memory errors and logs need. Today every request shares one body budget of 256 MiB (`body::MEMORY`), and a JSON item holds twice its tree against it (`src/http.rs`). Ten 10 MiB v2 containers in flight, parsed that way, would take most of it, and error envelopes would get `429`.

- **A span budget of its own, 64 MiB** (`body::SPAN_MEMORY`). Everything span parsing builds takes from it: the typed spans, their strings, and the spans waiting for the trace queue. When it is short, `/v1/traces` answers `429` and an envelope's spans are dropped as `davy_busy`; the rest of the envelope goes on.
- An `/v1/traces` body is read and decoded under the shared budget, as every route's body is, so a client that sends its body slowly holds none of the span budget. The span budget is charged once the body is whole, and the body goes back to the shared budget once its spans are out. A body too large to read, decode or walk is refused before its spans are counted, so it counts as one `davy_too_large` request; one walked and priced past the span budget counts its spans.
- An envelope is read under the shared budget, as every envelope is, because its items are known only once it is split. The bytes of its span items then move to the span budget, and the shared budget gets them back. So a span envelope holds the shared budget only while it is read and split. The items are copied into the span budget, charged their bytes and `charge(len)`, and the envelope's body is dropped before they are parsed (`traces::split` in `src/http/traces.rs`); each copy goes back once its spans are out. Davy refuses spans for want of disk or of span budget before it parses them, so it does not know how many such an item held: it counts it as one span, and one transaction too when it is a `transaction` item.
- **The charge, measured.** A request whose span items hold `len` bytes is charged `charge(len) = 3 × len + 1 MiB` (`CHARGE` and `FIXED` in `src/traces/mod.rs`) before they are parsed, beyond the bytes themselves. `tests/span_heap` measures the peak heap of each adapter with a counting allocator. What SDKs send peaks at 1.8 times its bytes for a container of 1,000 spans the Node SDK streamed (many short attributes, the costliest shape per byte), at 1.06 times for a 9.5 MB container of 1,000 spans with long attributes, and at up to 2.8 times for a small item (409 bytes of browser span peak at 1,150), which the fixed part covers. The estimate of 1.3 times held for long attributes only.
- **Held to the charge.** A `Batch` is given the charge less a scratch reserve of 512 KiB (`SCRATCH`), the span being built and an array being read. It weighs each span it keeps, and once full it drops the rest as `davy_too_large`. So input built to cost more than its bytes (128 attributes of one digit, arrays of zeros or of empty strings, nested arrays, escaped strings, a name of 4 MiB of escapes after 999 small spans, 10,000 contexts, arrays heavier than the weight a span has left and keys sent again) is held to the charge; `tests/span_heap` checks it on each such shape, and the `sentry_spans` fuzz target counts what each input really allocates and checks the peak never passes the charge, nor the heap of the batch it builds by more than the scratch one span takes (the smaller of `SCRATCH` and 16 KiB plus 16 bytes per input byte), and that what the batch holds once parsed is no more than `Batch::heap`. Its seeds go up to 1 MiB and it reads inputs that long, so the check bites past the fixed 1 MiB. What SDKs send is not dropped this way: `tests/span_heap` keeps every span of the captured fixtures, of 1,000 spans of long or short attributes, of 10,000 of the OTel SDK's, and of Collector batches up to 4,096 `ResourceSpans` of two spans under a Kubernetes resource each.
- **OTLP is charged what it decodes to.** The charge above was measured on JSON. Protobuf packs a short attribute about 4 times tighter, so a protobuf request of 1,000 spans from the OTel SDK, charged on its bytes, dropped 147 of them. An OTLP request is therefore priced before it is decoded (`otlp::price` in `src/traces/otlp/cost.rs`). The span budget is first charged `charge(len)` of its bytes, which covers the walk that prices it. The walk reads the body once and gives `decoded`, the heap the decoded request takes, which stays until the last span is moved out of it, and `room`, what its spans may add beyond the strings they move out. `parse` takes that price, so the body is walked once. The request is charged `decoded + 1 MiB + room` (`Price::charge`), where `room` is the larger of two span slots per span (`PER_SPAN`; a bare span under the resource and scope the OTel JS SDK sends takes about two, and `tests/span_heap` keeps every span of the shapes below with it) and what `charge(len)` leaves beside the rest, so it is never charged less than its bytes would be.
- **What the walk counts.** A list is priced at the room a `Vec` grown one entry at a time keeps, the next power of two of its length, plus the one growth that holds the most at once: the old room of the largest list beside its new one, or the copy prost reads the longest string through. Only one list grows at a time, because an entry is pushed once it is whole. prost merges every occurrence of a message field into the one it holds, a resource or a value sent again and again included, so a list inside it grows across occurrences: the walk counts a list by the message it ends up in, not by the occurrence that sent it, and `tests/span_heap` checks lists sent four entries at a time. The walk counts spans and refuses a request of more than 10,000 before anything is decoded. Protobuf is walked by its tags, as for OTLP logs. JSON is walked by its field names and priced at what serde builds from it: the messages, the scratch `serde_json` unescapes a string into, and the buffers of an `AnyValue`. `opentelemetry-proto` reads an `AnyValue` through `#[serde(flatten)]`, which first copies the object into a buffer of its own, and an `AnyValue` nested inside it copies its part once more for each level, so the walk counts each value once per `AnyValue` around it. The first buffer grows one entry at a time, keys and lists serde does not know included, so while it grows its old room sits beside its new one; the walk adds that too. Those buffers go once the attribute is built, so the walk adds the largest of one attribute. A field the decoder does not read is skipped without being built; a string it does read is unescaped into a scratch buffer that grows by doubling, which `charge(len)` covers.
- **Room given back.** As each span is moved out of the decoded request, the batch is given back the heap its strings and lists held there, so a span is weighed against the room only for what it adds. Once not even a bare span fits, the rest of the request is counted as `davy_too_large` without being built. The resource is read once per `ResourceSpans` and cut as it is read ("Field mapping"), so a huge `service.version` is copied to each span at just over 8 KiB, not whole. The attributes its segments share are charged to the batch once, with the first segment that keeps them, and each segment then pays only its slot and a box. The batch is given back the decoded heap of the resource's attribute list as it is read, as it is for a span's, so a batch of many resources has room for each one's shared copy; a resource the same as the one before shares its `Arc` and is charged nothing more.
- **Many resources of one span each do not fit.** A request's `ResourceSpans` each hold a resource, and one span under each is charged for that resource's decoded list, its shared copy and the span. With the 35 attributes a Node service on Kubernetes sends, 8,192 `ResourceSpans` of one span each, 14.3 MiB of protobuf, are charged about 80 MiB in protobuf and 86 MiB in JSON, past the 64 MiB budget, so the request is refused whole as too large (`413`; `tests/span_heap` checks the charge). That is accepted: those are 8,192 distinct resources, each about 1.4 KiB on the wire and 5 KiB once read, one per span, so about 11 MiB of the 14.3 MiB are resources. A Collector batches by resource, so its requests hold a few `ResourceSpans` of many spans each, and the same 8,192 spans under 4,096 resources of two each are charged 50.3 MiB and kept. A sender that does build such a request can split it, which a `413` tells it to do.
- The generic price of a JSON body (`heap::json`) is not used: it counts every object as a tree that stays, about 50 times the bytes of what SDKs send, so a request of 1.5 MB would be refused. A message sent as a JSON array, which serde reads by field order, is refused with `400`: no SDK sends one, and the walk does not price it.
- Measured with `tests/span_heap` on an M2 Max (charged, then peak; the charges with two span slots a span, a debug build, on 2026-12-04): 1,000 OTel SDK spans of 20 short attributes, 0.50 MiB of protobuf, 4.8 MiB and 2.5 MiB, all kept; the same as 1.35 MiB of JSON, 5.1 MiB and 2.5 MiB. 10,000 of them, the most a request holds, as a Collector batches them: 5.0 MiB of protobuf, 41.5 MiB and 26.9 MiB, and 13.5 MiB of JSON, 41.7 MiB and 26.8 MiB, so a full request fits the 64 MiB budget, which the test checks. 10,000 bare spans, 17.7 MiB and 10.6 MiB. A Collector batch of server spans under the 34 attributes a Node service on Kubernetes sends as its resource keeps every span, whether each span is a segment or every tenth is: 8,192 segments without attributes of their own, 0.7 MiB of protobuf, 12.6 MiB and 5.2 MiB; 10,000 spans with 9 HTTP attributes each, 4.0 MiB of protobuf, 31.2 MiB and 18.2 MiB, and 9.4 MiB of JSON, 31.3 MiB and 18.2 MiB. 1,000 spans with long attributes, 8.4 MiB of protobuf, 26.3 MiB and 9.5 MiB, and 9.0 MiB of JSON, 28.0 MiB and 9.5 MiB. The captured fixtures are charged about 1.0 MiB each. The costly shapes of the Sentry test, built as OTLP in both encodings, stay under their charge; the costliest per byte, 150 spans that each hold 700 key-value lists of nested empty arrays, are 2.1 MiB of protobuf charged 58.9 MiB, with a peak of 56.9 MiB. A resource of 128 attributes of 400 bytes over 10,000 segments keeps all of them, 17.6 MiB and 8.8 MiB, as they share it. Collector batches of `ResourceSpans` under that resource with its own pod address, each with segments of 9 HTTP attributes, keep every span: 1,000 of one span, 1.7 MiB of protobuf, 10.6 MiB and 8.0 MiB, and 3.4 MiB of JSON, 11.3 MiB and 7.9 MiB; 500 of two spans, 7.0 MiB and 4.6 MiB; 4,096 of two spans, 8.8 MiB of protobuf, 50.3 MiB and 38.0 MiB, and 18.0 MiB of JSON, 55.0 MiB and 37.7 MiB. A `service.version` and a scope name of 4 MiB each over 3,000 spans keep 991 of them in protobuf and 869 in JSON, each with both cut to 8 KiB, and drop the rest as `davy_too_large`. Lists sent four entries at a time, which prost merges into one, and keys, lists and objects serde does not know inside an `AnyValue` stay under their charge: a key-value list of 262,148 entries sent so is 0.6 MiB of protobuf charged 49.0 MiB, with a peak of 48.0 MiB.
- The `otlp_spans` fuzz target counts what each input really allocates, in both encodings, and checks that the walk peaks within `charge(len)`, the parse within the price's charge and within `decoded` plus the heap of the batch it builds plus the scratch one span takes (as for `sentry_spans` above), and that what the batch holds once parsed is no more than `Batch::heap`. Its seeds include Collector batches of hundreds of Kubernetes resources and spans of long arrays, up to 1 MiB.
- So a full 10 MiB container takes about 41 MiB of the 64 MiB span budget while it is parsed, its bytes included, and two at once take more than the budget: the second is refused, as the budget never waits. That is the price of a bound that holds for any input, and it does not refuse spans at the rate the SDKs flush. `examples/span_flush.rs` sends containers of 1,000 spans to the envelope route of the router with traces on, called in the process so a body arrives at once, while a thread empties the trace queue. Paced as app processes flush, each sender one container a second at its own offset, 32 senders at once (32,000 spans a second) had none refused at 1 MB or at the 5 MB the SDK flushes at, the slowest answer 48 ms at 5 MB. At 10 MiB, the most an item may hold, 8 senders had 0% and 5% refused in two runs, 16 had 1.2% and 6.2%, and 32 had half refused, as two such containers overlap. Senders that send the next container as soon as the last is answered, far faster than an SDK, had none refused at 1 MB (8 senders, 474,000 spans a second), nor at 5 MB with 1 or 2; at 5 MB 4 senders had 58% refused and took 69,000 spans a second, and the refused are `davy_busy` with a `429` that tells the SDK to back off. Measured on an Apple M2 Max with 12 cores at a load of 11 to 15 from other work, release build, two runs of 5 s per case.
- `accept` in `src/http.rs` queues spans last, after the event, the other items and the check-in. A full trace queue never fails `accept`: the spans are dropped, counted as `davy_busy`, and the envelope answers `200` when it carried anything else Davy takes. An envelope of spans only answers `429`; so does one whose other items Davy drops (a profile, a replay, an attachment) or that carries only a client report beside them, which rides along with whatever the SDK sends.
- **Backing off spans alone.** Davy always sends `X-Sentry-Rate-Limits`, and a Sentry SDK reads `Retry-After` only without it, so a bare `429` would hold back nothing. A refusal of spans that sending again may mend adds the entry `<secs>:transaction;span:organization:<reason>` after Davy's own, on the `429` of an envelope of spans only and on the `200` of one that carried more, as a quota does: 1 s for `davy_busy`, as the span budget and the queue empty in milliseconds, and 60 s for `davy_low_disk`. Errors, logs and the rest are not held back. A `413` adds none, as the same request never fits. `/v1/traces` answers `429` with `RESOURCE_EXHAUSTED` and `Retry-After` of the same seconds, which an OTLP exporter reads.
- A stopped trace writer, which only a restart mends, refuses spans as `davy_busy` and counts them; an envelope of spans only answers `503`, with the 60 s entry and `Retry-After: 60`, `/v1/traces` the same, and one that carried more answers `200` with the entry.
- A transaction posted to `/store/`, as old SDKs sent them, is taken as spans, never as an error event, and is refused and counted as a `transaction` item is. An envelope refused whole for an event or log item that does not parse (`400`) or that needs more memory than a request may use (`413`) counts its span items as `davy_invalid` or `davy_too_large`, each item one span and a `transaction` one transaction more.
- The two writers at their limits, measured with `examples/span_ingest.rs`. The estimate before step 4 was about 320 MB for the log writer (3 open days of 64 MB heap and a queue of 128 MiB) and about 100 MB for the trace writer (2 open days of 32 MB heap and a queue of 32 MiB). It missed what Tantivy holds itself: its `IndexWriter` takes up to 10,000 documents into a channel before its indexing thread, whatever they weigh, and a commit is the one call that waits for that channel to empty. Our queue weighs spans only until the writer hands them over. Flooded with spans of 64 KiB of attributes, the trace writer held 1,161 MiB of heap, most of it in the channels of its 2 open days. So the trace writer now commits as soon as the last 10,000 spans handed to its open days, those that may still wait there, weigh 32 MiB (`COMMIT_AT_HEAP` in `src/traces/store.rs`). Spans of a kilobyte never reach that, so they commit once a second as before, and only heavy spans commit sooner. The weighing is `src/pipeline.rs`, which the log writer shares.
- A span is weighed in that channel by what its document holds (`weight` in `src/traces/store.rs`): its own heap and the resource attributes it shares, which `Batch::heap` counts once for the batch but each segment's document copies as its own. Weighed without them, a request of 10,000 segments under a resource of 8 attributes of 7,900 bytes weighed a few hundred bytes a segment while each document held about 63 KB, about 600 MiB for the request (estimated from the sizes), and a flood of such requests held 1,282 MiB of heap (measured with a counting allocator on the Mac). A segment that copies no resource weighs what `traces::heap` says.
- **The trace writer's bound, by its parts** (from the constants, not measured): the queue, 64 MiB by `Batch::heap`, which holds a batch until the writer has written it; the spans that may wait in Tantivy's channels, 32 MiB by `weight` plus the one span past the cap; 2 open days of a 32 MB indexing heap; and what Tantivy's merge threads hold while they merge, which Davy does not bound and the measurements below include. So about 160 MiB plus merges and the allocator's slack. A batch the writer is taking holds its spans in the queue's share until it is written, and `by_day` moves the 168-byte `Span` structs into a list per day, about 3 MiB for the 20,000 spans the queue holds at most.
- The log writer's, the same way: its queue of 128 MiB, the records in its channels, 128 MiB plus one record, and 3 open days of a 64 MB heap, about 450 MiB plus merges.
- Measured on 2026-12-04 on an M2 Max in Docker (OrbStack, Linux arm64), a container of 2 GB with no swap and 2 CPUs, a release build for `aarch64-unknown-linux-musl` in `rust:alpine`, the target, image and profile `scripts/build-release` uses, data on the container's disk, load average 2 to 5 on the host, each run twice from the same build. Readings are `RssAnon`, the heap, sampled every 100 ms, as under "Memory on a small machine"; none of the runs was OOM-killed. The figures in brackets are of the first build of step 4, before the log writer weighed its channels and with a trace queue of 32 MiB.
  - `span_ingest ingest`: 300,000 web spans in batches of 500, 1,072 bytes of heap each, with a log writer beside them taking 10,000 logs a second. 106,438 and 108,866 spans a second (111,551 to 113,167), the queue full before 70% of batches, so the writer set the pace. Peak 261 MiB, of which 243 MiB were the spans the generator built before it started, so the writers added about 18 MiB.
  - `span_ingest limits DATA 20 spans|logs|both`: 20 s of 100-span batches of 8 attributes of 7,900 bytes, ending today and yesterday, and 100-log batches of 60,000-byte messages over 3 days, as fast as the queues take them. Spans alone: 126 and 129 MiB peak (93 and 94 MiB with the queue of 32 MiB), 43 to 67 MiB of span heap a second. Logs alone: 310 and 314 MiB (666 and 734 MiB), 106 to 108 MiB a second. Both: 420 and 425 MiB (604 and 706 MiB), `VmHWM` 566 and 613 MB.
  - `span_ingest limits DATA 10 shared`: 10 s of requests of 10,000 segments under one resource of 8 attributes of 7,900 bytes, 1.79 MiB of JSON each, ends today and yesterday, through `otlp::parse`. 58 and 67 MiB peak, 40,000 spans in each run. On disk that was 1.0 GB, about 26 KB a span, as each segment stores the resource ("Disk"). Weighed without its resource, the same flood held 1,282 MiB by a counting allocator on the Mac; weighed with it, 75 MiB there and in the container.
  - Closing the writers after the flood, which writes what the queues hold and commits each open day: 1.7 and 1.8 s for spans, 4.1 and 4.5 s for logs, 2.6 and 10.0 s for both, and 19.8 and 25.0 s for the shared resource, whose full queue holds 20,000 documents of 63 KB. A service manager that stops Davy sooner than that kills it with those spans unwritten, more than the second a crash is said to lose. The unit `davy systemd-unit` writes sets no stop timeout, so systemd's default of 90 s applies. launchd kills a job 20 s after asking it to stop, so the job `davy setup --service launchd` writes sets `ExitTimeOut` to 60. `docker stop` waits 10 s unless told longer; the upgrade notes in the CHANGELOG and [Docker](docker.md) say to give it 60 s. The budget is over twice the worst close measured here, as the HTTP shutdown before the writers has no deadline of its own and a 2 vCPU server on a network disk closes slower than this laptop. `bootout` returns before the job has exited, and a `bootstrap` while it still runs fails with error 5 and leaves the job unloaded, so every reload Davy prints or documents waits up to 70 s for `launchctl print` to stop finding the job first.
  - So both writers peaked at 425 MiB together, and with the shared budget (256 MiB) and the span budget (64 MiB) about 750 MiB before SQLite and the rest of the process. Those are measured peaks; the bounds above are about 600 MiB for both writers plus their merges. A 2 GB server holds either. The limits stay.
  - On the Mac itself (M2 Max, 12 cores, 32 GB, macOS 26.5, normal priority, load average 3 to 7), `ingest` took 123,140 and 125,703 spans a second at the first build of step 4. macOS counts the mapped index files in the resident size and does not split them out, so its memory readings are not used here.
  - The log writer has the same channel, 10,000 documents for each of its 3 open days, and its records can hold 64 KiB messages. Unweighed, as in 0.5.0, a flood of the largest logs was bounded by Tantivy's count only, about 1.9 GB (estimated); the commit that weighs it holds it to 128 MiB, and its flood peak fell from 734 to 314 MiB.

### Disk

Spans must not fill the disk either. At the default spike rate of 5,000 spans a second a project could send 432 million spans a day, about 82 GB at 190 bytes each (estimated from the measured bytes per span). So:

- **A default span quota.** `davy serve --span-quota-default N`, spans a project may store a UTC day, default 5,000,000: about 0.95 GB hot a day at the measured bytes (estimated), about 58 spans a second all day. `projects.quota_spans` is `NULL` for the server default, `0` for no quota and a number otherwise. A default can be lowered or raised on one flag; a project that needs more says so with `davy project quota <slug> --spans N|off|default`.
- **A free-disk floor.** The trace writer reads the free space of the data volume every second, the first time before its queue is handed out, so on a full volume the first spans are refused too. Below the floor, 5% of the volume, at least 1 GiB and at most 10 GiB (`floor::floor`), it refuses spans with `429` and `davy_low_disk` until free space is at least the floor plus 1% of the volume, at most 2 GiB (`floor::back`). So a volume of 20 GB stops at 1 GiB free and starts again at 1 GiB and 200 MB, one of 100 GB at 5 GB and 6 GB, and one of 200 GiB or more at 10 GiB and 12 GiB. The answer and the warning Davy logs in its own project name both sizes. A reading costs microseconds. A reading that fails, or a volume that reports a size of 0, leaves the floor as it was and logs a warning: the floor fails open, as a broken reading should not refuse spans a disk has room for, and the first reading failing leaves spans taken. The floor is a margin, not a reservation: below it, spans already queued (up to 64 MiB of heap, less on disk), the writes of the second before the next reading and the merges the writer runs still land. At the 112,000 bare spans a second measured below and about 200 bytes each, a second is about 22 MB, inside the 1 GiB the smallest floor leaves. A volume of 1 GiB or less is always below its floor and takes no spans. The trace queue refuses them on push, and `TraceQueue::low_disk` lets ingest (step 5) refuse them before it parses a body. Errors and logs go on. The doctor's free disk check warns below the floor and names it. **Why the floor stops at 10 GiB and the margin at 2 GiB.** What still lands once spans are refused does not grow with the volume: the queue (64 MiB), a second of writes (about 22 MB) and the merges of the writer's open days. A merge writes its new segment before the old ones go, and Tantivy's default policy, which the trace writer keeps, merges segments of up to 10 million spans, about 1.9 GB at 190 bytes a span (estimated). 10 GiB covers all three several times over. A floor of 5% of a 1 TB disk was 50 GB, and refused spans on a disk with tens of GB free, which the operator reads as traces that do not arrive. The margin only has to stop the floor flipping on every reading as the writer adds a second of spans, so 2 GiB is a hundred times what a second adds. Tests and `examples/span_ingest.rs` pass the writer a volume of fixed size (`floor::roomy`) so they run the same on a disk that is nearly full.
- The forecast counts spans (below), so `davy usage` shows before the disk does where spans lead.
- A segment stores the resource attributes it shares as its own document's, so a heavy resource costs disk once per segment: requests of 10,000 segments under a resource of 63 KB wrote about 26 KB a span (measured, "Memory"), 140 times the 190 bytes above. The quota counts spans and does not see it, and stays a count (decided in step 7, "Quotas, spike and keep rate"); step 10 counts the bytes.

### Storage

**A Tantivy day index per UTC day of the span's end, under `data/traces/YYYY-MM-DD/`.** It is the same engine as logs, so the writer, the cold tier and the backup reuse the code that exists.

The day is that of the end, not of the start. An SDK sends a span when it ends, so the end of a span that arrives now is now, within a client's clock drift, and spans land in today's index, or yesterday's just after midnight. Keyed by start, a long span or a browser whose clock runs behind would reopen a closed day, and for a cold day write a new hot index and a new cold segment. By end, that happens only for spans an SDK held back, such as an offline mobile buffer. It is also what Sentry does: a transaction's `timestamp` is its end.

The schema:

| Field | Type | Why |
|---|---|---|
| `project` | u64, indexed, fast, stored | filter per project, retention cut |
| `end` | i64, indexed, fast, stored | windows, newest first |
| `dur` | u64, indexed, fast, stored | slow-span filters and percentiles without a stored read |
| `trace_id` | string, stored | trace lookup |
| `span_id` | string, stored | span lookup |
| `parent` | stored only | the tree is built after the lookup |
| `service`, `name`, `op` | string, fast, stored | filters, and grouping by fast field ordinals |
| `kind`, `status` | u64, indexed, fast, stored | filters and error rates |
| `segment` | u64, indexed, fast | segment-only stats |
| `attributes` | JSON, text, stored | the same query language as log attributes |
| `rate` | f64, fast | the rate the span was kept at, for `span_stats.sample_rate` without a stored read; a query cannot name it |

- Its own writer thread, `TraceWriter` (`src/traces/writer.rs`), with a queue of 20,000 spans or 64 MiB, the generic queue of `src/queue.rs` the log writer also uses. The queue weighs a batch whole, by `Batch::heap`, which counts each resource its segments share once; a span alone has no weight of the resource, so the queue never weighs spans one by one. What changes spans in place after the adapter, as scrubbing does, calls `Batch::recount` before the batch is queued. The writer has a 32 MB heap and at most 2 open days, below the log writer's 50,000, 128 MiB, 64 MB and 3. Keyed by end, a third open day is rare, and at one commit a second the heap is not what fills a segment (measured below). A span burst fills the trace queue, not the log queue.
- Commits every second, as the log writer does, at 100,000 spans since the last commit, and before the next span once the spans that may still wait in Tantivy's channels weigh 32 MiB ("Memory").
- The queue's 64 MiB is the span budget's: a batch the budget lets a request parse fits an empty queue, so no batch is refused as larger than the queue (`TooLarge`) for its weight. Step 5 checks that with a constant assertion, and answers a `TooLarge` that still comes with `413`, never `429`, as for logs: a client that retries the same batch would never get in.
- A batch is written day by day (`pipeline::by_day`): the days the writer has open first, then the others oldest first, the spans of each day in their order. A day costs a commit and a wait for its merges to close, and 2 days are open at most, so a batch taken in order whose ends go round 3 days closed and reopened a day per span. Taken by day, a batch opens each of its days at most once.
- Errors stay with their day. A day that cannot be opened, or closed to make room, loses its own spans and its error is reported with the day's name; the other days' spans are written. A failed `add_document` or commit drops that day's `IndexWriter`, as for logs, and the day opens afresh on its next span. A commit the span count asks for and fails is reported the same way, after the rest of the batch.
- A float JSON cannot hold, NaN or an infinity, is stored as the string OTLP JSON writes it as (`"NaN"`, `"Infinity"`, `"-Infinity"`), inside arrays too, so it reads back as that and not as `null`.
- The schema only gains fields, added at its end, and none is renamed or retyped. Today the writer and `read_trace` use the fields of `schema()`, whose ids are their order, so a day written before a field was added still reads. A field added later is looked up in the schema of the day index that is opened, as the log writer does for `values`, because an older day does not have it. `rate` is the first: the writer adds it to a document only when the day's own schema has it, and span stats read it only from a segment whose day has it, so a day made before it keeps taking spans without it until it turns cold. Its value is `keep::kept_at` of the document's attributes, the same function the cold writer and the stored-attribute reads use, so every tier gives the same rate.
- What a span came from (a transaction, a v1 or v2 span, OTLP) is not stored, as no query reads it. `segment` is not stored either, and a lookup reads it from its fast field.
- A trace that crosses midnight spans two days; the lookup reads both neighbours (below).
- Dotted OTel keys are flat keys in the JSON field. Davy does not set `expand_dots`, so a query writes the dots escaped (`attributes.http\.response\.status_code:503`), as for logs today. `davy traces` and the tools take the dotted path and escape it.

**Cold span files.** A closed span day past `--hot-days` turns into cold files as a log day does ("Cold tier"): `data/traces/cold/YYYY-MM-DD/N/<project>.dsc`, zstd 9, footer with checksums, the same seal and rename steps, the same object storage upload and stubs. What differs:

- A file holds three kinds of block: segments without an error, error spans (segments or not), and the other spans. A block holds about 1 MiB of rows of one kind. With errors at about 1% of spans and segments at a tenth, mixed blocks would nearly all hold both, and the header bits would skip nothing. Apart, a search for `status:error` reads only error blocks, and segment stats read only segment and error blocks (measured below).
- A block is a header and two zstd frames: the columns (end as deltas, duration, kind, status and segment as a byte, trace, span and parent ids as raw bytes, then service, op and name, and the rate each span was kept at), and the attributes as JSON. Stats and the filters on columns decompress the first frame only.
- The block header adds the longest duration and a bit each for "holds an error" and "holds a segment", so a search for slow or failed spans skips blocks by header.
- Each block has a bloom filter of its trace ids in the footer, 16 bits per trace id and 11 hashes, about 0.05% false positives per block and per id looked up (estimated from the bloom formula, measured below).
- Measured, with the bloom and the footer: 36 bytes per span, 4.6% of the raw JSON and 19% of the hot index (below).

The file as step 11 writes it (`src/traces/cold_format.rs`), where the outline above left a choice open:

- Its own 12-byte head, `DAVYSPAN` and a version, so a log file is never read as spans or the other way round. The trailer is `DAVYSPAN`, the version and the footer length; the footer's checksum is its last 8 bytes.
- A block header of 42 bytes: kind, rows, both frames' sizes raw and compressed, the smallest and largest end, the longest duration and the bits. Its footer entry holds offset, length, one blake3-64 checksum per frame, a copy of the header and the bloom. One checksum per frame, so stats over the columns never read the attributes to check them; a header that differs from its copy fails the block.
- Ends are zigzag varint deltas, the first from 0, so a block decodes without its header.
- The rate each span was kept at closes the columns frame as an f64 per row, in (0, 1] or the block fails, and a header bit `RATES` (4) says it is there, beside the error and segment bits. Version 2 writes it on every block; version 1, which step 11 wrote, has no rate column and is still read, its blocks giving no rate. A Davy that knows only version 1 refuses a version 2 file by its head, so the error names the version rather than a corrupt block. A day turned cold from a hot day of any age gets the rates, as the conversion reads them from the stored attributes. 8 bytes a span raw; zstd takes most of it, as the rates of a project repeat.
- The bloom has words of 64 bits, `max(1, ⌈16 × ids / 64⌉)` of them, ids counted once. Position `i` of an id is `(h1 + i × h2) mod m`, with `h1` and `h2` SplitMix64 mixes of its two halves, `h2` odd. It holds trace ids a block's spans share once, so a block of ten-span traces costs about 0.2 bytes a span.
- A footer may take 64 MiB, its blooms half of that; a day that needs more stays hot until retention takes it. At 2 bytes a span, its worst with a trace for each span, that is 16 million spans of one project in a day (estimated); with ten-span traces about ten times as many.

How step 11 turns, reads and cuts a span day (`src/traces/cold_turn.rs`, `cold_read.rs`, `cold_retention.rs`), where the outline said only "as a log day does":

- The same code as logs, not a copy: the four steps, the seal, the temp segment, the pause and crash hooks of the tests (`logs::store::cold::turn`), the read rule (`cold_parts.rs`: the hot index unless its seal names a segment that exists, the segments listed before and after, one retry when they changed) and the trash. A segment holds one `<project>.dsc` a project and nothing else: spans have no pattern counters.
- The trace writer turns days cold on its commit tick, one at a time. The days are those older than the log tier's `--hot-days`: one flag for both.
- The trace retention lock guards step 3 and every cold cut, with the settings read again under it, as the log tier uses its own lock. A cold pass leaves a day alone while it turns cold and says the pass was not clean, so a removal waits for the next pass rather than vouch for spans being written into a segment.
- A late span for a cold day makes a new hot day; reads take both, and the next turn writes segment N+1. Retention cuts a project's spans by deleting its file in each segment and then the hot day as before; a day with no file left goes whole. A removal (0 days) is that cut, over hot and cold days alike.
- `span_stats` and searches read blocks by header: all, those with the segment bit, or error blocks with the error bit (`cold_read::Blocks`), decompressing the column frame only. They read a file's blocks last to first: a range from the object store fetches the bytes before the block it needs, so the blocks before come with it.
- A trace lookup decompresses the attribute frame only of a block that holds a span of the trace, and parses the JSON of those rows only; the other rows' lengths are still checked, so a frame with bytes left over or too few fails.

How step 11 puts span files in the object store (`src/traces/cold_settle.rs`), where the outline said only "the same object storage upload and stubs":

- The log tier's uploader, steps 6 and 7, recovery and tombstones, run on the trace root with the trace retention lock: a stub `<project>.dsr` beside or in place of each `.dsc`, and reads that fall back from a file gone to its stub and fetch its blocks by range within the 5 s budget of a cold search, as cold log searches do.
- The trace root has its own record, `data/traces/cold/remote.json`, with the store's bucket and prefix and a store id of its own, and its objects go under `PREFIX/traces/`: `PREFIX/traces/STORE_ID/YYYY-MM-DD/N/<project>.dsc`, beside a marker `PREFIX/traces/davy-store.json`. The simplest correct choice: an uploader holds its prefix's marker, and two uploaders on one marker would take it from each other, so each root has its own prefix, marker and uploader. The record keeps the store's own prefix, so a refusal names the `--cold-store` to start with.
- `davy serve --cold-store` settles and registers the trace record as it does the log record; without `--cold-store` a record refuses the start, as the log record does. A `data/traces` the server may not enter, or a file in its place, refuses the start.
- The writer recovers the cold tier at the start, finishing or rolling back a day half turned, and settles what its uploader sent; with the trace record and `--cold-store` the uploader runs too, so it sends what a former server left local and deletes the objects of what retention cuts, and a removal it vouches for leaves nothing in the store.

### Measured

A throwaway benchmark (not committed) wrote synthetic spans shaped like a web backend through the schema above: traces of one server root and 2 to 16 children (about 10 spans a trace), half database calls, a fifth HTTP clients, a fifth cache calls and a tenth renders, durations log-normal, 2% of roots and 1% of children failed (1.1% of spans). Two projects send as a Sentry SDK (op set, no service, kind Unspecified) and two as OTLP (service and kind set, no op, `resource.*` on segments only). A segment carries 18.0 attributes on average, a child 7.2, `sentry.release` and `sentry.environment` included. Day one holds 5,000,000 spans, day two 1,000,000. The span writer committed every second with a 32 MB heap while a log writer beside it wrote 10,000 logs a second into its own index. It used the crate versions Davy pins (tantivy 0.27.0, rusqlite 0.43, zstd 0.14.5). Measured on 2026-12-02 on an Apple M2 Max (12 cores, 32 GB, macOS 26.5), a release build at background priority (`taskpolicy -b`), while other work kept the load average at about 20 for most of the run. Query times are medians of repeated runs over a warm page cache. Trace lookups are of 200 ids spread over day one and of 200 ids stored nowhere.

| Hot day of 5M spans | Tantivy day index | SQLite (rejected) |
|---|---|---|
| Ingest, spans a second | 17,095, with the log writer beside it | 10,665 |
| Bytes per span on disk | 190 after merges (199 at the last commit) | 501 |
| Trace by id, found | 1.6 ms | 0.5 ms |
| Trace by id, not there | 0.7 ms on the 5M day, 0.08 ms on the 1M day | 0.3 ms |
| Trace by id, newest first: the 1M day, the 5M day, the 1M day again as neighbour | 1.3 ms | not run |
| Project, service, `status:error`, `duration:>=50ms`, newest 100 | 9 ms | 8,420 ms |
| Project, op `db`, `duration:>=20ms`, newest 100 | 64 ms | not run |
| Project, kind client, `status:error`, newest 100 | 13 ms | not run |
| Project, attribute `http.response.status_code:503`, newest 100 | 5 ms | 176 ms |
| Project, attribute `user.id` (2 hits) | 1 ms | not run |
| Project, attribute `resource.host.name` (segments only) | 8 ms | not run |
| `span_stats` by name, last hour, every project | 60 ms | 88 ms to read the rows of one project, percentiles not counted |
| `span_stats` by name, the day, one project | 199 ms | 13,163 ms to read the rows, percentiles not counted |
| `span_stats` by name, the day, every project, all spans | 655 ms | not run |
| `span_stats` by name, the day, every project, segments | 80 ms | not run |

| Cold files of the same 5M day | Measured |
|---|---|
| Size | 35.7 bytes per span: columns 23.1, attributes 12.1, bloom 0.4, footer 0.5 |
| Blocks | 3,690, of which 721 have the segment bit and 46 the error bit |
| Trace by id, found | 3.2 ms, 3.9 blocks read, 1.8 of them let through by the bloom |
| Trace by id, not there | 1.9 ms, 1.7 blocks read, all let through by the bloom |
| Search `status:error` over the day | 14 ms, 46 blocks read |
| `span_stats` over the day, segments | 410 ms, 721 blocks read |
| `span_stats` over the day, all spans | 3,439 ms, every block read |

- Raw JSON of these spans, in the v2 shape, is 774 bytes per span.
- Percentiles came from the histogram of "Queries", read from the `dur` fast field and the `name` ordinals with no stored document. Against exact percentiles of the same spans the worst error over every group of the day and p50, p95 and p99 was 0.99%.
- SQLite ran every query with `project` and used its `(project, end)` index (the query plans are in the scratch output), so its times are of a quarter of the day's rows, not of a table scan.
- The span writer committed 139 times in 292 s: under this load a commit took more than a second and the next one waited for it. A commit held a few seconds of spans, far below the 32 MB heap, so the smaller heap costs nothing at this rate. The day ended with 14 segments.
- The bloom let 1.7 blocks per lookup through on a day of 3,690 blocks, 0.047% a block, as the formula estimates.
- Cold sizes are of block files the benchmark wrote in the layout above, with the bloom and the footer, not of Davy's own writer. Davy's writer is measured below (`examples/span_cold.rs`).
- The benchmark process peaked at 760 MB resident. It held both stores, both writers and the generator, so the figure says nothing about the server. Step 4 measured the writers on a 2 GB Linux container ("Memory"): a peak of 425 MiB of heap for both at their limits, 129 MiB for the trace writer alone.
- The ingest rate above was taken at background priority under a load of about 20. `examples/span_ingest.rs`, through Davy's own `TraceWriter` at normal priority, took about 107,000 to 113,000 spans a second on 2 Linux CPUs and 124,000 on the Mac ("Memory").
- Not measured here: ingest through HTTP and the parsers. Step 2 measures them with an `examples/` program before it is merged, as the log path did.

Davy's own writer, measured with `examples/span_cold.rs` on 2026-12-05 on the same Mac (macOS 26.5.1, release build, normal priority, the disk 95% full and other agents' builds beside it). Its spans are plainer than the benchmark's: traces of ten spans of two projects, a server root and children named for database, cache and HTTP client calls, 1% failed, two attributes on a child (`host.name`, `thread.id`) and six on a segment. A trace writer wrote 5,000,000 spans to the day 11 days back and 1,000,000 each to the days 10 and 12 back, 7 million in 41.9 s; a second writer with 3 hot days turned them cold, and the cold files then went to the test object store (`cold_store::fake`, on a loopback port) answering each request after 30 ms. Lookups are medians of 200 ids of the big day (40 from the store) and of ids stored nowhere. "Without a day" reads days newest first and stops after the older neighbour of the first day that holds the trace, as the newest-first row of the hot benchmark above; for an id stored nowhere it reads every day. `span_stats` is the median of 3 runs; durations are collected per name and sorted for p50, p95 and p99.

| The 5M day | Hot index | Cold files on disk | Stubs, files in the store at 30 ms |
|---|---|---|---|
| Size | 584 MB, 116.7 bytes per span | 104 MB, 20.7 bytes per span | 2.1 MB of stubs, 0.4 bytes per span |
| Blocks | | 566, 112 with the segment bit, 6 with the error bit | the same |
| Trace by id, found, with its day | 2.31 ms | 3.04 ms, 2.2 blocks | 130.6 ms, 2.2 GETs |
| Trace by id, found, without a day | 5.48 ms | 3.35 ms, 2.2 blocks | 129.3 ms, 2.3 GETs |
| Trace by id, not there, with its day | 2.23 ms | 0.65 ms, 0.1 blocks | 1.38 ms, 0.1 GETs |
| Trace by id, not there, without a day (3 days) | 5.81 ms | 0.99 ms, 0.1 blocks | 2.21 ms, 0.2 GETs |
| Failed spans (50,074) | | 11.8 ms, 6 blocks | 384.6 ms, 6 GETs |
| `span_stats` by name, segments (500,000) | | 103.5 ms, 112 blocks | 1,480 ms, 22 GETs |
| `span_stats` by name, all spans (5,000,000) | | 1,010 ms, 566 blocks | 2,584 ms, 26 GETs |

- 20.7 bytes per span against the benchmark's 35.7: these spans carry 2 to 6 attributes, the benchmark's 7 to 18. The forecast keeps the 36 bytes of the richer benchmark as its prior ("Usage"), as real spans carry the attributes their SDKs add.
- The two small days took 20.7 bytes per span as well, and 426 KB of stubs each.
- A trace by id costs a GET a block it reads, about 59 ms each: the store's 30 ms and the fetch and read of the 4 MiB window that ends at the block. A trace read with its day costs one or two blocks, as its ten spans may sit in a segment block and in the other one.
- Two changes came from this run. A lookup parsed the attributes of every row of a block it read, 5.2 ms a trace on a smaller run; it now parses only the rows of the trace and checks the length of the others, 2.0 ms. A scan read blocks first to last, and a range from the store fetches the bytes before a block with it, so each block cost a GET; it now reads them last to first and the window brings the blocks before it free: all spans of a 1M day went from 107 ms to 33 ms at 5 ms latency.
- The run took 2 minutes and a few hundred MB under its data directory, removed after.

### Rejected storage

- **SQLite.** Measured above: 2.6 times the bytes and 62% of the ingest rate. A trace by id was about as fast, but every filter over a day took from 0.2 s to 13 s where Tantivy took 5 to 200 ms: attributes are JSON text parsed row by row, and no index serves a service, status and duration filter at once. Each new filter would need its own index, which costs more bytes and slower ingest. It also puts spans in the database every other write goes through, so a span burst would slow error ingest.
- **Spans in the log index.** One writer, one retention and one cold tier would be less code. But a span is not a log: the schema differs in half its fields, a span burst would refuse logs, and spans want a shorter retention than logs. A separate index with the same code costs little.
- **Parquet, Arrow or DuckDB.** Good at scans, but each adds a large dependency and a second query engine next to Tantivy, and none indexes the attribute text the way the log language already queries it.
- **ClickHouse or another server.** Davy is one binary. A second process to install is the thing Davy exists to remove.
- **Hourly rollups of durations.** They would make `span_stats` over a week cheap. Measured, segment stats over one day of 5M spans take 80 ms hot and 410 ms cold, and stats over all its spans 655 ms hot and 3.4 s cold. A week of such days is estimated at 0.6 s hot or 2.9 s cold for segments, inside the 5 s budget, and 4.6 s hot or 24 s cold for all spans, which then answer `unscanned_to`. Rollups wait until a measured server needs them.

### Retention, usage and backup

- `davy serve --trace-retention-days N`, 1 to 36,500, default 30, the same as logs. A 0 is refused, not taken as a cut of every span. A project may set its own: `projects.trace_retention_days`, through `davy project retention <slug> --traces N` and the MCP tool `set_retention` with `traces_days`. The same rules as logs: an agent may only lengthen it unless a person unlocked destructive changes. The stderr line and the ledger summary name traces too: `retention: an agent set project "api" to logs 90 days, errors the default, traces 14 days`.
- `traces_days` is in the MCP schema and the TypeScript types, `project_status` shows `retention.traces`, and the ledger summary names traces only for a change that sets them, as most changes are to logs and errors and rows written before spans have no `traces_days`.
- Retention deletes whole days, or cuts one project from a day, as for logs (`src/traces/retention.rs`, the same `Policy` and `Cut`). The count cut goes into `trace_days.cut` so usage stays right.
- **The trace writer runs retention too.** Its clean passes set `traces_cut`, which removal waits for. Its `/healthz` check is `trace writer`; a thread that ends in a panic says so in Davy's own log too, as no project removed after it is forgotten until a restart. It makes `data/traces/` and `data/traces/.retention/`, and a server that cannot make them refuses to start. One that finds a `data/traces` that is not a directory, or that its user may not list, enter or write, refuses before anything reads it, with an error that names the directory and says to change its owner or mode or move it away (`trace_dir` in `src/serve.rs`), rather than one about a file inside it the operator never heard of. A shutdown stores the usage counts before it waits for either writer, so a trace writer in a long merge holds back no count.
- **The trace writer has its own lock, `retention::TraceLock`, not the log writer's.** It is a `retention::Lock` on `data/traces/.retention/` (`traces::store::lock_dir`), not on `data/traces/` itself: the backup pause gate holds `data/traces/` shared for the trace writer's life (below), and the two locks must not meet on one file. The trace writer holds it in the server and on that directory while it reads the settings again and deletes from a day. The SQLite writer takes `TraceLock` only for a change of `traces_days`, and only with a try: when a cut holds it, the change is taken out of its batch and tried again after 100 ms, so the batch and every error behind it go on. Every retention change queued after it waits with it, so the changes of a project keep their order. The agent's or person's call waits; error ingest does not. `davy project retention --traces` takes the data directory's lock, then the trace directory's, the latter only when `data/traces/` exists: without it no span was stored and no cut runs. It makes `.retention/` when a 0.5.x server or a restore left `data/traces/` without one. A change the server reports as saved is still never followed by a cut under the setting it replaced. Measured on 2026-12-04 on an M2 Max (Mac14,5) with a load average of 4, `examples/span_cut.rs`: cutting one of two projects from a day of 1,000,000 spans (141 MB) committed after 0.07 to 0.08 s and was merged away after 3.9 s; from a day of 5,000,000 spans (708 MB, the default span quota) 0.25 s and 19.8 s. The lock is held to the commit, so a trace retention change waits a fraction of a second. The merge runs on the trace writer's thread, as the log writer's does, so spans queue behind it and a sender gets `429` once the queue is full; it happens once per day and project with a shorter retention, and after a change.
- Project removal. `removed_projects` gains `traces_cut`, set once a full trace retention pass cut every span of the project, hot and cold. The forget query (`GONE` in `src/removal/sweep.rs`) asks for `logs_cut=1 AND traces_cut=1`. A span may end up to a day after it arrived (`MAX_AHEAD`), so a clean trace pass vouches for yesterday, not today: a project removed late in a day waits up to a day longer for its row to go than with logs alone. `davy project remove` prints `traces_cut` in `left`, and a line on stderr while it is false, only where `data/traces/` exists. `trace_days` joins `OWNED`, which a test checks covers every table with a `project_id` column. Migration 33 leaves `traces_cut=0` on every row already in `removed_projects`: Davy 0.5 run with `--unstable-traces` stores spans, so a removal in progress may have spans to cut and waits for a full trace retention pass like any other.
- `project_status` gains `retention.traces`.
- Usage. `usage::Signal` gains `Spans`, named `spans`, counted per span and per raw byte, per project and UTC day of receipt, as logs are. `trace_days(day, project_id, spans, bytes, cut)` counts what each index day stores; its bytes are each span's weight, the heap its document holds (`traces::store::weight`), resource attributes a segment copies included, not the bytes of the request. The trace writer settles a day's counts when it commits, drops them when a commit fails, and sends them with the log writer's in the same flush, as a job of their own. Retention cuts set `trace_days.cut`, and the sweep prunes `trace_days` with `log_days`, 400 days on and once cut. The disk walk adds `traces_hot` (closed days and today) and `traces_cold` (the day directories of `data/traces/cold/`; its record and tombstones are other), in bytes on disk. The forecast gets a third part, `traces`: spans a day, the mean of the closed days of the last 7 from the first day counted, and in the first 7 days the larger of that and today's spans scaled to a day, as one late span can date the first day counted days before counting began; times bytes per span, the median of `bytes on disk / spans` over the newest 7 closed days within `--hot-days` that hold at least 100,000 spans and were not cut (an older day a late span made hot again holds a small index and the whole day's count), blended with 190 bytes (measured above) as the error part blends: 190 with no such day, own alone with 7. The trace days grow until the longest trace retention of any project and today are on disk: today and the closed days within `--hot-days` at those bytes per span, the older closed days at the cold prior of 36 bytes (measured above), never more than the hot bytes. The cold bytes stay the prior: Davy's own writer took 20.7 on plainer spans, and real spans carry more attributes, so the forecast keeps the benchmark's figure rather than measure cold days that may hold another mix. `davy usage` shows `davy.traces_hot`, `davy.traces_cold` and `basis.traces`, and takes `--trace-retention-days` as `davy serve` does.
- Backup. The pause gate in `src/backup/pause.rs` assumes one writer. It becomes one gate per writer: `data/traces/` gets its own `GATE`, `RUNNING` and `LOOSE`, which the trace writer uses as the log writer uses those of `data/logs/`. A backup takes the trace gate, then the log gate, always in that order, pauses both writers, links `logs/` and `traces/` (hot days and cold files) inside the same pause, ends both, and checks both `LOOSE` counts. The trace gate goes first because one turn of the trace writer can hold a merge of seconds, and log ingest must not stay paused while the backup waits for it. A writer that wrote loose fails the backup, as today. A backup refuses a server whose log writer is at its gate but whose trace writer is not, as a trace writer that could not open its gate (its log says `backup pause`) writes on without pausing. So the trace days are as of the pause, never copied while a merge rewrites them. The gate files and `.retention/` beside the days are not backed up. A directory without `data/traces/` (one no 0.6 server ran on) has no trace gate to take. Nor has a `data/traces/` the server may not write, which a data directory of a 0.5 server may hold: no trace writer runs there with a gate and the gate cannot be made, so its files are copied as the other files of the data directory; tested with a read-only `data/traces/` and a running log writer. A restore of an older backup has no `data/traces/`, which is an empty store. Tested by a backup taken while logs and spans of two days are written, with the second half of each sent during the pause: the restored log and span days open as Tantivy indexes, and each holds a prefix of what was sent before the pause. Another test probes both gates at each step of the backup: held, with the writer there, through the pause, and free after it.
- `davy doctor` gains a check `traces`: the trace days on disk, what they take, and whether a trace writer runs on them (its backup gate is held), as in `3 days of spans take 420.5 MB; a trace writer runs on them`, or `no span is stored yet`. A directory it cannot read warns. Since step 11 it also checks every cold span file with the code `cold` checks cold log files with (`logs::store::cold::verify_with`): each block's header against its footer copy and both frame checksums, and each stub's footer, as in `5 days of spans take 420.5 MB hot and 48.2 MB cold; a trace writer runs on them; 96 cold blocks in 4 files, every block's checksum matches`. A file or block that fails warns and is named, with the fix to restore it from a backup or delete it. Unlike a cold log file, which a search skips without a word in its answer, a cold span file or block that fails is never left out silently, as a trace with spans missing would mislead: a trace lookup that reaches one answers without it and counts it in `left_out`, and `read_trace` fails (see "Queries"), so the warning says a trace read that reaches one says spans may be missing. With a trace record, a check `trace cold store` probes the trace root's store as `cold store` probes the log root's, under `PREFIX/traces/`: the key, conditional PUTs, who holds its marker and what waits for upload and delete.

### Quotas, spike and keep rate

- `quota_spans`: spans a UTC day, with the server default above (`davy serve --span-quota-default N|off`). Past it, `429` and a rate limit entry `300:transaction;span:project:davy_quota`, and `RESOURCE_EXHAUSTED` on OTLP. The wait is the seconds to midnight UTC, at most 300, as for errors and logs. Spans hold back `transaction` too, as a Sentry SDK sends the spans of a transaction in it.
- `spike_spans`: a bucket of spans per second, default 5,000/s, so a quiet project may send 50,000 at once (estimated: ten times a busy service at a 10% sample rate; logs have no default because log volume varies more). `davy project quota <slug> --spike-spans RATE|off|default`. Refusal is `davy_spike`, with the entry `<secs>:transaction;span:project:davy_spike` on a `429`. On the `200` of an envelope that carried more, a spike rate adds no entry, as for logs: the bucket takes spans again within seconds, and an entry would hold back what it takes by then.
- Both are checked before an envelope's span items are read, against the limits ingest reads once per request: past either, the spans are refused unread, and the envelope answers `429` when Davy took nothing else of it, as when its error event is past the error quota too, and `200` with the quota's entry otherwise. The `Retry-After` of a `429` is the soonest wait of the signals the request held that a limit refused, never that of a signal it did not hold, such as a span spike rate on an envelope of one error event. `/v1/traces` drains the body unread and counts one request in `refused_requests`, as a log request is counted.
- The quota gate (`src/quota/gate.rs`) counts errors and logs in arrays of two (`used`, `quota`, `spike`); they become arrays of three with spans, and `capped` gains `Signal::Spans`. Every project has the server's default span quota without a row of settings, so the gate checks the alert lines of every project that sent anything today, not only those with settings, and a project at its default span quota gets the warn and reached alerts a quota of its own gives.
- `davy project quota` shows spans only for a project with a span setting of its own or spans today, so a server that never takes spans shows what it showed before. `davy serve` records the default span quota it started with (`--span-quota-default`) in `server_defaults` before its writers start, so the CLI, `davy usage` and `davy doctor` show the quota it refuses at, and 5,000,000 before any server recorded one. In the MCP tool `usage`, span `refusing` comes from the server's gate alone, as only the running server is sure of its flags. Its refused counts are of spans: a refused transaction counts its root and children there, not once more as a transaction. `refused_today` keeps counting error events and log records alone, as before spans, and a status that shows spans adds `refused_spans_today`, by reason, and `traces_off_refused_today`, the spans and the OTLP trace requests refused with traces off. A project with a keep rate of its own, or spans refused today, shows spans too, and `davy doctor` names each project with traces off and what it refused today, as an OTLP sender to it gets `200` and sees nothing else.
- **The quota stays a count, not bytes.** Step 4 measured 26 KB a span on disk for segments under a resource of 63 KB, so the default quota of such a project is about 130 GB a day. The largest resource a request keeps is what one span may hold: a segment keeps its resource inside the 64 KiB of attributes any span may have, its own included, and drops the rest into `davy.dropped_attributes`; a resource of 16 attributes of 8 KiB keeps 7 of them, 57,428 bytes (`the_largest_resource_a_segment_keeps_weighs_what_a_span_may` in `src/traces/resource_tests.rs`). So a heavy resource costs no more than spans that send 64 KiB of attributes of their own, which a byte quota would have to bound too. A count is what an SDK's sample rate and Sentry's quotas speak in, what client reports count, and the quota a person can set from their traffic. The free-disk floor ("Disk") stops what a count lets through, and step 10's forecast and disk categories count bytes, so `davy usage` shows a project whose spans are heavy before the disk fills.
- Keep rate, `traces_keep`: a number from 0 to 1 per project, `NULL` (the default) keeps every span the SDK sent. `davy project traces <slug> --keep 0.1` keeps a tenth of the traces, whole. The decision is per trace id: the low 56 bits of a W3C trace id are random, so `low56 < keep × 2^56` keeps the same traces in every project and every service, and a lower rate keeps a subset of a higher one. A trace is never cut in half by Davy.
- The rate is kept to a millionth (`src/traces/keep.rs`): `--keep 1` stores `NULL`, as it keeps every span, a rate above 0 that rounds to 0 is refused, as it would turn traces off, and so is a rate below 1 that rounds to 1, as it would keep every span; `-0` is refused as no rate. The gate reads it with the quota settings, once per request, so a running server applies a change within the reload interval, as for quotas; `davy project quota --clear` leaves it, as only `davy project traces` sets it.
- Davy samples a request's spans after it drops those outside the window and before it scrubs them, so a dropped span costs no scrubbing. A span kept at a keep rate below 1 stores it as `davy.keep`, so the sample rate `span_stats` gives is the SDK's rate times Davy's (below). Davy writes it as a mark, past `Attrs::put`, which drops a client's `davy.*` keys ("Limits"), and the request pays the span budget for the marks.
- `--keep 0` turns traces off for the project. It is checked before the quota and the spike rate, and the spans are refused unread as `davy_traces_off`. An envelope answers `200` with the entry `3600:transaction;span:project:davy_traces_off` and no `Retry-After`, even when spans were all it held, so the SDK stops sending them for an hour. Each refused envelope renews the hour, and spans come back within an hour of a person turning traces on again, where a day's wait, as Davy without traces tells SDKs, would hold them back for up to a day, against the reasoning of `MAX_WAIT` for quotas. `/v1/traces` drains the body unread, counts one request in `refused_requests`, and answers `200` with an empty success: OTLP has no rate limit that holds an exporter back for a day, and exporters retry and log every `429`, so an operator's choice would cost each sender a retry loop.
- Spans dropped by the keep rate count as `davy_sampled`, their roots under `transaction` too. They count in `usage` only as refused, never as received or stored, and never in `partial_success` (above).
- Rejected: **a cap per trace.** A trace of 50,000 spans (a batch job) is legal and usually the one worth seeing. The per-transaction 1,000, the 10,000 per request, the daily quota and the spike bucket bound what one sender does.

### Client reports and refusals

- Davy's own reasons for spans: `davy_quota`, `davy_spike`, `davy_busy`, `davy_low_disk`, `davy_invalid`, `davy_out_of_window`, `davy_too_large`, `davy_sampled`, `davy_traces_off`.
- A refused transaction counts 1 under category `transaction` and its children plus one under `span`, as Sentry counts it, so the counts match what the SDK reports. A v2 container counts its spans, at least 1. Past a quota or spike rate an item is refused unread, so Davy reads its JSON to count it but builds nothing (`sentry::tally`). An item refused for want of span budget still counts as one span, and one transaction too ("Memory"): Davy refuses it before it reads it, as reading costs the memory it lacks. Below the free-disk floor an item is counted as past a quota, as reading it costs no disk.
- SDK client reports with `sample_rate` and the other reasons for `transaction` and `span` are stored already; `usage` shows them under `sdk_dropped` with the span category.

### Sampling

- The SDK decides. Head sampling at the root, carried to every service in `sentry-trace`, `baggage` or `traceparent`, so a trace is kept whole or not at all. Davy adds only the keep rate above.
- `davy connect` writes `tracesSampleRate: 0.1` into Sentry snippets and `OTEL_TRACES_SAMPLER=parentbased_traceidratio`, `OTEL_TRACES_SAMPLER_ARG=0.1` into OTel ones, with a line that says how to change it. 1.0 on a busy app is the usual way to fill a small disk.
- The rate a span was kept at is the SDK's rate when the SDK says it (`sentry.sample_rate`, from the envelope header's dynamic sampling context or the OTel `th` value of `tracestate`), times `davy.keep` when Davy's keep rate dropped some. Davy does not scale counts itself. `span_stats` gives the lowest and highest of these products over the spans it counted, a span with no SDK rate counting as 1 times its keep, as `sample_rate` (see "Span stats" and "MCP tools").
- Rejected: **tail sampling** (keep a trace because it failed or was slow). It needs every span of a trace held in memory until the trace ends, which nobody announces, across services that send at different times. Head sampling plus errors, which are always sent and always linked to their trace id, covers the "show me the failed one" case.

### Queries

One function per question, used by the tools, the CLI and the web UI. Windows (`since`, `until`) are over the span's end, as days are.

- **Trace by id.** Davy first finds the day. It takes the first of: the caller's hint (`at` on `get_trace`, an event's or a log's time); the newest error event with the trace id, through the new index on `events(trace_id)`; a log with the trace id in the hot log days. It reads that day, then goes on outward one day at a time while the last day read still holds a span of the trace, the newer side first, so both neighbours are always read. With no day found it reads the days newest first, hot or cold, stops at the first day that holds the trace and goes on outward from it the same way; a cold day is read footers and blooms first. Budget 2 s hot, 5 s cold; past it the answer says `unscanned_to` as log searches do.
- Why the day first. With no hint, a lookup over cold days reads every block a bloom lets through. At 16 bits per id that is about 1.7 false blocks per cold day of 5M spans (measured below), so about 40 over the 23 cold days of the default 30 days kept and 7 hot (estimated). On local disk a block read is about a millisecond (measured below); on an object store at 30 to 100 ms a read (estimated), 1.2 to 4 s if read one after another, close to the budget. A day from an event or a log reads three days and stays well inside the budget; `issue_context` always has the event's day.
- The query function takes the hint as `at` only. The step that finds a day from an error event or a hot log lives in the tool and CLI handlers, which hold the database and the log directory; the query layer reads only the trace directory. A hint whose three days hold no span of the trace falls back to the order with no hint, so a wrong hint costs three day reads and never an empty answer. With no hint the lookup reads the days newest first, hot or cold. The hot days are the newest but for an old day a late span made hot again, and only this order keeps `unscanned_to` true: a cut leaves unread only older days.
- A trace answers at most 500 spans, those that started first, by start and then span id, plus `total`, the number of its spans read, and, when `total` is past 500, the 20 slowest of the others, slowest first, without their attributes, so a trace of a million spans neither fills memory nor the answer. Ties in duration keep the span that started first. The hot index is read over the fast fields `end` and `dur`, 64 matches at a time with a look at the 2 s budget before each batch, keeping the 500 first and the 520 slowest addresses, and only those documents are loaded; that is the bounded reader in place of `DocSetCollector`. A span kept only as one of the slowest drops its attributes as soon as it is read, hot or cold, so a lookup holds at most 500 spans with attributes; `read_trace` keeps them. `project` is optional on a lookup, because a distributed trace crosses projects. Every span of the trace that ends after `unscanned_to` is in the answer. It is the last nanosecond of the hot day where the 2 s budget ran out, between days or inside the day's index, the newest end of the cold block where the 5 s budget ran out or the store failed, as a day's blocks are read newest `max_end` first, or the end of the day whose cold files were being opened when it ran out; when the cut falls before the days newer than a hint were read whole, it is the end of the newest day left unread if that is later. A cold file or block that may hold the trace and fails a check, or whose object is gone, is left out and counted in `left_out`, which the answer carries next to `unscanned_to`: not zero means spans of the trace may be missing anywhere, not only past a cut, and `get_trace` says so. Failing the whole lookup instead would let one bad block fail every lookup whose id its bloom lets through, false positives included. `read_trace` (one day and one project, used by tests and `examples/span_cold.rs`) keeps the same bound and fails rather than miss spans when a cold read was cut or left a file or block out.
- **Span search.** Newest first, or slowest first over the window. The query language is the log one over `name`, `service`, `op` and `attributes`, plus fields `status:error`, `kind:server`, `segment:true` and `duration:>200ms`. A search stops when the window or the limit is filled. Cold days skip blocks by kind, time, duration and the error bit.
- A search answers at most `limit` spans. Newest first reads the days of the window newest first and stops at the first day after which the limit is filled; within a day it reads the hot index by the `end` fast field, and cold blocks newest `max_end` first until no block left can hold a span newer than the oldest kept. Slowest first reads every day of the window, the hot index by the `dur` and `end` fast fields, and cold blocks longest `max_duration` first until none left can beat the shortest kept. Equal keys keep the newer end, then the higher trace and span id, so hot, cold and uploaded days answer the same spans. The hot read keeps, by key and end alone, every group of equal key and end above the lowest it keeps and at most `limit` of that one, at most twice `limit` addresses, and loads only those documents, which are then ranked as cold spans are; only more than `limit` spans of the very same key and end nanosecond can answer otherwise than cold. It looks at the 5 s budget before each 64 matches; where it cuts, `unscanned_to` is the end of that day and its cold files are not read. `limit` is at most 500.
- The query language is the log one with the default `OR` between bare terms, over `name`, `service` and `op` as raw strings and `attributes` as a JSON field. The day index has no `values` field, so a bare word matches a whole name, service or op, and an attribute value only by its path: `attributes.user:alice`, not `alice`. `name`, `service` and `op` match the whole value in its exact case, `name:"POST /checkout"`, so a `*` or a prefix on them is refused with an example of the whole value instead of matching nothing. Attributes are a flat map whose keys hold dots, `http.route` one key, so the handlers escape every dot after `attributes.` that the caller did not (`attributes.http.route:/checkout` is read as `attributes.http\.route`), and `by: attributes.http.route` groups by that key; a key with a dot written `\.` stays as written. `attributes.<key>:*` is refused, as the index cannot tell a missing key, and the refusal points to `span_stats` grouped by the key, which counts the spans without it as missing. A `values` field as logs have would make bare words find attribute values; it changes the writer and the day schema, so it is left for later. `status`, `kind` and `segment` take their names, `duration` a number and `ns`, `us`, `ms`, `s`, `m` or `h`, milliseconds without one, in a term or a range (`duration:>200ms`, `duration:[10ms TO 2s]`); they become the codes and nanoseconds the index stores before Tantivy builds the query, and a wrong name is refused with the names it can be. The raw fields of the day index (`dur`, `end`, `trace_id`, `span_id`, `parent`, `project`) are refused in the text with a message that names the argument doing their work: the project, the window and a trace by its id are arguments of the call, so a query cannot reach another project, past retention or around a lookup's bounds. Every span query text, the `query` argument and each filter that becomes a term, goes through the log query limits first (`check_limits`): at most 1,000 characters and at most 64 opening parentheses and `NOT`s together, so a deep query is refused before the parser recurses on it. The query and each filter are parsed on their own and then joined, so a `)` in the query cannot close a group around it.
- A cold block is narrowed before any attribute is read: the header by time, the error and segment bits and the longest duration; then each row by end, status, kind, segment and duration from the columns; then by the words the query requires, found in its name, service, op and raw attributes ignoring case. The rows left are put in an index in memory and run the same query, as a log search's cold rows do, unless the required fields are the whole query. A bare `*` requires nothing and is a whole query, and a duration bound below zero (`duration:<0`, `duration:{* TO 0}`) requires the empty range, so it matches no span hot or cold.
- A cut by the budget or the store answers `unscanned_to`. Newest first leaves out what it found at or before it, so the next page starts there; slowest first keeps what it found and says `unscanned_to` is the end of the day it stopped in, as every older day and the rest of that day are unread.
- **Span stats.** Groups by `name`, `service`, `op`, `project` or `attributes.<path>` and answers count, errors, error rate, p50, p95, p99, max and total duration per group. Percentiles come from a log-scale histogram of 1% relative error: one bucket for durations under 1 µs (zero included), 1,371 buckets at base 1.02 from 1 µs to about 7.15 days, and one bucket above them whose value is the group's longest span. That is 1,373 counters of 4 bytes, about 5.5 KB per group, so groups merge across segments and days in bounded memory. A group holds its first 16 buckets as a short sorted list and takes the whole array only for a 17th, so the many groups of a key with many values, most seen a few times before they are dropped, cost no 5.5 KB each.
- At most 1,000 groups are kept, by the Space-Saving rule of "Aggregations over logs", so a call holds at most about 5.5 MB of histograms. A group that comes back after it was dropped starts with the floor count but an empty histogram, so its percentiles are of the spans seen since; the answer marks it `partial: true`, and with the default sort by p95 the note says so. `other`, `distinct`, `capped` and `up_to` are as there.
- Fast fields only for `name`, `service`, `op` and `project`; an attribute group reads stored documents and is the slow path. Cold days read the columns frame only, and only segment and error blocks for segment stats. Budget 5 s with `unscanned_to`.
- Percentiles are by nearest rank: span `ceil(p · n / 100)` of the `n` counted, shortest first. A bucket answers the geometric middle of its edges, within 1% of every duration in it from 1 µs up (the bucket under 1 µs answers 500 ns), held within the group's shortest and longest span, so a group of zero durations answers 0. The top edge of the log-scale buckets is about 7.15 days (1 µs · 1.02^1371); 7 days falls in the bucket below it. A counter stops at 2^32 - 1 instead of wrapping, which takes more spans in one bucket of one group than a 5 s budget reads.
- Groups rank by `p95`, `count`, `error_rate` (errors over count, compared without division) or `total`, the larger first, ties by value. A partial group's errors, total, longest span and percentiles are all of the spans seen since it came back; only `up_to` covers the spans before.
- Days are read newest first. A hot day runs the query once per index segment and reads `dur`, `status` and the group's fast field of each match; a text group looks a term up once per segment and caches its slot in a table of at most 4,096 entries, each stamped with the term and the tally's generation, so a tally that drops groups costs the table nothing, whatever the number of terms. Cold blocks are read newest `max_end` first: from the columns frame when the query's hints are the whole query and the group is a column, else as a search reads them, rows and then the index in memory. Where the budget or the store stops at a cold block, `unscanned_to` is its `max_end`, as every block left ends at or before it, and where the budget runs out while a day's cold files are opened, a footer read costing as much as a block, it is the end of that day; a hot read looks at the budget before each 64 documents the query matches, fast fields and stored documents alike, and where it cuts, `unscanned_to` is the end of that day, as a segment's documents come in no order of time and the day's cold files end inside it. A day that changes tier under the read starts the call again within the same budget, as a grouped log count does.
- The query function takes `project`, `since`, `until`, the query text, `by`, `sort` and `top`. The tool's `service`, `segment` (default true) and other filters become terms of the query text in the handlers (`segment:true AND ...`), so a segment default reads segment blocks only. Each span counted gives its rate the way it gives its group: from the day's `rate` fast field, from a block's rate column, or from the stored attributes of a row or document. `sample_rate` is given only when every span counted had one, as a range of some of them would stand for all of them. Only a hot day or a cold block made before the rate was kept has none, through its fast fields or columns; its stored attributes still hold it, so a group by attribute always has it. Rates show to seven significant digits, so 0.1 times 0.3 reads 0.03. With no span counted there is no rate.
- Every query takes `project`, `since` and `until`. `since` defaults to `24h`.
- Every query also takes what retention keeps at the time of the call (`Kept`): a day's spans of a project past its trace days, which the writer deletes only on its next pass, and every span of a removed project, which goes within minutes, are left out of the hot index query as a clause that must not match and of the cold read file by file, so no tool, CLI command or page answers them. Without settings, as in the tests of the readers and `examples/span_query.rs`, it keeps every span. The handlers also start `since` no earlier than the first day the project keeps, or the longest any project keeps, so a call reads no day it may not answer.

Measured with `examples/span_query.rs` on 2026-12-06 on the same Mac (Apple M2 Max, 12 cores, 32 GB, macOS 26.5.1, release build, background priority through `taskpolicy -b`, load average 2 to 4, the disk 95% full). The spans are those of `examples/span_cold.rs` above, with `checkout` as the service of every segment and a `user.id` of 5,000 users on each segment. One trace writer wrote 5,000,000 spans to yesterday and 1,000,000 to each of the days 4 to 10 back, 12 million in 416.5 s, 1.4 GB hot. A writer with 3 hot days then turned the week cold in 145.6 s (720 MB on disk, most of it yesterday's hot index), and the week's cold files then went to the test object store answering each request after 30 ms (575 MB left on disk). Lookups are medians of 200 ids (40 from the store) of yesterday while every day is hot and of the day 4 back once the week is cold, and of 200 ids stored nowhere; the longest is in brackets. Searches and stats are medians of 3 runs, over yesterday while every day is hot and over the week once it is cold or in the store. Budgets are 2 s for the hot days and 5 s for the cold ones.

| Trace by id | Hot, yesterday | Cold on disk, 4 days back | Store at 30 ms, 4 days back |
|---|---|---|---|
| Found, with `at` | 16.4 ms (21.9) | 15.3 ms (24.8) | 64.7 ms (130.8), 1.1 GETs |
| Found, without `at` | 16.1 ms (32.2) | 28.1 ms (48.6) | 82.9 ms (146.0), 1.1 GETs |
| Not there, with `at` | 75.7 ms (105.4) | 23.5 ms (40.1) | 28.1 ms (152.0), 0.2 GETs |
| Not there, without `at` | 78.5 ms (98.1) | 24.0 ms (40.5) | 28.0 ms (150.4), 0.2 GETs |

| Call | Hot, yesterday (5M) | Hot, 8 days (12M) | Cold on disk, the week (7M) | Store at 30 ms, the week |
|---|---|---|---|---|
| Search `status:error`, newest 100 | 26.9 ms | 26.8 ms | 33.9 ms | 146.1 ms, 2 GETs |
| Search `status:error`, slowest 100 | 35.0 ms | 182.1 ms | 215.9 ms | 1,006 ms, 14 GETs |
| Search `attributes.user\.id:u42`, newest 100 | 28.1 ms | 26.7 ms | 5,007 ms, cut, 80 spans | 5,011 ms, cut, 64 spans, 20 GETs |
| Search `duration:>1s`, slowest 20 | 74.4 ms | 229.2 ms | 672.7 ms | 2,778 ms, 39 GETs |
| `span_stats` by name, all spans | 651 ms | 1,302 ms | 5,007 ms, cut after 5.62M | 5,003 ms, cut after 4.22M, 28 GETs |
| `span_stats` by name, segments | 93.0 ms | 213.6 ms | 703.4 ms | 3,346 ms, 51 GETs |
| `span_stats` by service, all spans, by total | 580 ms | 1,478 ms | 5,005 ms, cut after 5.80M | 5,006 ms, cut after 4.33M, 26 GETs |
| `span_stats` by `attributes.user.id`, failed segments | 364 ms | 987 ms | 111 ms | 891 ms, 14 GETs |

- Every lookup stayed far inside its budget: the longest of all was 152 ms. An id stored nowhere reads every day; with every day hot that is 8 indexes, about 76 ms or 9.5 ms a day, and a hint whose three days hold nothing costs the same, as it falls back to the order with no hint.
- A call cut by the budget ended 1.9 to 11.1 ms past 5 s, as the budget is checked between blocks; each answered `unscanned_to` and what it had read. The example marks a cut call that ends more than 250 ms past the budget as over it; none did.
- A cold attribute search reads every row of a block that the word `u42` may be in, as the header holds no attribute hints: about 0.8M rows a second here. The week holds 140 spans of user `u42`, the 100 newest of them in its 5 newest days, so newest first answered 80 in 5 s and `unscanned_to`, and the next page goes on from there. Over 8 days the 100 come from yesterday's hot index, in 24 to 27 ms in every tier.
- `span_stats` of every span of the cold week was cut after 5.6M of the 7M rows, about 1.1M rows a second from the columns frame. `examples/span_cold.rs` read a 5M day by name in 1,010 ms at normal priority, about 5M rows a second; the difference is put down to background priority, which runs the process on the efficiency cores, and was not measured at normal priority here. The segment stats, the default of the tool, read 0.76M rows in 0.7 s on disk and in 3.3 s from the store at 30 ms, 51 GETs.
- Hot fast fields took 1.3 to 1.5 s for every span of 12M hot spans. A server keeping 7 hot days of 5M spans would read 35M in about 4 s (estimated); more hot spans are cut by the budget at the end of the day it ran out in, as "Span stats" above says.
- The tables are of the run before the hot reads looked at the budget. A second run on the same day, after they did, on freshly written spans: the stats of every span of 12M hot spans took 1,603 and 1,642 ms. The slowest 20 spans over a second took 35 to 55% longer in every tier, 115 ms on the hot day, 320 ms over 8 hot days, 922 ms cold and 3,765 ms with 53 GETs from the store; the cause was not looked into. The cold stats by `user.id` took 72 ms. The cold and store lookups were 15.9 to 79.8 ms at the median and 143 ms at the longest (its hot lookups were not recorded); every cut call still stopped within 9 ms past 5 s with `unscanned_to`, and every other call was within 30% of the tables. At that rate 35M hot spans take about 4.7 s (estimated).
- The writer took about 28,800 spans a second through the whole run at background priority, commits included, against 124,000 at normal priority ("Memory"). While the week turned cold it logged that free disk was below its floor, then 5% of the 926 GiB volume with no upper bound; that refuses new spans only, and the example wrote none then.
- `user.id` has 5,000 values, so its groups are capped at 1,000 and which users are kept depends on the order spans are read in. Run twice on the same spans, the first group of the hot day had a p50 of 632 ms and then of 292 ms, most likely as the writer's commits, and so the index's segments, differed between the runs. The first group by name and by service had the same percentiles in every tier and in both runs, cut calls included.

### MCP tools

Three tools, all of level `read` in the `access::need` table, so a read token sees them. They take the server from 18 tools to 21. The tools, `davy trace`, `davy traces` and the trace page answer what `traces::view` builds, so each reads the same spans under the same rules.

| Tool | Input | Output |
|---|---|---|
| `get_trace` | `trace_id`, `at?` (a time near the trace, RFC 3339), `span_id?`, `project?` | The tree, roots first, each span as `{id, parent, depth, name, op?, service?, project?, start_ms, duration_ms, status, kind}` with `start_ms` from the trace's first span, at most 500 spans, plus `segment: true` on the root of each service's part, and `start` (RFC 3339) of the trace's first span at the top. `project` is the project's slug, given only when the trace holds spans of more than one project: Sentry spans have no service, so the project is what tells the apps of a distributed trace apart. Attributes only on segments and error spans. `errors`: up to 20 error events of the trace, oldest first (id, issue, title, span, at, and project when they are of more than one). `logs`: up to 100 logs with the trace id from an hour before its first span to an hour after its last, oldest first, with `logs_cold` when that read cold days. `truncated` with the span count when past 500, and the 20 slowest of the rest named. `unscanned_to` when the budget or the store cut the lookup, and `left_out` when cold files or blocks that may hold the trace failed a check, so an agent never reads a trace with spans missing as whole. With `span_id`, `{trace_id, span}`: that one span with `project`, `end` and every attribute, event and link; a span past the 500 answered is refused with a message that says so. With `at` the trace is read outward from that day until a day holds none of it, so a trace with an empty day between its days is read on one side only; the tool's description says so, and a second call with `at` near the other part reads it. |
| `search_spans` | `query?`, `project?`, `service?`, `name?`, `status?`, `min_duration_ms?`, `segment?`, `since?`, `until?`, `order?` (`newest` or `slowest`), `limit?` (1 to 500, default 50, a larger one cut to 500) | `{spans, cold?, unscanned_to?}`: spans as `get_trace` gives them, with `trace_id`, `project` and `end` (RFC 3339) in place of `depth` and `start_ms`, and `cold` and `unscanned_to` as `search_logs` gives them. `service`, `name` and `status` are added to the query as quoted terms, so a value cannot add a term of its own; `segment: false` matches the other spans. |
| `span_stats` | `by?` (`name` default, `service`, `op`, `project`, `attributes.<path>`), `query?`, `project?`, `service?`, `segment?` (default true), `since?`, `until?`, `sort?` (`p95` default, `count`, `error_rate`, `total`), `top?` (1 to 100, default 20) | `{total, groups: [{value, count, up_to?, errors, error_rate, p50_ms, p95_ms, p99_ms, max_ms, total_ms, partial?}], other, missing, distinct?, capped?, sample_rate?: {low, high}, cold?, unscanned_to?, note}`. `segment: false` counts every span. Percentiles carry the histogram's 1% error, and counts are of the spans stored, never scaled, which the answer says once in `note`. `sample_rate` is the lowest and highest rate the spans counted were kept at, the SDK's sample rate times Davy's keep rate, so `count / high` to `count / low` estimates the spans sent. A span whose SDK sent no rate counts as 1, so the estimate is then a lower bound. It is left out when no span was counted, and when some were stored before Davy kept the rate (a hot day or a cold block of 0.5.x read by its fast fields or columns), as a rate the read cannot stand behind is worse than none; `note` then says why. `davy traces --stats` ends its first line with `, kept at a rate of L to H`, or `of R` when they are equal. |

- Outputs are compact JSON in the style of the log tools: durations in milliseconds with three decimals, ids as hex, no null fields.
- `get_trace` finds errors through the new index on `events(trace_id)`, and logs through the log search the way `issue_context` does already (`trace_id:<id>`).
- Every tool takes `project` as a slug and refuses a project being removed, never starts before the first day the project keeps (or the longest any project keeps without one), and caps each text at 1,000 characters. Tokens reach every project, so leaving `project` out reads them all for any caller. The query text cannot name the raw index fields (see "Queries"), so it cannot reach past those rules.
- `schema` gains the span query fields and `project_status` gains `last_span` (ns, null before the first). The read has a 1 s budget; a read cut before it finds a span, or one that fails, leaves `last_span` out and is logged, so a span read never fails the status. `usage` counts spans: each project's `signals` gains `spans`, records and raw bytes received by UTC day, and the project gains `spans_stored`, the spans `trace_days` counts on the index days from the window's first day to tomorrow and their weight, as `logs_stored` counts lines, and `traces_days`, its trace retention. `davy usage` prints `spans` and `spans_stored` rows and `traces N days` on the line of what a project keeps, and the usage page a Spans and a Spans stored column and the trace retention. `GET /ui/api/usage/days` counts spans in `accepted`, and in `stored` the weight `trace_days` counts on the day of the index, a span indexed for tomorrow on today, not the bytes received. Each project's `limits` gains `spans`, `spike.spans`, `refused_spans_today` and `traces_off_refused_today` once the project sets spans or stored or refused one today, and the line of limits `davy usage` prints their span parts. `basis.traces` is `null` without spans, as `basis.errors` is without errors. The disk forecast has the trace part already; the savings view names no spans.

### `issue_context`

`issue_context` gains `trace`, from the latest event's `contexts.trace`:

```json
"trace": {"trace_id": "4bf92f...", "root": {"name": "POST /checkout", "service": "api", "duration_ms": 1840.2, "status": "error"},
          "spans": 37, "error_span": {"id": "00f067aa...", "name": "SELECT orders", "duration_ms": 1502.7},
          "path": ["POST /checkout", "OrderService.place", "SELECT orders"],
          "slowest": [{"name": "SELECT orders", "duration_ms": 1502.7}], "more": "get_trace"}
```

- `error_span` is the span named by the event's `contexts.trace.span_id`, `path` its ancestors from the root, `slowest` the 5 slowest spans. No spans stored for the trace (not sampled, or retention) gives `trace: {"trace_id": ..., "spans": 0}`, so the agent knows not to ask.
- The lookup starts at the event's day, so it reads three days at most unless the trace goes on past them. It has its own 1 s budget inside the call; past it, `trace` says `unscanned_to` and the rest of the context is unchanged. `left_out` and `cold` come as `get_trace` gives them. A span read that fails, as when the trace directory does not open, gives `trace: {"trace_id": ..., "spans": 0, "note": "the spans were not read: ..."}` and is logged; the issue, its events and its logs still answer. An event whose `contexts.trace.span_id` is no span id (a number, or text that is not 16 hex digits) names no span, in `issue_context`, `get_trace`, the CLI and the page.
- It reads the spans of every project, as a distributed trace crosses them, none of a project being removed. `root` has no `service` when its spans carry none, as Sentry spans do; `slowest` holds fewer than 5 when the trace has fewer spans, and `error_span` and `path` are left out when the event names no span the lookup read. `davy context` takes `--trace-retention-days`, as `davy usage` and `davy doctor` do, and gives the same `trace`, read the same way within the same 1 s, `more: "get_trace"` included, as it prints what `issue_context` answers; a span index that does not open is the same note in `trace`, not an error. `more` stays: `davy trace <trace_id>` is the CLI's way to the whole trace, and the JSON stays one answer for agents at the CLI and over MCP. `schema` says what `trace` holds.

### CLI

- `davy trace ID [--at T] [--span SPAN_ID] [--project SLUG] [--json]` prints the tree as indented lines: offset, duration, status, service or project, name, then a line per error event and per log. `--span` prints that span with a `key=value` line per attribute. `--json` prints what `get_trace` answers.
- `davy traces [QUERY] [--project SLUG] [--service S] [--name N] [--status error] [--min-duration 200ms] [--segments] [--since 24h] [--until T] [--order newest|slowest] [--limit N] [--json]` prints one span per line: end, duration, status, project, service, trace id, span id, name. `--json` prints what `search_spans` answers.
- `davy traces --stats [--by name|service|op|project|attributes.PATH] [--sort p95|count|error_rate|total] [--top N] [--all-spans] [--json]` prints a summary line and a tab-separated table, a count as `a..b` where a capped read leaves it between the two. `--json` prints what `span_stats` answers.
- They take `--trace-retention-days` when the server runs with another, as `davy usage` and `davy doctor` do. What a read left out (`unscanned_to`, `left_out`, the cold note, a truncated tree, the percentile note) goes to stderr, so stdout stays rows. They open the database read-only and answer through `traces::view`, under the same rules as the tools.
- They open the data read-only, so they run next to `davy serve`, as `davy logs` does.

### Web UI

- One page, `/traces/{trace_id}?at&project&span`: a waterfall of the spans, a bar per span on one time axis with ticks of 1, 2 or 5 times a power of ten, indented by depth, 14 px a level but never past 40% of the name column, a click opens the span in a side panel; below 1240 px wide the panel is a sheet over the foot of the page, shown only while a span is open, with a Close button. The errors and logs of the trace below it. An error span's bar is striped in the error colour and its row carries the error mark with the word, so it never rests on colour alone. The panel shows what the row knows at once and asks `/spans/{span_id}` for every attribute once the cursor rests 120 ms, so j held down sends no read per row. `span` is in the URL, so a link shows the span its sender opened, scrolled into view once; a span not among the rows, such as one a log line names but that was never stored, gets a sentence in the panel, and one past the 500 is said to be listed below. A span read that fails says so in the panel, in its own words for a `404`, and the panel keeps what the row knows. j and k move through the spans, and the arrow keys too from a row, Esc closes the panel. Only the open row, or the first, is in the tab order, so Tab goes on to the panel. Each row is a button named by the words it shows (name, the service of an entry span, the error mark, the duration) with the service of a child span, its depth and its start added as hidden text, so what is seen is part of what is heard.
- When `total` is past the 500 spans shown, a note above the waterfall says how many there are, and the slowest of the rest are listed below it. They are not among the 500, so they open no panel: `/spans/` answers `404` for them. `unscanned_to` and `left_out` each get a sentence in the same note. The errors link to their event on the issue page and to their span; the logs open as on the log page, and "Search them in Logs" opens the log search for `trace_id:` over `logs_from` to `logs_to`. Errors and logs are counted as read, at most 20 and 100, and say so at the cap rather than guessing a cut.
- Every trace id the UI shows links to the page.
- The page and its styles are in the main bundle, not loaded when opened as the usage page is. A second lazy page made the bundler split the code both lazy pages share with the main bundle into one more chunk, which the first visit loads too: 4.8 KB more with Brotli, against 2.7 KB for the page itself. Measured with `scripts/ui <dir>`, which runs `vite build` and then `node scripts/ui-pack.mjs <dir>`, the first visit's script as it prints it, once with the page lazy and once in the main bundle. A span click reads the whole trace again under one of the 8 places, as the span route finds its span through the trace lookup; a span read by its own lookup waits for real use to show it is needed. Its class names that other pages use too (`.rl`, `.tl`, `.wn`) are scoped to the page's `#vtrace`.
- `GET /ui/api/traces/{trace_id}?at&project` answers `TracePage`: what `get_trace` answers, from the same `traces::view` call, with its logs as the log page's `LogLine`s, `logs_from` and `logs_to`, the range in nanoseconds the logs were read from, for the link to the log page: an hour either side of the spans, else of the error events, else of `at`, so a trace of an app that sends no spans still links its logs over their time, and `logs_cut`, the log page's `ColdCut`. `GET /ui/api/traces/{trace_id}/spans/{span_id}?at&project` answers `SpanPage`, the span with `project`, `end` and every attribute. Ids that are no ids and an `at` that is no time answer `400`; an unknown project, one being removed and a span not among the 500 answered `404`. A trace found nowhere answers `200` with no spans and `total` 0, as `get_trace` does. Each read holds one of the 8 places of the log search, so a ninth at once answers `429` with `Retry-After: 1` and "too many trace reads at once". Neither route takes query text, so the query limits do not apply to them.
- Linked from an event's trace id on the issue page and from a log line's trace and span ids, each with its time as the `at` hint; the log line's link opens its span. An id that is not 32 hex digits, or all zeros, stays text.
- No span search page and no stats page in this milestone. Agents are the main users; the CLI and the tools cover search and stats, and a search page needs filter design that waits for real use.

### Migration 33

- `projects` gains `trace_retention_days INTEGER CHECK(trace_retention_days BETWEEN 1 AND 36500)`, `traces_keep REAL CHECK(traces_keep BETWEEN 0 AND 1)`, `quota_spans INTEGER CHECK(quota_spans >= 0)` and `spike_spans INTEGER CHECK(spike_spans >= 0)`, all `NULL`: server default retention, keep every span, the server's default span quota, default spike rate. `quota_spans` 0 is no quota.
- The table `trace_days(day, project_id, spans, bytes, cut, PRIMARY KEY(day, project_id))`.
- `removed_projects` gains `traces_cut INTEGER NOT NULL DEFAULT 0`, 0 on every row already there too (above).
- The table `server_defaults(name TEXT PRIMARY KEY, value INTEGER CHECK(value >= 0)) WITHOUT ROWID`, with the row `span_quota` that `davy serve` writes at start: its default span quota, `NULL` for none (above).
- `CREATE INDEX events_trace ON events(trace_id) WHERE trace_id IS NOT NULL`. On a large database the build reads every event row once. It runs inside the migration, as earlier index migrations do. Measured on 2026-12-04 on an M2 Max (Mac14,5, 32 GB) with a load average of 4: `error_footprint store` built a store of 1,000,000 events (10 issues of 100,000 Sentry Node events, past two rounds of retention, 310 MB), each event given a random trace id by SQL, taken back to schema 32 with the migration's undo, then `error_footprint upgrade` ran migration 33 in 2.71 s and 4.31 s in two runs on copies of that file. The index took about 10,100 pages of 4 KiB, 41 MB, or 41 bytes per event that has a trace id. The upgrade, like every migration, waits for the old server to stop.
- Nothing else is rewritten. An older Davy refuses a database at schema 33, as it does every newer schema.

### Upgrade notes (for the CHANGELOG)

- SDKs keep the old 24 h rate limit for transactions and spans until it expires or the app restarts. Traces start arriving within a day of the upgrade without any change.
- Apps that set `tracesSampleRate: 1.0` long ago and never saw it cost anything will start sending every span. The default span quota of 5,000,000 a day per project bounds it, and the default spike rate bounds the first hour. The upgrade note says to look at `davy usage` the next day, and to set `--keep` or lower the rate.
- A project that never wants spans: `davy project traces <slug> --keep 0`, which tells SDKs to hold back spans for an hour at a time.
- OTel exporters that got `404` from `/v1/traces` start succeeding.

### Tested end to end

- `e2e/capture-traces.mjs` captures fixtures from real SDKs against a recorder, as the log captures did: `@sentry/node` 10 static (`transaction`), `@sentry/node` 10 with `traceLifecycle: 'stream'` (v2 span container), `@sentry/browser` 10 with a standalone web vital span (single `span` item), and OTel JS `sdk-trace-base` with `exporter-trace-otlp-proto` and `exporter-trace-otlp-http`, with fixed ids and times so both encodings carry the same spans. Fixtures: `sentry-node-10-traces`, `sentry-node-10-stream`, `sentry-browser-10-span`, `otlp-traces-proto`, `otlp-traces-json`. The adapters need them from step 2, so they were captured there. The `transaction` items the log captures already hold (`sentry-node-10`) are tested too. The older `transaction` shape of `@sentry/node` 7 (`sentry-node-7-transaction`) was captured in step 14 with the Python fixture; the inline tests of step 2 covered its fields until then. The adapters' unit tests run on them, each with its envelope header so the sample rate is read too. The capture drops each item's `os`, `device` and `culture` contexts, the capture machine's profile, which no adapter test reads, and stores the length of the body it wrote, unzipped.
- `e2e/traces.mjs`, run by `e2e/run.sh` against the release binary: an app sends a request that calls a database and throws, with a log line inside. It checks `get_trace` (tree, the error, the log), `search_spans` with `status: error` and `order: slowest`, `span_stats` by name, `issue_context.trace`, `davy trace ID` and the trace page's HTML. Then it restarts with `--hot-days 1` on spans two days old and checks the same trace from cold files.
- `e2e/traces.spec.ts`, run by `e2e/run.sh` since step 13: `e2e/send-trace.mjs` sends a checkout trace over two projects, its logs and its error event, and the browser checks the waterfall, the error in words, the panel and its attributes, j, k and Esc, the links to and from the error and the logs with the range of the log search, a log whose span was never sent, a second trace of 505 spans for the cap note and a span past the 500, the sheet on a 390 px phone, a trace found nowhere, and axe in both schemes. `e2e/run.sh` waits until `davy trace` shows the 10 spans, the 4 logs of both projects, the event and the 505 spans before the browser opens, and stops with a reason when they never come.
- sentry-python 3.0 streams by default, so a Python fixture of its v2 container (`sentry-python-3-spans-v2`) was captured in step 14 next to the JavaScript ones. Go fixtures follow when its streaming format settles.

### Out of scope

- Profiles, replays and metrics (`trace_metric` items stay dropped). Profiles and replays keep their 24 h rate limit.
- A full APM UI: service maps, flame graphs, dashboards, span search and stats pages.
- Tail sampling (see Sampling).
- Normalizing span names (`SELECT * FROM t WHERE id = 1` to `... = ?`). The SDKs send parameterized names; raw ones group badly until a later milestone.
- OTLP exception events becoming issues.
- Drop rules for spans. The keep rate and the quotas bound volume until there is a measured need.
- Rollups, and following span links to other traces.

### Implementation plan

Each step is one commit and ends in a test that passes. The routes stayed closed until step 14: until then `davy serve` answered spans with the old 24 h rate limit and `/v1/traces` with `404`, unless the hidden flag `--unstable-traces` was set, which only tests and `examples/` set. So no release between the steps stored spans that retention, usage, backup or the cold tier did not yet handle. Step 14 removed the flag.

1. **Span model and limits.** `src/traces/mod.rs` with `Span`, `AttrValue`, the id and timestamp helpers and the limits. Ends in unit tests of each limit.
2. **Sentry adapters.** `transaction`, single span and v2 container parsing into typed structs, `Item.content_type`, `RawHeader.trace` and its sample rate. Ends in fixture tests for each shape, the mapping table row by row, and a counting-allocator test that sets the span budget's charge per byte.
3. **OTLP adapter.** Protobuf and JSON through `opentelemetry-proto` with the `trace` feature, segment detection, resource attributes on segments, cost walk and its charge ("Memory"). Ends in fixture tests, a test that both encodings give the same spans, the costly shapes in `tests/span_heap` and the `otlp_spans` fuzz target.
4. **Trace store and writer.** Schema, `TraceWriter`, day indexes by end, commit cadence, the writer's limits, the free-disk floor, and `examples/span_ingest.rs` measuring ingest with a log writer beside it and the resident memory of both writers at their limits. Ends in a test that writes and reads back a trace across midnight.
5. **Ingest path, behind `--unstable-traces`.** `Disposition::StoreSpans`, `/v1/traces`, `partial_success`, `Signal::Spans`, the span budget, spans queued last in `accept`, span scrubbing (`Policy::spans`, `Policy::unmetered`) with the project's rules passed to `otlp::parse` for resource attributes and the attributes of events and links and `Batch::recount` after scrubbing, the trust boundary row. The 10,000 spans counted across the items of an envelope; an OTLP request charged `charge(len)` before its walk, then its price. `Batch` gains the `davy_out_of_window` count, which needs the project's retention and the clock the pure adapters do not have, and counts by category, `transaction` or `span`, for the outcomes. Spans outside the window are dropped before the queue, so the writer never makes a day far off: in step 4 an end of `i64::MIN` makes `data/traces/1677-09-21/`. A constant assertion that the trace queue's bytes are at least `SPAN_MEMORY`, and a `TooLarge` from the trace queue answers `413` (an envelope's spans `davy_too_large`), never `429`, as for logs: retrying the same batch never helps. Ends in HTTP tests for each source and each refusal code, a test that an envelope with an error and spans answers `200` and stores the error with the trace queue full, and a test that a 10 MiB container leaves the shared budget whole.
6. **Migration 33.** Columns, `trace_days`, `removed_projects.traces_cut`, the events index and its timing. `trace_days` joins `OWNED` here, with the rows retention cut, as `log_days` has: the test that `OWNED` covers every table with a `project_id` column holds from the commit that adds the table. Ends in a migration test on a store at schema 32 with a removal in progress.
7. **Quotas and spike.** The gate's arrays of three, `--span-quota-default`, `davy project quota --spans`, `--spike-spans`, the reasons and client report counts. The quota counts spans, and a segment stores the resource it shares, so the default quota of a project whose segments carry a resource of 63 KB is about 130 GB a day at the 26 KB a span measured in step 4 ("Memory"), which only the free-disk floor stops; this step measures the largest resource a request keeps and says in the design whether the quota stays a count. Ends in tests that a refused transaction counts 1 and n+1 and that the default quota holds.
8. **Keep rate.** `davy project traces --keep`, `davy.keep` written as a mark past `Attrs::put`, `--keep 0` and its rate limit. Ends in a test that keep is consistent per trace across projects and that `davy.keep` is stored.
9. **Retention and removal.** `--trace-retention-days`, per project, `set_retention traces_days` and its ledger summary, `TraceLock` and the deferred change, the cut, `traces_cut` and the forget query. Ends in retention tests on two days and two projects, a test that error ingest goes on while a cut holds `TraceLock` and a trace retention change waits, and a removal test that forgets the project only after both passes.
10. **Usage, forecast, doctor and backup.** `trace_days`, disk categories, forecast basis, doctor check, the second pause gate. The trace writer's beat calls `wrote` and `failed_write`, as the SQLite writer's does, so a disk that fails span writes shows in `/healthz` (the log writer's beat does not either today). The disk categories count bytes, not spans: a segment stores the resource attributes it shares as its own, so a project that sends heavy resources on every segment writes far more than the bytes per span the forecast assumes ("Disk"). Ends in a test that backs up while logs and spans are being written, restores, and opens every restored log and span day.
11. **Cold span files.** Layout with the three kinds of block and the two frames, bloom, header bits, conversion, search, retention and removal of cold files, upload to object storage and stubs, fuzz target, `examples/span_cold.rs` measuring size, trace lookups with and without a day, and cold `span_stats` over segments and over all spans. Ends in the same crash and late-span tests the log cold tier has, and a removal test over hot, cold and uploaded days.
12. **Queries.** Trace lookup with the day first and `at`, a bounded collector in place of `read_trace`'s `DocSetCollector`, which gathers every match of a trace id and project, span search, span stats with the histogram, the 1,000-group cap and `partial`. Ends in tests against exact percentiles within 1%, of zero durations and spans over 7 days, and of a group that comes back after it was dropped. The 5 s and 2 s budgets are checked by `examples/span_query.rs` on a generated day of 5M spans and a week of cold days, not by a unit test: a fixture of a few spans would pass any budget.
13. **MCP tools, CLI and web UI.** `get_trace` with the day found from an error event or a hot log when the caller gives no `at`, `search_spans`, `span_stats`, the access rows, `issue_context.trace`, `schema`, `project_status`; `davy trace`, `davy traces`, `--stats`; the waterfall page and its links. Ends in MCP tests per tool, an access test that a read token sees them, CLI tests on a fixture data directory, and a UI test of the page with a fixture trace.
14. **Open the routes, end to end and docs.** The flag goes, `RATE` drops transactions and spans, `e2e/capture-traces.mjs`, `e2e/traces.mjs`, README, the CHANGELOG entry with the upgrade notes, among them that a stop timeout shorter than the writers' close, up to 25 s measured in step 4, loses accepted spans (`docker stop` waits 10 s by default), the roadmap. Ends in `e2e/run.sh` passing.

### Settled questions

- Service of a Sentry span. Sentry SDKs send no `service.name`, so the span's service stays empty. Taking the project slug would blur a project with several services, and `span_stats` groups by name by default, which needs no service.
- Scaling by sample rate. Counts in `span_stats` are of stored spans and never scaled. The answer gives the lowest and highest rate the counted spans were kept at, the SDK's times Davy's keep, as `sample_rate`, so an agent that wants real traffic scales the counts itself and knows it estimates; its `note` says the counts are never scaled.
- Percentile error. 1% is right for an agent that asks which operation got slow. Exact percentiles cost memory that grows with the spans matched, for a digit no decision depends on.
- Default retention. 30 days, the same as logs, so one number answers how long Davy keeps a request's story, and the forecast shows what it costs.
- OTLP exception events stay span events in this milestone and open no issue. Turning them into issues is its own change, with grouping and the duplicates of a service that sends both.
- The 10 MiB cap for v2 containers stays. It follows the SDK's buffer, and a smaller cap would refuse what the SDK sends by design. What changed is how a container is parsed: into typed spans under a span budget of its own (see "Memory"), so its size costs spans, not errors.

## A public status page

Milestone 6 left status pages out. This section plans them. A status page is a page for the people who use an app, served by the same binary and built from the uptime monitors Davy already runs. A person or an agent writes the incident text, and a person decides what the public reads.

### What an operator gets

- `davy status page add acme --title "Acme"` makes a page at `/status/acme`. `--host status.acme.com` serves it at the root of that host name too, behind the operator's TLS proxy.
- `davy status component add acme 4 --name "API"` puts monitor 4 on the page as the component "API". Only monitors put on a page show, each under the public name given, never the monitor's own name. The component's history starts on the day it is added. `--with-history` takes in the older days Davy still holds, up to 29.
- The page shows the overall state, each component's state now, 90 day bars with the uptime of those days, open incidents with their newest updates, scheduled and running maintenance, and the incidents of the last 14 days. One page per notice keeps its whole story.
- `/status/acme/status.json` gives the same as JSON and `/status/acme/feed.atom` as an Atom feed of published updates. They are the subscriptions of this milestone. A reader, a chat bot or another agent polls them.
- An agent reads the page and drafts incidents, updates and maintenance over MCP. A draft is never public. A person publishes it with `davy status publish` or from the web UI. An agent publishes only with a full token a person unlocked for publishing, a separate unlock from the one for destructive changes.
- No JavaScript on the public page. It is one HTML document with its styles inline, cached in memory and served without a database read, so a page that a thousand readers reload during an outage costs Davy what serving static bytes costs.
- Search engines may index the page. Davy sends no robots rule, and drafts are never reachable.

### Data shape

```rust
// src/status/mod.rs
pub struct Page { id: i64, slug: Slug, title: Text<120>, host: Option<StatusHost>, feed_tag: String, version: i64 }
pub struct Component { id: i64, page: i64, monitor: i64, name: Text<60>, group: Option<Text<60>>, description: Option<Text<200>>, position: i64, history_from: Day }
pub struct Notice { id: i64, page: i64, kind: Kind, title: Text<120>, impact: Impact, starts_at: i64, ends_at: Option<i64>, published_at: Option<i64>, components: Vec<(i64, Effect)> }
pub struct Update { id: i64, notice: i64, state: NoticeState, body: Text<2000>, author: Author, change: Option<Change>, created_at: i64, published_at: Option<i64> }
pub struct Change { impact: Option<Impact>, components: Option<Vec<(i64, Effect)>>, window: Option<(i64, i64)> }

pub enum Kind { Incident, Maintenance }
pub enum Impact { None, Minor, Major, Critical }
pub enum Effect { DegradedPerformance, PartialOutage, MajorOutage, UnderMaintenance }
pub enum NoticeState { Investigating, Identified, Monitoring, Resolved, Scheduled, InProgress, Completed }
pub enum ComponentState { Operational, DegradedPerformance, PartialOutage, MajorOutage, UnderMaintenance, NoData }
pub enum Author { Person { name: String }, Cli, Admin, Token { name: String } }
```

- The values of `Impact`, `ComponentState` and the incident and maintenance states are the ones the widely read status JSON formats use (`operational`, `degraded_performance`, `partial_outage`, `major_outage`; `investigating`, `identified`, `monitoring`, `resolved`; `scheduled`, `in_progress`, `completed`; impact `none` to `critical`). A reader written for those formats understands Davy's values without a table.
- `Slug` is 1 to 40 characters of `a-z`, `0-9` and `-`, not starting with `-`. `Text<N>` is trimmed text of 1 to N characters with no control character other than a line break, no bidirectional mark, embedding, override or isolate, and none of U+200B, U+2060 and U+FEFF, so a person reads a title in the order of its bytes and sees every character. Joiners stay, as emoji and some scripts need them. The parser refuses longer text rather than cutting it, as a cut sentence in public reads as a mistake. `Day` is a count of days since 1970-01-01 UTC.
- `StatusHost` is a DNS name of 1 to 253 characters, lowercased, without a port or a trailing dot. It refuses an IP address, `localhost` and every name ending in `.localhost`, the host of the public URL, and every host the web UI guard or `/mcp` allows (`localhost`, `127.0.0.1`, `::1` and the public host, `src/ui/mod.rs` and `src/mcp.rs`). So a status host never shadows the web UI, MCP or `/healthz` for a caller that reaches them today. A page whose host later becomes the public URL's host, by `davy setup --public-url`, links under the public URL at `/status/SLUG`, as the web UI serves that host.
- The parser checks that a notice's states fit its kind. An incident takes `investigating`, `identified`, `monitoring` and `resolved`, a maintenance `scheduled`, `in_progress` and `completed`. An incident's effects are the first three of `Effect`, a maintenance's effect is always `under_maintenance`. A notice names 1 to 100 components of its own page. A test covers each refusal.
- An update is a draft until it is published. A notice is a draft until its first update is published. Publishing sets `published_at` on the update, and on the notice when it is the first, in one transaction. A draft's id is always an update id. Discarding the only update of an unpublished notice removes the notice too.
- The updates of a notice are ordered by `published_at`, then id. Publishing sets `published_at` to the later of the clock and one millisecond past the notice's newest `published_at`, so a clock that steps back cannot reorder them and the update published last is the newest. The notice's state is the state of its newest published update.
- An update may carry a `Change`: a new impact, a new list of components and effects, or a new maintenance window. Publishing applies it to the notice. Drafts carry no change of their own notice until then.
- An incident's `starts_at` is the publish time of its first update. A person may give an earlier time at the CLI or in the web UI, no earlier than 29 days back. An agent cannot set it. The incident is open until an update says `resolved`, and a later update with another state opens it again. `ends_at` is the time of the newest `resolved` update while the incident is resolved, and empty while it is open.
- A maintenance notice has a planned window, `starts_at` to `ends_at`. Its state follows the clock: `scheduled` before the window, `in_progress` inside it, `completed` after it. An update that says `completed` ends it early and sets `ends_at` to its publish time. An update's `Change` moves the window. Neither needs a write when the clock passes a boundary. A publish that sets or changes the start, the end or the components of a window that starts before its publish time needs a person, no earlier than 29 days back. An MCP publish refuses it, as a window in the past takes measured down time out of the uptime. An update that keeps all three, or says `completed` and so only shortens the window, needs no person.
- `feed_tag` is set once, when the page is made, from the page's host or else the public URL's host and the day, as `status.acme.com,2026-12-01`. Later changes of the host keep every feed id the same.

### What the public sees of a component

- **Its state now.** It comes from the monitor. `Up` and `Failing` are `operational`, as `Failing` is one failed check that the next check confirms or clears, and a flapping page is worse than a page a few seconds late. `Down` is `major_outage`, set without a person, so the page shows an outage within a second of the writer storing it. `Pending` is `no_data`. A published open incident that names the component makes it at least as bad as its effect. A running published maintenance that names it makes it `under_maintenance`, in place of what its monitor says.
- **When it shows `no_data` whatever its monitor says.** When its monitor takes check-ins from a DSN (see below), and when the monitor's project is marked for removal, as its checks stop at once.
- **The page's state** is the worst of its components in this order: `major_outage`, `partial_outage`, `degraded_performance`, `under_maintenance`, `operational`. `no_data` ranks below `operational` and counts only when every component has it. An incident's `impact` is a label on the incident and changes no state, which only effects do.

| Page state | Words | `indicator` |
|---|---|---|
| `major_outage` | Major outage | `critical` |
| `partial_outage` | Partial outage | `major` |
| `degraded_performance` | Degraded performance | `minor` |
| `under_maintenance` | Under maintenance | `maintenance` |
| `operational` | All systems operational | `none` |
| every component `no_data` | No data yet | `none` |

- **Its last 90 UTC days.** One bar per day (see "History").
- **Its name, group, description and position**, as given. The monitor's name, id, URL, keyword, heartbeat token, response times and incident reasons never leave the server through a status route. The reasons hold error text such as a connect error, and the names are often internal.
- A component's id in the JSON is the component's own id, not the monitor's.

Only some monitors can be components. An HTTP monitor is checked by Davy itself, and a heartbeat with a token is driven only by whoever holds the token. A monitor made by a check-in (`source` `sdk`) or one with a `slug` takes check-ins from anyone who holds the project's DSN, which ships inside every browser bundle. A stranger could then paint the public page green or red. `davy status component add` refuses such a monitor and says why. `davy monitor edit --slug` refuses to give a slug to a monitor behind a component and names the pages. The view treats a component whose monitor has a slug or source `sdk` as `no_data` with no bars and no uptime, so a row changed by hand or by a later code path cannot open the hole. `davy monitor edit --url` and `--project` keep the component and its history, as the component is the public thing.

One monitor may sit on several pages, each as its own component. What comes from a page's notices, maintenance and declared effects, is kept per component, so one page's notices never change another page.

### History

Check rows and resolved monitor incidents are kept 30 days ("Monitors" in milestone 6, and "Bounds" under "Cron check-ins"), and a page shows 90. So the writer keeps a daily rollup of each monitor behind a component, made before the rows it reads expire.

- **One function.** The rollup is a fold over one monitor's checks and incidents in time order, for one UTC day `[d, d + 1)`, with the maintenance windows of each component on the monitor. Checks of one monitor are stored in the order of their `at`, as a monitor stays busy until its result is stored. The same fold makes the stored rows and the days the view computes live, so the two cannot disagree.
- **The parts of a day.** The fold splits each component's day into disjoint parts in this order: unseen, then maintenance, then down, then up. A millisecond belongs to the first part that claims it.
  - *Unseen*: before the monitor existed or before it was first seen, and for an HTTP monitor each gap between two checks longer than three times the largest interval in force during the gap, past its first interval. A check is due by the interval in force when it is due, so a gap in which `davy monitor edit --every` raised the interval is judged by the raised one. That gap is a Davy that was not running. It is unseen even while an incident is open, as no check ran, and the page says the history is measured by this server. A heartbeat is unseen until its first stored check row, as an HTTP monitor is. Each ping stores a check row (`record` in `src/monitor/store.rs`), so the fold reads both kinds the same way. `record` also keeps the time of the monitor's first check in `monitors.first_check_at`, which the migration fills from the oldest check kept or else the last check. A day with no check before it is unseen up to its first check when `first_check_at` is empty or not before the day, and otherwise judged alone from midnight, as the checks before it expired. So a day's value does not depend on when it is rolled, also for a heartbeat never pinged. A heartbeat that was down when Davy stopped stays down until the next ping, as its incident stays open.
  - *Maintenance*: the overlap with the windows of the component's published maintenance.
  - *Down*: the overlap with the monitor's incident spans, an open incident counting to the end of the day, as `uptime` in `src/ui/monitors.rs` counts them.
- **The interval in force.** Migration 34 adds `monitor_every(monitor_id, since, every_s)`. `davy monitor add` and `davy monitor edit --every` write a row in their transaction, and the migration writes one with `since` 0 for every HTTP and heartbeat monitor. So a change of interval judges each gap by the intervals of its time, also in a backfill. The sweep deletes a row once a newer row of its monitor is older than 30 days.
- **Midnight and the oldest day.** A gap across midnight is split at midnight, and each part is unseen when the whole gap passes the threshold. The fold of day `d` reads the last check before `d` and the first check from `d + 1`. When the check before `d` is gone, the stretch from midnight to the day's first check is judged alone. The deletes keep each monitor's last check before the oldest day whose checks are kept, and the interval in force at it, so that day rolled again judges its first gap with the same check as before.
- **Clock steps.** Every span is clamped to 0 or more and to the day, so a clock that steps back cannot make a negative span.
- **What is stored.** `status_daily(monitor_id, day, unseen_ms, down_ms)`, the measured values, the same for every page. `status_component_daily(component_id, day, maint_ms, maint_down_ms)`, the maintenance of that component and the down time inside it, written only for a day that maintenance touched. `maint_down_ms` lets the bar's text say "down 12 min, maintenance 30 min" while the percentage leaves maintenance out. The declared effects are not stored. The rebuild computes them from the published incidents, which are kept 400 days.
- **When a day is rolled.** Day `d` is closed at `d + 1` plus 5 minutes, which is past the 60 s check timeout and any queue the writer drains. Until then the view computes it live (see "Today"). A check stamped 23:59:50 and stored at 00:00:20 lands in its day.
- **Which days.** The monitor sweep rolls each closed day of each monitor behind a component that has no row yet, from the earliest `history_from` of its components, and no earlier than the day after the cutoff of the last delete of checks. A monitor's rows are made upward from its newest row, below its oldest row when a component with history moved its start earlier, and deleted when it leaves its last component, so they never have a gap. One statement reads from each monitor's oldest and newest row which days are missing, as the sweep asks every 10 s. On start that cutoff is 30 days before the newest stored check, as no earlier delete could reach past it. So a Davy stopped for longer than 29 days still rolls the days before its stop on its first sweep.
- **Order and budget.** The rollup runs in each sweep after late heartbeats get their incidents and before the deletes, oldest day first across all monitors, in batches of 10 monitor days. It stops when no day is left or 50 ms are spent, and the first batch always runs, as `retention::turns` runs its first round. The deletes of checks and incidents then take as their cutoff the earlier of 30 days ago and, for each monitor with a day still to roll, its last check before the oldest such day, or else that day's start. So a day's rows, and the check that judges the gap at its start, never go before its row is made, also after a long stop or a restore. The rollup runs in a savepoint of the sweep's transaction: an error is rolled back alone and reported as a warning in Davy's own project, and that sweep's deletes then keep every check and incident, so the late heartbeats, the other deletes and the ingest batched with the sweep go on. A rollup that lags holds back the deletes for as long as it lags, and `davy doctor` warns when the oldest day still to roll is more than a day past the 30. Measured in step 10 ([Spike numbers to measure](#spike-numbers-to-measure)): one monitor day of 2,880 checks takes 1.3 to 2.0 ms to roll behind one component and 1.7 to 2.2 ms behind 19, and a sweep rolled 30 in 58 to 77 ms, one batch past the 50 ms, so `--with-history` on a component rolls its 29 days in one sweep. After a stop of 400 days with 1,000 monitors behind components, the backlog of 429,000 monitor days takes at most about 40 hours at 30 a sweep every 10 s, oldest first. That is estimated from full days; the days of a stop hold no checks, so they likely roll faster.
- **Rolling again.** A day keeps its row, and nothing deletes a row to roll it again. The table `status_reroll(monitor_id, day)` marks a day to roll again, and the sweep rolls marked days within its budget and then clears the mark. A write marks a day in its own transaction, whether it comes from the CLI in another process, the web UI or MCP. Three writes mark days. A published change of a maintenance window or its components marks every day of the old and the new window. A maintenance published after its window began marks the days of the window. The writer marks the day of a check whose time falls in a day that has a row already, which a clock that ran ahead leaves behind, and a resolved incident marks each such day from its start to its end, as a heartbeat may have no check in the days between. Marks older than the days whose checks are still kept are dropped, and the view reads such a day from its row until the sweep drops its mark. Those days stay as they were, and a bar never changes because a monitor's rows expired.
- **Declared effects.** For each day, the worst effect a published incident names for the component on any part of the day it was open. The effects are the incident's current ones, so a published change of effects recolors all of the incident's days. The rebuild reads at most the newest 500 published notices of a page that overlap the 90 days.
- **Today.** The cache keeps, for each monitor, what the fold needs of the checks of today, and of yesterday until its row exists: the first, the last, and the unseen gaps between them. Each pass feeds it only the checks stored since the last pass, by rowid, so a rebuild reads a few check rows per monitor, not a day of them. The monitor's row, its intervals, its incidents and its components' maintenance windows are a few rows each, read again at every fold, so a change to one shows at the next rebuild. A check older than the last one fed, a change of the monitor's intervals or row, or the newest check deleted and its rowid taken again, starts that day again from its rows. A day is folded once per pass, and every component and page that shows the monitor shares the fold. The checks of a monitor whose project is being removed are deleted under it, so its days are read whole. Today counts gaps for the part of the day that has passed. A test asserts that the value shown at 23:59 equals the row stored after midnight.

**Uptime.** Over the days shown, with integer milliseconds:

- `seen = sum(day - unseen_ms - maint_ms)` and `down = sum(down_ms - maint_down_ms)`, where `day` is 86,400,000, or for today the part that has passed.
- The page shows `floor(10_000 * (seen - down) / seen)` hundredths of a percent, so 99.999% shows as 99.99 and never as 100.00. A component with `seen` 0 shows no percentage.
- Declared effects color a day but do not change the percentage. A declared slowdown is not unavailability, and a measured number stays measured.
- The monitor page's 30-day figure in the web UI differs for the same days. It counts every millisecond since the monitor was made as seen and knows no maintenance. The public number counts what Davy measured.

**The bar of a day.** One letter from the day's parts and its declared effect, the worst of the two in the order `M`, `m`, `w`, `u`:

| Day | Letter |
|---|---|
| `day - unseen_ms` is 0 and nothing declared | `n`, nothing seen |
| down outside maintenance is 1% or more of `day - unseen_ms - maint_ms`, or declared `partial_outage` or `major_outage` | `M`, major |
| down outside maintenance above 0, or declared `degraded_performance` | `m`, minor |
| maintenance above 0 and none of the above | `w`, maintenance |
| otherwise | `u`, up |

- A day whose seen time is all maintenance is `w` unless declared worse. Days before the component's `history_from` are `n`.
- Each bar has a text alternative that gives the measured down time and the maintenance: "7 Dec 2026: down 12 min, maintenance 30 min".

### Serving

- **Where the routes sit.** The status routes sit in a dispatch layer around the whole router, outside `protect`, as `protect` replaces `Cache-Control` and `Content-Security-Policy` on every response outside `/ui/` (`src/http.rs`). The layer answers a status route from the cache and never calls the router, and sets its own headers. It is added where `davy serve` builds its router. A test asserts that a status route carries its own `Cache-Control` and CSP, and that an ingest route and `/healthz` still carry `no-store`.
- **The request's host.** One function, `http::request_host`, gives the host for both the web UI guard and the dispatch. It reads the URI's authority, else the one `Host` header, lowercases it, drops the port and a trailing dot. `http::public_host` gives the public URL's host by the same rule, for the guard, the dispatch, the page links and `--host`, so a public URL written with a trailing dot neither locks out the web UI nor lets a page take the public host. Two `Host` headers, or one that does not parse, give no host. `X-Forwarded-Host` and `Forwarded` are ignored. The proxy must pass `Host` on unchanged, which Caddy does, and `docs/install.md` gives the line for nginx.
- **Routes**, `GET` and `HEAD`:
  - `/status/{slug}`, the page. `/status/{slug}/status.json`, `/status/{slug}/feed.atom`, and `/status/{slug}/incidents/{id}`, one notice with every published update, while it is kept. These answer on any host but a status host.
  - On a page's host, the same at `/`, `/status.json`, `/feed.atom` and `/incidents/{id}`. Every other path on that host answers `404`, the web UI, the API, ingest, MCP and `/healthz` included, so a host meant for the public reaches nothing else. A proxy's health check uses the main host. The fingerprint query reads every page's slug and host, so a page whose build fails is still known by both: its routes answer `503` with `Retry-After` and every other path on its host `404`. Only when the store cannot be read at all is no host known, and a status host then reaches the router as the main host does, with the web UI and MCP refusing it. Davy does not fail the start for it, as a status page must not stop ingest and alerting.
  - Without a readable host, a status path answers `400` and any other path goes to the router as today.
- **Refusals.** An unknown slug, a draft notice and a notice of another page answer the same `404`. So do an `{id}` that is not a decimal number, a trailing slash (`/status/acme/`) and a path longer than 256 bytes, read before anything else. Another method answers `405` with `Allow: GET, HEAD`. Query strings are ignored. A table test sends each.
- **Absolute URLs.** The feed and the notice links name absolute URLs from the page's host as `https://HOST/`, also when the page is reached at `/status/{slug}`. A page without a host uses the public URL. Never the request's `Host`, which a client writes, so a shared cache cannot be fed a page that links elsewhere.
- **The public host.** `davy status page add --host` and `page edit --host` refuse the public URL's host when the stored settings name it. The public URL may change later or be given only to `davy serve`. So `davy serve` checks at start and at each rebuild, and a page whose host equals the public host is served at `/status/{slug}` only, with a warning in the log and in `davy doctor`.
- **No credential.** The routes read no cookie, no `Authorization` header and no body, set no cookie, and answer the same bytes to every reader. A test sends a valid session cookie and gets the same body and no `Vary: Cookie`.
- **Content types.** `text/html; charset=utf-8` for the page and the notice pages, `application/json` for the JSON, which is UTF-8 by definition, and `application/atom+xml; charset=utf-8` for the feed. HTML and XML are written with `write!` into a `String`, through the two escaping functions, with no new crate.
- **Cache headers.** `Cache-Control: public, max-age=30, stale-while-revalidate=60, stale-if-error=3600` on the pages and the JSON, `max-age=60` on the feed. One hour of stale-if-error keeps a page up through a short stop of Davy, and never shows a reader yesterday's "All systems operational" during today's outage. `Vary: Accept-Encoding` on every status response, as the body is gzip when the request accepts it. A strong `ETag` per encoding, 16 hex characters of the plain bytes' blake3, with `-gz` added for the gzip copy, and `304` on a matching `If-None-Match`. A test asserts both encodings, their tags and `Vary`.
- **Other headers.** `Access-Control-Allow-Origin: *` on the JSON and the feed only, as the data is public and never comes with a credential. No `Server` header and no version anywhere on the page. `X-Content-Type-Options: nosniff` and `Referrer-Policy: no-referrer`.
- **CSP.** `default-src 'none'; style-src 'sha256-<hash of the page's one style block>'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`. The page has no image, so no `img-src`. No script runs, so injected markup could run nothing even if escaping failed.
- The page does not refresh itself. A meta refresh moves a screen reader's place and is a time limit the reader did not choose. The page says when it last changed and that it changes within a minute of an event, and a reload during an outage is what people do.

### Caching

- One task in `davy serve` keeps a `StatusCache`, which takes `type Tasks` in `src/http/serve.rs` from 6 to 7. For each page it holds the HTML, the JSON and the feed, each as plain bytes, a gzip copy and the two `ETag`s, behind an `RwLock<Arc<Rendered>>` per page whose lock is held only to clone the `Arc`. A request for one of them reads that and nothing else, no SQLite, no rendering and no allocation past the response's headers. Measured in step 10, the cache's connections ran 0 SQLite steps over 3,000 requests of the page, the JSON and the feed, and `src/http/status_reads_tests.rs` asserts that no step runs on that path.
- **Notice pages** are rendered on request and kept in one LRU of at most 64 entries and 16 MB for the server, keyed by the notice id, the time of the notice's newest published update, a hash of the page's title and URL and of the ids and names of the components the page shows, and where a maintenance stands in its window. Only a publish changes what a notice page shows, and it always gives a later time, so a draft, which bumps the page's `version`, or a monitor going up or down does not empty it, and a removal by cascade or a renamed component reads the notice page again. At most 4 misses are read at once for the server, and a request past that gets `503` with `Retry-After: 5`, so known ids cannot queue unbounded reads. A miss reads one notice with at most 50 updates on a blocking thread, and other requests for the same entry wait for that one read. The read owns its permit and lands in the LRU even when the request that started it goes away, so clients that close early cost one read per entry and hold the limit of 4. The cache keeps each page's set of published notice ids, at most 1,000, so an unknown id answers `404` without a read. The 0 reads of the spike hold for the page, the JSON and the feed.
- **The fingerprint.** Every second the task reads, per page, its `version`, its `changed_at`, which a project or monitor marked for removal moves without a bump, the ids of its components and the states of the monitors behind them, in one query. Every write to the status tables bumps the page's `version` in the same transaction, whether it comes from the CLI in another process, the web UI or MCP. A removal that takes components with it, a monitor's or a project's, changes the set of ids, so no `version` bump is needed there. A changed fingerprint rebuilds that page. So a change shows within about a second, as `davy monitor add` does, and a monitor going down shows within a second of the writer storing it. Measured in step 10, at most 1,132 ms over 143 changes, the second between fingerprints plus the rebuild, with readers or without.
- **The minute.** Once a minute the task computes each page's view again, which moves maintenance across its window, today's bar and the folds. It renders and compresses only when the view differs from the last one, so a quiet page costs one view a minute.
- **A rebuild** reads the page's components with their monitors' states, at most 100 components times 90 rows of `status_daily` and the component's maintenance rows, the published notices that overlap the 90 days with their updates' states and the newest 10 bodies of each notice shown, the feed's 20 updates, the checks stored since the last pass, and the incidents and maintenance windows of each monitor's days without a row. It renders and compresses on a blocking thread. Gzip only, with `flate2`, which Davy has, at its fast level: every rebuild packs all three bodies again, and at the limits the default level spent 99 to 106 ms of a rebuild of 114 to 118 ms on the bodies and their gzip, against 17 to 18 ms of 31 to 36 ms at the fast level, for copies 12% larger (measured in step 11, below). The size budgets hold at the fast level. Brotli would add an encoder crate for a few KB less per reader, and a CDN in front compresses as it likes.
- `StatusCache::refresh()` runs one fingerprint read and the rebuilds it causes, and returns when they are done. Tests await it instead of waiting for the next second.
- **Failures.** A page whose build fails keeps serving its last good bodies and is built again each second. One hour after its last good pass, the hour of `stale-if-error`, its routes answer `503` with `no-store` and `Retry-After` until a build succeeds, so neither Davy nor a cache in front shows an old state as current for longer than that. The same holds for every page when the fingerprint cannot be read. Failed passes and failed notice reads warn at most once a minute.
- A CDN or the TLS proxy can cache the page for its `max-age` and serve it stale for an hour if Davy stops, which `docs/install.md` recommends for a page people need when things break.

### Limits

- 20 pages per data directory, 100 components per page, 50 published updates per notice, 1,000 published notices kept per page. Drafts do not count against the 50, as they have limits of their own, so a token's drafts cannot block a person's update. A person's publish past that deletes the oldest closed notice of the page with its updates. An MCP publish at the limit is refused with "the page holds 1,000 notices, ask a person to publish", so an agent cannot push out a page's history.
- Drafts per page are counted apart, 20 by tokens, the admin token's included, and 20 by people, so an agent cannot fill the page and block a person's draft.
- Text, in characters, and so at most four times that in bytes: titles 120, component names and groups 60, descriptions 200, update bodies 2,000.
- The page and the JSON show at most 10 notices. Open incidents come first, newest first, then running and scheduled maintenance, the next window first, then the notices closed in the last 14 days, newest first. So no number of windows planned ahead hides an incident, and the window cut is the one furthest away. Each shows its newest 10 updates and links to its notice page for the rest. The feed holds the newest 20 published updates.
- The body of an update is plain text. Blank lines make paragraphs and a single line break stays a line break, nothing else has meaning. No markdown, no HTML, and URLs are not made links, so a mistaken or forged update cannot send readers to another site with one click. One escaping function for HTML and one for XML, each tested with a corpus of markup, `]]>`, quotes and line breaks.
- Every status write is a writer job or, from the CLI, a direct transaction, as monitors are. The limits are checked inside it, so two writers cannot pass a limit together. A test with two connections at a limit gets the second write refused.

### Memory

- **At the bounds.** HTML escaping turns one character into at most 6 bytes (`&quot;`), and JSON into at most 4. A page at every limit, with every character the worst one, holds about 2.2 MB of HTML (940 KB of 100 components with 90 bars each, 1.2 MB of 10 notices with 10 updates each), 1.1 MB of JSON and 270 KB of feed. That is about 3.6 MB plain and at most 7.2 MB with the gzip copies, which can be no larger. 20 such pages hold about 145 MB, and the notice pages at most 16 MB more, so about 160 MB at the bounds. Estimates. Measured in step 11, with the copies at gzip's fast level, the page at every limit held 4.4 MB with its copies: 2.2 MB of HTML, 780 KB of JSON and 219 KB of feed, and 1.19 MB gzipped, as worst-case text compresses badly but not to nothing. A test in step 6 builds a page at every limit and asserts the bytes the cache holds for it stay under 7.5 MB.
- **A usual page.** 20 components, 3 notices with bodies of 500 characters: about 160 KB of HTML, 15 KB of it gzipped, 20 KB of JSON and 30 KB of feed, so about 250 KB with the copies. Estimates too. Measured in step 11, at the fast level, a page of 20 components and 3 short notices held 81 KB of HTML, 8.1 KB of it gzipped, 10 KB of JSON and 1.4 KB of feed, 103 KB with the copies. The same test asserts the fixture page stays under 300 KB.
- The cost is the same for one reader or ten thousand. Under the 2 GB target the bound is small.
- A rebuild renders one page at a time.
- A connection costs what any connection to `davy serve` costs. Holding many open is the proxy's job, as below.

### Disk

- `status_daily`: up to 1,000 monitors times 400 days, 400,000 rows of about 30 bytes, about 12 MB at the bounds and about 250 KB for 20 monitors. `status_component_daily` has a row only for a component day that maintenance touched, so kilobytes. `monitor_every` holds about one row per monitor. Pages, components, notices and updates are text people write, also kilobytes.
- Retention, by the monitor sweep in its batches: rows of `status_daily` and `status_component_daily` older than 400 days, notices closed more than 400 days ago with their updates, and drafts older than 7 days. Removing the last component of a monitor deletes its `status_daily` rows in the same transaction, at most 400. Nothing is kept per reader.
- Backups take the tables with the database, as every SQLite table.

### Security and abuse

- **What could leak.** Monitor URLs, names, reasons and response times never reach a status route (see "What the public sees"). Drafts never do. The test renders a page whose monitors' names, URLs and reasons hold marker strings, and greps every body of every status route for them.
- **Who can change what the public reads.** A person through the CLI or the web UI. An agent drafts. Publishing over MCP needs a full token that a person unlocked for publishing, a separate unlock from the one for destructive changes. The column `agent_tokens.publish_unlocked_at` holds it, and `davy token unlock NAME --publish` or the Tokens page of the web UI sets it. No token has it after the upgrade, so no token gains the right to publish without a person's decision. The reason is the one behind the destructive unlock. Once published, text reaches feeds and caches and cannot be taken back, and an agent's prompt carries text that others wrote, from logs and issues, which could make it announce a fake breach or a phishing address. A token unlocked for publishing may draft and publish its own text in one session, and the unlock text says so.
- **The publish unlock** follows the rules of the destructive one. Only a full token takes it, lowering a token below `full` or revoking it clears it, `davy token lock NAME --publish` clears it alone, and `davy token lock NAME` clears both, and its ledger row then reads "locked destructive changes and publishing". The writer reads it again in the transaction that publishes, so a lock while the call waits refuses the publish. The proof `access::Publisher`, which only `Caller::publisher` makes, names the token, as `access::Unlocked` does. The admin token never holds it and cannot publish. Publishes are not destructive changes, so they do not count toward the 2,000 of one destructive unlock, and a test asserts that 2,000 publishes leave a destructive change allowed.
- **Publishing what was read.** Ids of notices, updates and components use `AUTOINCREMENT`, so a discarded draft's id is never given to another, as issue ids are never reused ("Retention per project"). A preview comes with its digest, 16 hex characters of the blake3 of the notice id, kind, title, impact, state, body, components with their effects and window, as publishing would leave them. `davy status publish`, the web UI's `POST` and `status_publish` carry the digest of the preview the person or agent saw, and the transaction refuses a draft whose digest differs, with "the draft changed, read it again" and the new preview, after the newer update when one was published. A test discards and drafts again between the preview and the publish, and edits the notice through another update.
- **Stale drafts.** Publishing refuses a draft older than the newest published update of its notice, by id, as that update was written after it, and shows that update's text. `davy status publish --force` publishes it anyway. The web UI and MCP have no force.
- **Who may discard or publish.** A person discards any draft. A token discards only drafts by tokens, the admin token's included, so an agent cannot remove a person's draft. By the same rule a token unlocked for publishing publishes only drafts by tokens, so an agent cannot make public the words a person drafted and has not yet approved.
- **Authors.** Each update stores `author_kind`, one of `person`, `cli`, `admin` and `token`, as the ledger does, and the person's or token's name copied at draft time, as a revoked token's row goes after 180 days. The admin token may draft, and its drafts show as "admin token", never as a person. A test asserts it.
- **The ledger** records every status change in its transaction, by MCP above level `read`, by the CLI and by the web UI, with the author and the notice. The row of a publish that landed is in no per actor cap, as a destructive change is not, so no number of a token's own drafts and discards pushes out the record of what it made public. Publishes are bounded by the page, 1,000 notices of 50 updates, and the rows go after 180 days. A refused publish stays in the cap of refusals.
- **Reader floods.** A request costs a memory read and the bandwidth of the reply, so the page stands far more readers than an app being down usually brings. Davy keeps no per address limit, as for sign-ins ("The client's address"). Behind a proxy it was not told to trust it would see one address for everyone. Limits per address and on open connections belong to the proxy or the CDN, which `docs/install.md` shows.
- **Cache busting.** Query strings are ignored, so random ones cost Davy nothing more than plain requests. Notice ids that do not exist cost no read.
- **Ids in public URLs.** Notice and component ids come from one sequence per table for the server, so a reader can tell from the gaps how many notices other pages and discarded drafts used. That shows activity, never content, and is accepted.
- **Custom domains and TLS.** Davy serves plain HTTP behind a TLS proxy and stays that way, with no TLS stack, no ACME client and no certificate keys in the binary. `--host` only tells Davy which page a host name shows. `docs/install.md` gains the Caddy block for a status host, whose automatic certificates cover it.
- **Where to run it.** A status page on the server whose outage it reports goes down with it. `docs/install.md` says to run Davy elsewhere than the app it watches, and to put a cache in front.
- **Trust boundaries.** `docs/architecture.md` gains a caller, a reader of a status page with no credential, so "Nine kinds of caller" becomes ten, with its row (public, read only, no input but the path and the host). The rows of agent tokens and of a person in a browser gain publishing. The module list gains `src/status/`. Each row has the tests the table requires: a wrong or missing credential refused on the UI and MCP side, and on the public side that a credential changes nothing.

### Bundle size

- The public page has no script and no font: the system font stack, inline styles under 4 KB, the bars as `<i>` elements with a class each. Budget: under 15 KB with gzip for 20 components, checked by a test in step 6 that renders the fixture page and fails past it.
- The web UI's drafts page goes in the main bundle, not loaded lazily, as the trace page found a second lazy page costs more than the page ("Web UI" under "Traces"). Budget: under 2 KB with Brotli added to the first visit, measured with `scripts/ui <dir>`. No new UI dependency.

### MCP tools

Four tools, which take the server from 21 tools to 25.

| Tool | Level | Input | Output |
|---|---|---|---|
| `status_pages` | `read` | `page?` (slug) | Each page with its URL, state, components (`id`, `name`, `group`, `monitor`, `state`, `uptime_90d`), open and scheduled notices with their updates, and its drafts with their ids, authors, previews and digests. `monitor` is the monitor's id, as the caller can read monitors already. The public JSON never has it. |
| `status_draft` | `triage` | `page`, then either `notice` (an id) with `state`, `body` and optional `impact`, `components` (`[{id, effect}]`) and for maintenance `starts_at` and `ends_at`, an update of that notice, or `kind`, `title`, `impact`, `components`, `state`, `body` and for maintenance `starts_at` and `ends_at` (RFC 3339), a new notice | `{draft, digest, preview, publish}`. The draft's id, the digest of the preview, the text as the page would show it, and the command a person runs, `davy status publish <id> --digest <digest>`. The description tells the agent to show the person the preview. |
| `status_publish` | `full`, unlocked for publishing | `draft`, `digest` | The published notice as `status_pages` shows it. Refused without the unlock, for a changed digest, for a stale draft, for a start in the past, for a window in the past that the publish sets or changes, and when the page holds 1,000 notices. Refused for a person's draft too. A refusal comes as JSON with the reason, the update published after the draft when there is one, and the draft's new preview when the digest differs. A busy or failed writer is a plain error, not a refusal, as the same call may pass later. A publish that landed but whose notice cannot be read again answers `{published: true, draft, notice, read, note}`, so the agent does not publish it twice. |
| `status_discard` | `triage` | `draft` | `{discarded}`. A draft by a token. Nothing published is touched. |

- No tool creates pages or components, or removes or edits what is published. A component picks which monitor the public sees, and a page names a host, so both stay with a person at the CLI, as monitors and channels do.
- `schema` gains the status tables, and `sql` reads them. Nothing in them is a credential.
- `status_pages`, the CLI and the web UI show each draft's author. The public routes never do.
- Until step 11 the four tools sat behind the hidden `--unstable-status`, so an agent never drafted for pages that nothing served. Since then every server lists them to the tokens their grant reaches.
- The writer stores each call's ledger row in the transaction that makes its change, refused or done, as for a destructive change, so a publish never lands without its row. A write without the row's recorder is refused before it reaches the writer. After a write the call rebuilds the page cache before it answers, so the next reader sees the publish.

### CLI

- The commands write the database directly beside a running server, as `davy monitor add` does, and the cache shows the change within about a second.
- `davy status page add SLUG --title T [--host H]`, `page edit SLUG [--title] [--host | --no-host]`, `page remove SLUG`, `page list [--json]`.
- `davy status component add PAGE MONITOR --name N [--group G] [--description D] [--position P] [--with-history]`, `component edit ID ...`, `component remove ID`. `davy monitor remove` names the pages that lose a component, which goes with the monitor, its history too, one line per page, read in the transaction of the delete.
- `davy status incident PAGE --title T --impact minor --component ID[=effect]... --message M [--started TIME]` opens an incident. `davy status update NOTICE --state identified --message M [--impact I] [--component ID[=effect]...]` adds an update. `davy status maintenance PAGE --title T --from TIME --until TIME --component ID... --message M` plans maintenance. `--from` and `--until` take RFC 3339 times only, as a span such as `2h` reads both as in two hours and as two hours ago. The window starts in the state the clock gives it: `scheduled`, `in_progress`, or `completed` for a window that ended.
- Each of the three shows the preview and asks `[y/N]` before it publishes. `--yes` skips the question, and without a terminal it refuses without `--yes`, as `davy drop live` does. `--draft` stores a draft instead and asks nothing. An agent with a shell meets the same question as a person. A "no" discards the draft each stored, as no one asked for a draft. A refused publish shows what the refusal needs read and discards it too, unless it is only stale: then the refusal names the draft and `--force`, and the draft is kept.
- `davy status drafts [PAGE] [--json]` lists drafts with their preview, author and digest. `davy status publish DRAFT` shows the preview and asks `[y/N]`, and publishes only what it showed, by its digest. `--yes` needs `--digest D`, the digest of a preview the person read elsewhere, so a publish without a question still publishes only read text. `--force` publishes a stale draft. `davy status discard DRAFT`.
- `davy status show PAGE [--json]` prints the state and components. `--json` prints what `status.json` serves, with absolute URLs from the stored settings.
- `davy token unlock NAME --publish` and `davy token lock NAME --publish` set and clear the publish unlock.

### JSON

```json
{"page": {"title": "Acme", "url": "https://status.acme.com/", "updated": "2026-12-07T10:00:00Z"},
 "status": {"indicator": "major", "description": "Partial outage"},
 "components": [{"id": 3, "name": "API", "group": "Core", "status": "major_outage", "uptime_90d": 99.95,
                 "history": {"from": "2026-09-09", "days": "nnnn...uumd", "down_min": [0, 0, 0, 0, "...", 0, 0, 12, 0]}}],
 "incidents": [{"id": 7, "title": "API errors", "impact": "major", "status": "identified", "started": "...",
                "url": "https://status.acme.com/incidents/7", "updates_total": 14,
                "components": [3], "updates": [{"status": "identified", "body": "...", "at": "..."}]}],
 "maintenance": [{"id": 8, "title": "Database upgrade", "status": "scheduled", "starts": "...", "ends": "...", "components": [3]}]}
```

- `history.days` holds 90 letters, oldest first, and `history.from` is the day of the first, so the `n`th letter is `from` plus `n` days. The letters are those of "The bar of a day". `down_min` holds 90 numbers, the measured down minutes of each day, rounded up, 0 for an `n` day. A component younger than 90 days, or added without its history, has `n` for the days before `history_from`. 90 days of 20 components stay a few KB.
- `page.updated` is the last time what the page shows changed: a write to the page, its components or its notices, a trusted monitor's first check or incident, a window that began or ended, the project of a component's monitor marked for removal. It never goes back. A write that takes away a time it showed, such as a removed component or monitor, or a notice or incident that expires, moves the page's `changed_at` to that time or later, and `updated` is never earlier than `changed_at`.
- `updates` holds the newest 10 updates of a notice, newest first, `updates_total` all of them, and `url` the notice page.
- `indicator` and `description` follow the table in "What the public sees of a component". `uptime_90d` is left out when nothing was seen.
- Times are RFC 3339 in UTC. Null fields are left out.

### Atom feed

```xml
<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <id>tag:status.acme.com,2026-12-01:page</id>
  <title>Acme status</title>
  <author><name>Acme</name></author>
  <updated>2026-12-07T10:00:00Z</updated>
  <link rel="self" href="https://status.acme.com/feed.atom"/>
  <link rel="alternate" href="https://status.acme.com/"/>
  <entry>
    <id>tag:status.acme.com,2026-12-01:update-41</id>
    <title>API errors: identified</title>
    <updated>2026-12-07T10:00:00Z</updated>
    <link rel="alternate" href="https://status.acme.com/incidents/7"/>
    <content type="text">The database host ran out of disk. We are moving it.</content>
  </entry>
</feed>
```

- One entry per published update, newest first, the newest 20. The entry id is a `tag:` URI of the page's `feed_tag` and the update id, never anything from the request, so it stays the same for the life of the update.
- The title is the notice's title and the update's state, `updated` the update's `published_at`, the feed's `updated` that of its newest entry. The body is the update's text as `type="text"`, escaped by the XML function.

### Web UI

- `/ui/status`: the pages with a link to each, their components and states, and the drafts with their preview, author and two buttons, Publish and Discard. A person approves an agent's draft from a phone during an outage without a shell. Publish asks once more beside the preview, naming the host readers see it on, and sends the digest of the preview shown. The question sits in the card, as the Tokens page asks, not in a dialog: the preview is right above it. A draft that changes while the question is open closes the question and says to read it again. A published draft names the URL where readers see it.
- `GET /ui/api/status`, `POST /ui/api/status/drafts/{id}/publish` with `{"digest": "..."}` and `POST /ui/api/status/drafts/{id}/discard`, behind the guard like every UI write, in the `PROTECTED` list. A person publishes and discards any draft, whoever wrote it. Each write goes through the writer with the person as its author and a ledger row, then awaits `StatusCache::refresh()`, so the next read of the page has it.
- A changed digest or a stale draft answers `409` with `{"error", "preview", "newer"}`: the store's refusal, the draft as it is now, and the newer update when one was published. The UI shows that preview in place of the old one. A stale draft's Publish is off, as the web UI has no force. An unknown draft is `404`. The writer full or stopped is `503` with `Retry-After: 1` and "nothing changed: try again", never a `409`, as the draft is fine.
- The answer to a publish is `{"draft", "notice", "url"}`, the link built from the public URL, never the request's `Host`. When the read after the publish fails, `url` is `null` and the publish is still reported, as it landed.
- `GET /ui/api/status` shows each page as the cache built it for its readers, so a poll reads only the status tables: the pages, their components and the drafts, never a check row. `served` is false while the cache has no build, when readers get `503`; the page then has a null state, no components and no notices, but still lists its drafts. `host_taken` is a host that is the public URL's own, so the page links under `/status/SLUG`.
- Every JSON answer of `/ui/api` to a signed-in person is gzip at the fast level when `Accept-Encoding` takes gzip and the body is 1 KiB or more, and each JSON answer, packed or not, says `Vary: Accept-Encoding`. The Status page polls every few seconds, and at the limits its answer is 515 KB of JSON, about 78 KB packed (measured in step 11, below). The layer sits behind the session check, so the `401` of a missing session, the guard's `403` and the sign-in routes are never packed, and only `application/json`, with or without parameters, is. A body over 64 KiB is packed on a blocking thread. `src/ui/gzip_tests.rs` asserts the floor, `Vary`, `HEAD`, `Content-Length` and the media type.
- `updates` lists the published notices that drafts on the page update, so a draft of a notice the page no longer shows, as it closed long ago, is still labelled an update. A page whose drafts cannot be read has `unread` true and no drafts, the server log says why, and the other pages stay usable.
- A poll that fails keeps the last list on screen, and any open question with it, and shows a small notice of how old it is with Try again. The Tokens page does the same.
- The bar shows Status and the Tokens page its Publishing column. Until step 11 both waited for `status_pages` in `GET /ui/api/me`, true only with `--unstable-status`; since then `me` answers `{"email"}` alone. The Tokens API takes `unlock_publish` and `lock_publish`, as `davy token unlock --publish` does.
- The Tokens page gains the publish unlock beside the destructive one, with its own text, and only for a token of level `full`. Lock in the Destructive changes column locks publishing too, so while publishing is unlocked it asks first and says so.
- Pages and components are made at the CLI in this milestone, and so is a person's own draft. The empty page shows the commands.

### Migration 34

```sql
CREATE TABLE status_pages(id INTEGER PRIMARY KEY AUTOINCREMENT, slug TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
  host TEXT UNIQUE, feed_tag TEXT NOT NULL, version INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  changed_at INTEGER NOT NULL);
CREATE TABLE status_components(id INTEGER PRIMARY KEY AUTOINCREMENT,
  page_id INTEGER NOT NULL REFERENCES status_pages(id) ON DELETE CASCADE,
  monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  name TEXT NOT NULL, grp TEXT, description TEXT, position INTEGER NOT NULL,
  history_from INTEGER NOT NULL, created_at INTEGER NOT NULL, UNIQUE(page_id, monitor_id));
CREATE INDEX status_components_monitor ON status_components(monitor_id);
CREATE TABLE status_notices(id INTEGER PRIMARY KEY AUTOINCREMENT,
  page_id INTEGER NOT NULL REFERENCES status_pages(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK(kind IN ('incident','maintenance')), title TEXT NOT NULL,
  impact TEXT NOT NULL CHECK(impact IN ('none','minor','major','critical')),
  starts_at INTEGER NOT NULL, ends_at INTEGER, published_at INTEGER, created_at INTEGER NOT NULL);
CREATE INDEX status_notices_page ON status_notices(page_id, published_at);
CREATE TABLE status_notice_components(
  notice_id INTEGER NOT NULL REFERENCES status_notices(id) ON DELETE CASCADE,
  component_id INTEGER NOT NULL REFERENCES status_components(id) ON DELETE CASCADE,
  effect TEXT NOT NULL CHECK(effect IN ('degraded_performance','partial_outage','major_outage','under_maintenance')),
  PRIMARY KEY(notice_id, component_id)) WITHOUT ROWID;
CREATE INDEX status_notice_components_component ON status_notice_components(component_id);
CREATE TABLE status_updates(id INTEGER PRIMARY KEY AUTOINCREMENT,
  notice_id INTEGER NOT NULL REFERENCES status_notices(id) ON DELETE CASCADE,
  state TEXT NOT NULL CHECK(state IN ('investigating','identified','monitoring','resolved','scheduled','in_progress','completed')),
  body TEXT NOT NULL,
  author_kind TEXT NOT NULL CHECK(author_kind IN ('person','cli','admin','token')), author TEXT NOT NULL,
  impact TEXT CHECK(impact IN ('none','minor','major','critical')), starts_at INTEGER, ends_at INTEGER,
  created_at INTEGER NOT NULL, published_at INTEGER);
CREATE INDEX status_updates_notice ON status_updates(notice_id, published_at);
CREATE TABLE status_update_components(
  update_id INTEGER NOT NULL REFERENCES status_updates(id) ON DELETE CASCADE,
  component_id INTEGER NOT NULL REFERENCES status_components(id) ON DELETE CASCADE,
  effect TEXT NOT NULL CHECK(effect IN ('degraded_performance','partial_outage','major_outage','under_maintenance')),
  PRIMARY KEY(update_id, component_id)) WITHOUT ROWID;
CREATE TABLE status_daily(monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  day INTEGER NOT NULL, unseen_ms INTEGER NOT NULL, down_ms INTEGER NOT NULL,
  PRIMARY KEY(monitor_id, day)) WITHOUT ROWID;
CREATE TABLE status_component_daily(
  component_id INTEGER NOT NULL REFERENCES status_components(id) ON DELETE CASCADE,
  day INTEGER NOT NULL, maint_ms INTEGER NOT NULL, maint_down_ms INTEGER NOT NULL,
  PRIMARY KEY(component_id, day)) WITHOUT ROWID;
CREATE TABLE status_reroll(monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  day INTEGER NOT NULL, PRIMARY KEY(monitor_id, day)) WITHOUT ROWID;
CREATE TABLE monitor_every(monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  since INTEGER NOT NULL, every_s INTEGER NOT NULL, PRIMARY KEY(monitor_id, since)) WITHOUT ROWID;
INSERT INTO monitor_every SELECT id, 0, every_s FROM monitors WHERE source<>'sdk';
ALTER TABLE monitors ADD COLUMN first_check_at INTEGER;
UPDATE monitors SET first_check_at=coalesce((SELECT min(at) FROM checks WHERE monitor_id=monitors.id), last_check_at);
ALTER TABLE agent_tokens ADD COLUMN publish_unlocked_at INTEGER CHECK(publish_unlocked_at IS NULL OR level='full');
ALTER TABLE agent_tokens ADD COLUMN publish_unlocked_by TEXT;
```

- `day` and `history_from` are days since 1970-01-01 UTC. An update's `impact`, `starts_at`, `ends_at` and its rows in `status_update_components` are its `Change`. `author` is the person's or token's name, `cli` or `admin token`.
- The tables are new and the token columns are added empty. The insert into `monitor_every` and the fill of `first_check_at` write one row per monitor, at most a few thousand, and the fill reads one index seek per monitor, so the migration is instant.
- The indexes on `status_components(monitor_id)`, `status_notice_components(component_id)` and `status_notices(page_id)` keep the cascades of a monitor, a component and a page to one range each.
- Pages belong to the server, not a project, so a page can show monitors of several projects. Removing a project removes its monitors, and the cascade their components and history, which the removal test covers. The test that `OWNED` covers every table with a `project_id` column needs nothing, as none of these has one.
- An older Davy refuses a database at schema 34, as it does every newer schema.

### Spike numbers to measure

`examples/status_spike.rs` builds a data directory with one page of 20 components, 90 days of rollups and 3 open notices, and serves it with `davy serve`'s router, the status layer and the status cache in its own process, on its own port on loopback. Clients run as child processes of the example, so the server's memory and CPU are its own: keep-alive readers that GET the page with gzip for 30 s, and a log feeder that posts gzip NDJSON batches of 1,000 pino-shaped rows on 4 connections as fast as the server takes them. Beside every phase of readers a monitor goes down and up every 5 s through the writer, as a check would store it. It reports:

- requests per second and p50 and p99 latency of the gzip page, at 100, 1,000 and 10,000 connections;
- the resident memory added at 10,000 open connections;
- the time from the writer storing a monitor change to the page showing it;
- the rebuild time of a page of 20 and of 100 components, and of the page at every limit;
- the time one monitor day of 2,880 checks takes to roll;
- log ingest throughput with and without the readers, which must stay within 5%;
- the database reads on the request path of the page, the JSON and the feed, which must be 0;
- the web UI's poll, `GET /ui/api/status`, at the limits.

`cargo run --release --example status_spike -- run DIR` runs it all. The limits run in a process of their own: 20 pages over 200 monitors, `c20` with 20 components, `c100` and 17 more with 100, and `bounds` at every limit with every character the worst one for escaping, 1,000 notices of which 10 are open with 50 updates each, and 40 drafts a page.

Measured on 2026-12-09 on an M2 Max (Mac14,5, 32 GB, macOS 26), a release build under `taskpolicy -b`, which macOS schedules on the 4 efficiency cores, while other agents worked on the same laptop. Load average 4.6 to 5.6 at the start of each run, 15.8 at a smoke run of 5 s phases before them. Four runs of 30 s phases, at 07:25 to 07:46 UTC, so today's live day held 891 to 932 checks a monitor; run 3 added a phase without readers and the CPU counts, run 4 a second phase without readers. The readers, the feeder and the server share the machine, so these are floors for a server with cores of its own. The open file limit of the shell was 1,048,576 and the system's per process limit 122,880, so 10,000 connections needed no change. Ranges are over the four runs.

| What | Target (estimate before step 10) | Measured |
|---|---|---|
| Gzip page at 100 connections, as fast as answered | | 20,066 to 22,616 requests a second, p50 3.5 to 3.7 ms, p99 14 to 22 ms |
| Gzip page at 1,000 connections, as fast as answered | 20,000 requests a second | 27,081 to 34,800 requests a second, p50 25 to 32 ms, p99 92 to 116 ms |
| Gzip page at 1,000 connections, paced to 20,000 a second | p99 under 20 ms | 18,335 to 19,012 requests a second reached, p50 6.3 to 8.6 ms, **p99 47 to 72 ms, missed** |
| Gzip page at 1,000 connections, paced to 1,000 a second | | p50 2.7 to 3.5 ms, p99 13 to 21 ms |
| Gzip page at 10,000 connections, as fast as answered | | 59,208 to 63,961 requests a second, p50 187 to 195 ms, p99 323 to 367 ms, 0 errors |
| Memory added by 10,000 open connections | 50 MB | 13.7 to 15.4 MiB idle; the peak under load was 310 to 354 MiB above the phase's start |
| Monitor change stored to page showing it | within 2 s | at most 1,132 ms over 143 changes, at most 308 ms beside 20,000 requests a second |
| Rebuild of 20 components | under 5 ms | **17 to 20 ms, missed**: the fingerprint of 20 pages 3.0 to 4.3 ms, the view 9 to 14 ms, the three bodies with gzip 2.8 to 3.9 ms |
| Rebuild of 100 components | | 59 to 61 ms, the view 53 to 56 ms, the bodies 14 to 16 ms |
| Rebuild of the page at every limit | | Step 11, fast level: 31 to 36 ms, the view 12 to 16 ms, the bodies with gzip 17 to 18 ms; the default level under the same conditions 114 to 118 ms, the bodies with gzip 99 to 106 ms |
| Rebuild of all 20 pages at the limits | | Step 11, fast level: 113 to 124 ms; the minute pass over them 111 to 121 ms; a refresh with nothing changed 0.65 to 0.68 ms; the default level under the same conditions 222 to 226 ms and 218 to 222 ms |
| Roll one monitor day of 2,880 checks | 1 ms | **1.3 to 2.0 ms behind one component and 1.7 to 2.2 ms behind 19, missed by about 2x**; the fold alone 0.7 to 1.4 ms |
| Log ingest beside readers | within 5% | **not met at saturation**: 3,759 to 9,457 rows a second beside readers as fast as answered against 11,614 to 14,642 alone; 10,084 to 10,982 beside 1,000 requests a second, inside the 10,015 to 12,316 of the phases with no readers |
| Database reads on the page, the JSON and the feed | 0 | 0 SQLite steps in 3,000 requests each run; a notice page ran 84 and a rebuild about 17,100 |
| `GET /ui/api/status` at the limits | | Step 11: 77,783 to 78,061 bytes gzipped, p50 19.1 to 20.4 ms, p99 20.6 to 23.1 ms; 515,417 bytes not compressed, p50 18.6 to 19.9 ms, p99 19.8 to 20.9 ms |
| The usual page | 250 KB with its copies | Step 11, fast level: 81,053 bytes of HTML (8,129 to 8,134 gzipped), 10,368 of JSON (1,143), 1,409 of feed (442 to 443), 103 KB with the copies |
| The page at every limit | at most 7.2 MB with its copies | Step 11, fast level: 2,211,769 bytes of HTML (641,864 to 642,723 gzipped), 780,330 of JSON (464,652 to 464,707), 218,942 of feed (84,743 to 84,838), 4.4 MB with the copies; the default level under the same conditions 563,019, 427,579 and 75,730 at most; the 20 pages at the limits left the server at 43.7 to 44.0 MiB |

The rows marked step 11 were measured again after step 11 moved the status bodies to gzip's fast level and gzipped `/ui/api`, on 2026-12-09 at 13:07 to 13:19 UTC on the same M2 Max (macOS 26.5.1), a release build under `nice -n 10` and not `taskpolicy -b`, so on the performance cores, while other agents worked on the same laptop: load average 11.5 to 20.9 at the start of each run. Their times are not comparable with the other rows, which ran on the efficiency cores. Only the limits phase ran, `status_spike limits DIR`, five times at the fast level and three times at the default level as an A/B, with the cache's level changed for those runs alone and a load average of 26 to 29. The usual page's sizes come from three starts of `status_spike run DIR 1`, stopped once the page was built and before any reader. Three runs of the limits phase under `taskpolicy -b` at a load average of 12 to 20 gave the same sizes and times that spread by up to 10x, so they are left out. The other rows are step 10's, at the default level.

How each was taken:

- Requests are raw HTTP/1.1 on keep-alive connections, one at a time on each, never pipelined, timed from the write of the request to the last byte of the body. p50 and p99 are nearest rank over every good response of the phase. A paced phase spreads the start of each connection over the interval. At saturation the latency is the queue: 1,000 connections at about 30,000 a second wait about 33 ms on average whatever the server does.
- Memory is the server process's resident size from `ps`: before the readers connect, once all are open and idle, and every 200 ms under load. The heap the readers made under load stays with the allocator, so the process sat at 520 to 590 MiB after the 10,000 connections and did not grow through the later phases.
- A monitor change is two failed checks, or one passing check, submitted to the writer, timed from when the writer stored the last one until a build of the page shows the component as `major_outage` or `operational`, polled every millisecond. The cache reads the fingerprint each second, so the time is up to a second plus the rebuild.
- Rebuilds bump the page's `version` and time an awaited `StatusCache::refresh()`, so each includes the fingerprint of all 20 pages. The split builds the view with the folds warm, as the cache keeps them, then renders the three bodies with their gzip copies.
- The rollup writes 2,880 checks and two outages of 5 minutes on the last closed day of each monitor, removes its rows and times `rollup::roll` with no budget, median of 3, then one sweep with the budget of 50 ms and `rollup::read` of each day alone.
- Ingest is the feeder's rows accepted, with `202`, a second; `429` and `503` answers are retried after 5 ms. Two phases with no readers, one with only the memory sampling and one with the monitor changes too, give the spread of ingest on this machine without readers. The server used 83 to 96 s of CPU in 30 s of ingest alone, and 68 to 81 s beside readers as fast as answered, as the reader processes took the rest of the cores.
- Database reads: the cache's two connections count every SQLite step with a progress handler. After an awaited refresh, with the cache's task stopped, 200 rounds of 15 requests on one connection, the page, the JSON and the feed each with gzip, plain, HEAD, `If-None-Match` and a stale tag, ran no step. The test `the_page_the_json_and_the_feed_read_nothing_from_the_database` in `src/http/status_reads_tests.rs` asserts the same, and that a notice page does read, so the count sees reads.
- The UI poll is 200 requests in a row on one connection with a person's session, at the limits with 800 drafts. Since step 11 it runs twice, with `Accept-Encoding: gzip` and with `identity`, and reports the size of the last body.

What missed and why:

- **p99 at 20,000 requests a second.** The clients could not reach 20,000 either, and the server, the 1,000 reader connections and the log feeder shared the 4 efficiency cores with other work; at 1,000 a second p99 was 13 to 21 ms. The server's own cost per request was not separated from the machine's, so this target stays open for a measurement on a machine the readers do not share.
- **The rebuild of 20 components.** The estimate counted only rendering. The view reads each component's 90 rollup rows, its monitor's state, windows and incidents, about 0.5 ms a component, and every refresh first reads the fingerprint of all pages. A rebuild runs at most once a second and only on a change, so 20 ms is 2% of a core at worst; the bounds page's 500 ms was mostly gzip of 3.2 MB of worst-case text at the default level, which step 11 changed.
- **Rolling a monitor day.** About 2 ms, not 1. A sweep of 50 ms rolled 30 monitor days in 58 to 77 ms, one batch of 10 past the budget, as the budget is checked between batches.
- **Ingest beside readers.** Readers as fast as answered took 30 to 72% of ingest. They read no database, so they compete only for CPU: the reader processes and the server's HTTP work took the cores ingest used. Beside 1,000 requests a second, ingest stayed within the spread of the phases with no readers, but that spread, and the 2 to 10% between ingest alone before and after the readers in the same run, is wider than 5%, so this machine cannot show 5%.

What step 11 decided:

- **The rebuild of 20 components.** The rebuild of 17 to 20 ms against 5 ms is off the request path. It runs at most once per fingerprint tick of 1 s, and only on a change. The target moves to 25 ms. Speeding up the view build is a later item.
- **Rolling a monitor day.** The rollup of 1.3 to 2.2 ms against 1 ms per monitor day stays within the sweep's budget. The target moves to 2.5 ms. The backlog of 429,000 monitor days takes about 40 hours at most.
- **The paced p99 and ingest under saturating readers.** Both were measured with the readers on the same CPU as the server. They get measured again with the readers on a separate machine. Neither blocks the release.
- **The gzip level of status bodies.** The fast level. A rebuild packs the page, the JSON and the feed again, and at the limits the default level made the bodies and their gzip 99 to 106 ms of a rebuild of 114 to 118 ms; at the fast level they took 17 to 18 ms of 31 to 36 ms, measured in step 11 on the performance cores. The copies grow 12%, from 1.07 MB to 1.19 MB at the limits, and the usual page's HTML copy from 4.3 KB to 8.1 KB, under its budget of 15 KB. A reader gets up to 79 KB more at the limits, and 4 KB more of the usual page, once per `max-age`; the rebuild runs on every change.
- **Gzip of the web UI's JSON.** Every JSON answer of `/ui/api` to a signed-in person, at 1 KiB or more, is gzip at the fast level when the browser accepts it, with `Vary: Accept-Encoding` on every JSON answer, as "Web UI" above says. The Status page polls every few seconds, and at the limits its 515,417 bytes pack to 77,783 to 78,061, 15%. On loopback the gzipped poll's p50 was 19.1 to 20.4 ms against 18.6 to 19.9 ms plain, so packing costs about half a millisecond for 437 KB less on the wire. Bodies over 64 KiB are packed on a blocking thread, as ingest decompresses there. Compression next to text a sender wrote was weighed in `SECURITY.md`.

No test asserts a time.

### Out of scope

- E-mail subscribers. The confirmation flow of e-mail channels (`/confirm/{token}`, the per mailbox and per server limits) fits them, and they come next with their own design: unsubscribe links, bounces, and a public form that makes Davy send mail to any address someone types.
- Webhook subscribers from a public form, which would let strangers point Davy at addresses. Operators already have channels.
- Automatic incidents with text when a component goes down. The component's state shows it within a second, and an agent drafts the words.
- A per component setting to show only what a person declares, with no automatic `major_outage` from the monitor. Later work.
- Maintenance that silences alerts. That is "maintenance windows" in the roadmap item of more uptime checks. A status maintenance changes what the public reads, not who is paged.
- Response time charts, private pages behind a login, custom styles and logos, languages other than English, time zones other than UTC, an import from other status pages, embeddable badges and widgets, and creating pages from the web UI.

### Implementation plan

Each step is one commit and ends in a check that passes. The hidden flag `--unstable-status`, on `davy serve` and on `davy status`, gated every part until step 11 removed it. Without it the routes answered `404`, the four tools were not in the router, `/ui/status` and its API answered `404`, and `davy status` refused. Only tests, `examples/` and `e2e/` set it, so no release between the steps shipped half a page.

No test sleeps or waits on wall time. The clock is a parameter of the store, the rollup and the view, the sweep's budget is tested with `Duration::ZERO` as `src/monitor/retention_tests.rs` does, and the cache's tests await `StatusCache::refresh()`. The code goes in `src/status/{mod,store,rollup,view,html,json,atom,cache,cli}.rs`, `src/http/status.rs`, `src/mcp_status.rs` with its router added to `tool_router` in `src/mcp.rs`, and `src/ui/status.rs`, each with its own test file. `src/main.rs` (685 lines) gains one `Command` variant and nothing else, `src/http.rs` (674) gains only `request_host` moved out of the UI guard, and `src/ui/tests.rs` (678) nothing. The HTML is written by small functions per part (head, summary, component, bar row, notice), so no function passes 80 lines and no file 700.

1. **Model and migration 34.** `src/status/mod.rs` with the types, `Slug`, `StatusHost`, `Text<N>`, the kind and state rules and the limits as constants, and the migration. Ends in parser tests with literal values, a refusal test for each `StatusHost` case, and a migration test from schema 33 with a project removal that cascades.
2. **The store.** `status::store`: add, edit and remove pages and components, draft, publish with the digest, discard, the limits, the version bump, the author columns, the reroll marks, `monitor_every` rows from `monitor add` and `monitor edit --every`, the refusal of `monitor edit --slug` on a component's monitor, and the ledger rows. Ends in tests of each limit, two connections at a limit, the digest after a discard and redraft, a stale draft refused and forced, an agent refused discarding a person's draft, the admin token's draft labeled as such, the slug refusal, and that a later publish keeps the order of updates under a clock that stepped back.
3. **Daily rollup.** `status::rollup`: the fold, the parts of a day, the rows, the order and budget in the monitor sweep, the held-back deletes, rolling again, and retention of rollups, notices and drafts. Ends in tests with literal values: an incident across midnight, an open incident, maintenance over down time, an HTTP gap while Davy was stopped, an open incident across such a gap counted unseen, a monitor made at noon, a heartbeat never pinged, a gap across midnight, the oldest kept day, a change of `every` in a backfill, a clock that stepped back and one that ran ahead, one monitor on two pages with maintenance on one, a check stamped 23:59:50 and stored 00:00:20, a spent budget that still rolls one batch, a day at the edge rolled before its rows go, and a stop longer than 29 days. A test stops a store for 40 days with 60 component monitors and asserts that no day before the stop loses its rows before its row is made, and a doctor test of the lag warning.
4. **The view.** `status::view` builds what the public sees from the store and the folds: states, the page state and `indicator`, 90 bars, uptime, declared effects, today and yesterday live, notices filtered to published. Ends in tests that drafts never show, of each monitor state, of the indicator table, of 99.999% shown as 99.99, a day all maintenance, a day all unseen, the bar letters, the value at 23:59 equal to the row stored after midnight, and `no_data` for a monitor given a slug by hand, for an `sdk` monitor and for a project marked for removal.
5. **CLI.** `status::cli`: pages, components with `--with-history`, incidents, updates, maintenance, drafts, publish, discard and show, behind the flag. Ends in CLI tests on a fixture data directory: each publishing command refusing without a terminal and without `--yes`, `publish --yes` refusing without `--digest`, `--started` refused past 29 days, and the public host refused from the stored settings.
6. **Rendering.** HTML, JSON and Atom from the view, the two escaping functions, the style block and its CSP hash. Ends in tests of each body against a fixture, the escaping corpus, the leak test with marker strings, the size budget at 20 components, and the cache's bytes for the page at every limit and for the usual page.
7. **Serving and cache.** `StatusCache` with `refresh()`, the fingerprint task, the notice LRU, the dispatch layer outside `protect`, `request_host` shared with the UI guard, host routing, headers, `ETag`, `Vary` and `304`, gzip, and the trust boundary rows and the module entry in `docs/architecture.md`. Ends in HTTP tests: a write then an awaited `refresh()` shows the change, the status headers and `no-store` everywhere else, `404` for `/ui/`, `/mcp`, `/healthz` and ingest on a status host, `400` for two `Host` headers, `405` and the refusals table, the same body with and without a session cookie, a forged `Host` that changes no link, an unknown notice id with no read, and a removed monitor gone from the page. A first `e2e/status.mjs` in `e2e/run.sh` makes a page over an HTTP monitor with the flag and fetches it once. A test asserts that a fifth concurrent notice miss gets `503` with `Retry-After`, using a store gate the test holds, not a wait.
8. **Publish unlock and MCP tools.** The `publish_unlocked_at` column in `src/tokens.rs`, `davy token unlock --publish` and `lock --publish`, `access::Publisher`, the four tools in `src/mcp_status.rs`, their `access::need` rows, their rows in the tools and classification tables of "Agent tokens" in this file, their calls in `e2e/mcp.mjs`, the ledger rows and `schema`. Ends in a test per tool and access tests: a triage token drafts, the admin token, a locked full token and a token with only the destructive unlock are refused publishing, a token unlocked for publishing publishes, a lock between the call and the writer refuses it, no token holds the unlock after the migration, and 2,000 publishes leave the destructive budget whole. A test asserts that `status_publish` at 1,000 notices is refused and a person's publish pushes out the oldest closed notice.
9. **Web UI.** `/ui/status`, its API routes and `PROTECTED` entries, the publish unlock on the Tokens page. Ends in UI tests in `src/ui/status_tests.rs` of publishing a draft, of a `409` for a changed digest, and the bundle size printed by `scripts/ui`.
10. **Spike measurement.** `examples/status_spike.rs` and its numbers in this section. Ends in a test that the request path of the page, the JSON and the feed makes no database read.
11. **Open the routes, end to end and docs.** The flag goes. `e2e/status.mjs` grows. It takes the local site down, checks the page, the JSON and the feed, drafts an incident over MCP, publishes it with the CLI with its digest and checks it shows. An axe check of the page in both schemes. `docs/install.md` with the Caddy block, the nginx `Host` line and the cache advice. README, CHANGELOG with an upgrade note on the publish unlock, and the roadmap. Ends in `e2e/run.sh` passing.

### Settled questions

- Subscriptions. The feed and the JSON in this milestone: no state per reader, no mail sent at a stranger's request, nothing to unsubscribe. E-mail comes next, webhooks from a public form never.
- Who publishes. A person, or a full token a person unlocked for publishing. The unlock is its own, as the destructive unlock was given for changes that delete data, and no person decided that those tokens may speak to the public. No token gains it on upgrade. Publishes do not count toward the destructive budget.
- A monitor going down turns its component to `major_outage` without a person. A setting to show only what a person declares is later work.
- A component's history starts on the day it is added. `--with-history` takes in the older days still held, up to 29.
- Maintenance is left out of the uptime percentage, and the day's text still names the down time inside it.
- A stop of Davy during an open incident counts as unseen for HTTP monitors. A heartbeat's open incident stays down.
- One monitor may sit on several pages. Maintenance and declared effects are per component.
- Every CLI command that publishes asks first, with the `--yes` rule of `davy drop live`.
- `stale-if-error` is one hour.
- The admin token may draft, and shows as "admin token".
- Search engines may index the page. There is no robots rule.
- No script on the public page and no auto refresh. The page must work when everything else is broken, and a script would need a bundle, a budget and a CSP of its own for nothing a reload does not do.
- TLS stays with the proxy. Certificates for one more host name are a line of Caddy, and keys and ACME in the binary would be the first TLS server code in it.
- No per address limits in Davy, as for sign-ins. The proxy sees the real address and Davy may not.
- Plain text updates without links. A link is the one thing a forged update needs to harm readers.
- Pages belong to the server, not to a project, so one page can show an app's API and its worker from two projects.
- Days are UTC, as every count in Davy is. A page's own time zone waits for someone who needs it.
- Gzip only, with the crate Davy has.

## More kinds of uptime checks

Milestone 6 left out TCP, DNS and TLS expiry checks, custom request headers and bodies, and maintenance windows. This section plans them. Every check still runs from the one machine Davy runs on, so nothing here needs probes in more places.

### What an operator gets

- An HTTP monitor sends any of `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE` and `OPTIONS`, with headers, a body, basic or bearer auth, and a list of expected status codes and ranges such as `200-299,301`. `--no-redirects` judges the first answer. Keyword checks stay as they are.
- Every HTTP monitor whose check ends on `https` warns before the certificate expires, 14 days ahead by default, from the certificate the check already received. A monitor can also name its domain, and Davy warns 30 days before the registration expires, from the registry's RDAP service.
- `davy monitor add shop db --tcp db.example.com:5432` checks that a port accepts a connection, and `--tls` that it completes a verified TLS handshake.
- `davy monitor add shop mx --dns example.com --type MX --expect "10 mx.example.com"` checks that a name resolves, and to what.
- `davy maintenance add --project shop --for 30m` holds the down alerts of the project's monitors for half an hour. Checks keep running and incidents keep their times, so the history and the status pages stay true. An incident that is still open when the window ends is sent then. `--cron "0 3 * * SUN" --zone Europe/Prague --for 1h` holds them every Sunday night.
- An agent reads all of it over MCP with one new read tool, `monitors`. No token at any level adds or edits a monitor or a window, or starts or ends one.

Better Stack's uptime product is again the reference, from its docs pages Monitor types and Create a new monitor and the monitor fields of its Uptime API. There an HTTP monitor takes a method, a body, request headers, basic auth, expected status codes and whether to follow redirects. SSL and domain expiration are settings of each monitor that alert 1 to 60 days ahead, not monitor types. TCP, UDP, DNS, ping and the mail protocols are monitor types. Its maintenance window picks weekdays and a time zone (`maintenance_days`, `maintenance_timezone`), and the monitor is not checked during it. Davy takes the HTTP settings, the expiry settings and the TCP and DNS types, and differs on maintenance on purpose (see "Maintenance windows").

### Data shapes

```rust
// src/monitor/mod.rs
pub enum Target {
    Http(HttpTarget),
    Heartbeat { grace: Duration, slug: Option<MonitorSlug> },
    Tcp { host: Host, port: u16, tls: bool, timeout: Duration },
    Dns { name: DnsName, record: RecordType, expect: Vec<DnsValue>, resolver: Option<SocketAddr>, timeout: Duration },
}

pub enum Reason {
    Timeout, Connect(String), Status(u16), KeywordMissing, KeywordFound, NotPublic,
    Late, Failed, Missed, TimedOut(u64),
    Tls(TlsFailure),       // "TLS failed: certificate expired"
    Redirect(RedirectFailure),
    Unreadable,            // "stored request cannot be read"
    Dns(DnsFailure),
}
pub enum TlsFailure { Expired, NotYetValid, OutsideDates, OtherName, UnknownIssuer, Revoked, System(i32), Alert(u8), Other(&'static str) }
pub enum RedirectFailure { OtherOrigin, Method(Method) }   // "redirect to another origin, not followed with credentials"
pub enum DnsFailure { Rcode(u8), NoRecord(RecordType), Missing { want: Printable, got: Printable } }

// src/monitor/http.rs
pub struct HttpTarget {
    url: CheckUrl, method: Method, headers: Headers, body: Option<Body>,
    expect: Expect, statuses: Option<Statuses>, redirects: bool, timeout: Duration,
}
pub enum Method { Get, Head, Post, Put, Patch, Delete, Options }
pub struct Headers(Vec<(HeaderName, Hidden<HeaderValue>)>);   // `Hidden` prints `***` in Debug
pub struct Body(Hidden<Vec<u8>>);
pub struct Statuses(Vec<RangeInclusive<u16>>);                // 1 to 10, each within 100..=599

// src/monitor/name.rs
pub struct DnsName(String);
pub enum Host { Name(DnsName), Ip(IpAddr) }
pub struct DomainName(DnsName);

// src/monitor/dns.rs
pub enum RecordType { A, Aaaa, Cname, Mx, Ns, Txt }
pub enum DnsValue { Ip(IpAddr), Name(DnsName), Mx { preference: u16, exchange: DnsName }, Txt(Printable) }
pub struct Printable(String);                                 // printable ASCII, every other byte as \DDD

// src/monitor/expiry.rs
pub struct Expiry { tls: Option<Duration>, domain: Option<(DomainName, Duration)> }
pub enum Stage { Fine, Near, Last }                 // 1 and 2 in `expiry_warnings`
pub fn warns_at(valid: (Timestamp, Timestamp), threshold: Duration) -> Timestamp;
pub fn stage(valid: (Timestamp, Timestamp), threshold: Duration, now: Timestamp) -> Stage;
pub enum Registration { Pending, Expires(Timestamp), NoData, Failed(Failure) }

// src/monitor/maintenance.rs
pub struct Window { id: i64, scope: Scope, when: When, note: Option<Text<200>>, notice: Option<i64> }
pub enum Scope { Monitors(Vec<i64>), Project(i64) }
pub enum When {
    Once { from: Timestamp, until: Timestamp },
    Every { cron: Crontab, zone: Zone, length: Duration, cut_at: Option<Timestamp> },
}
impl Window {
    pub fn run_at(&self, at: Timestamp) -> Option<(Timestamp, Timestamp)>;   // the run active at `at` that ends last
    pub fn next(&self, now: Timestamp) -> Option<(Timestamp, Timestamp)>;
}
pub fn fits(cron: &Crontab, zone: &Zone, length: Duration, now: Timestamp) -> Result<(), Overlap>;
pub struct Hold { by: i64, until: Timestamp }

// src/alert/notice.rs
enum Notice { /* as before */ MonitorExpiring(Expiring) }
struct Expiring { monitor: i64, name: String, what: What, subject: String, expires_at: Timestamp }   // subject: the host the operator typed, or the domain
enum What { Certificate, Domain }
```

- The parsers are pure and live beside their types, each refusal with a test. `Text<N>` is the type of "A public status page".
- `DnsName` is 1 to 253 characters, lowercased, in labels of 1 to 63. An ASCII label holds letters, digits, `-` and `_` and never goes through IDNA, as strict IDNA refuses `_`, so `_dmarc.example.com` and `_acme-challenge.example.com` pass. A label with other characters goes through IDNA into its ASCII form. A `%` is refused before IDNA, as the URL parser decodes `%63` into `c` in a label outside ASCII. A label neither starts nor ends with `-`, so `-a.example.com` and `xn--zz--` are refused. A name that ends in a number, such as `127.1` or `0x7f.1`, is refused, as a URL parser and the system resolver read it as an address. `Host` is a `DnsName` or an IP literal. `DomainName` is a `DnsName` of letters, digits and `-` only, as no registered domain holds `_`.
- `HttpTarget` and `Expiry` keep their fields private. `HttpTarget::new` and `Expiry::new` are the only way to build one, so the rules between the fields hold for every value. The one exception is `HttpTarget::get`, the `GET` without headers or body that follows redirects and is up below 400, which breaks no rule and is what every HTTP monitor from before migration 35 checks. `Expiry::new` takes the monitor's host, or none when `Host::of_url` refuses the host of the URL.
- `Hidden<T>` wraps every credential. Its `Debug` and `Display` print `***`, it has no `Serialize`, and only the checker and the store read the value inside, so a log line, an error or a JSON answer cannot carry one by accident.
- `Printable` is how every value from a DNS reply is kept, compared and shown (see "DNS checks").
- A monitor keeps its kind, as before. `kind` in the store is `http`, `heartbeat`, `tcp` or `dns`.

### HTTP requests

- **Method.** `--method` takes `GET`, the default, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE` and `OPTIONS`. Methods outside the list are refused, as a check has no use for `CONNECT`, `TRACE` or a made-up one. `HEAD` refuses a keyword, as it has no body to search. A check repeats its request every interval, so a `POST` or a `DELETE` repeats its effect every interval too. `davy monitor add`, and `edit` when it gives `--method`, print that once on standard error for every method other than `GET`, `HEAD` and `OPTIONS`.
- **Body.** `--body TEXT`, or `--body @FILE` for the bytes of a file and `--body @-` for standard input, up to 16 KiB. Only `POST`, `PUT`, `PATCH` and `DELETE` take a body. `GET` and `HEAD` give one no meaning, and an `OPTIONS` check has no use for one. A body needs a `Content-Type` header with a value, so a check never sends bytes the server has to guess at. A file over a limit is refused with the limit, as in `--body @big.json holds more than 16 KiB`.
- **Headers.** `--header 'Name: value'`, repeated, or `--header @FILE` with one header per line, as curl takes them. A file is text of at most 16 KiB. A UTF-8 byte order mark at its start goes. Each line loses a trailing CR, so a file saved with CRLF line ends reads as one with LF, and a line of only white space is skipped. An error names the line by its number and never what it holds, as in `--header @headers.txt line 3: a header is written as Name: value`. A file or standard input that holds no header is refused, as in `--header @- holds no header. Give --no-headers to send none`, since an edit would clear the list with it. A value of `--header`, `--basic-auth`, `--bearer` or `--body` that starts with `@` always names a file, and one may start with `-`. At most 20 headers, a name of 1 to 64 bytes of the token characters of RFC 9110, a value of at most 4 KiB of visible ASCII, spaces and tabs, and 8 KiB in all. A name given twice is refused. A name is held against the lists below in lowercase with `_` read as `-`, as some servers read `X_Real_IP` as `X-Real-IP`.
  - `Host`, `Content-Length`, `Transfer-Encoding`, `Connection`, `Keep-Alive`, `TE`, `Trailer`, `Upgrade`, `Expect` and every `Proxy-` name are refused. reqwest sets them from the URL and the body, and a second one would make a request that two servers read differently.
  - `Accept-Encoding` is refused. The client is built without decompression (`Cargo.toml` takes reqwest with the `rustls` feature only), so a compressed answer would reach a keyword check as compressed bytes.
  - `Forwarded`, `Via`, every `X-Forwarded-` name, `X-Real-IP`, `X-Client-IP`, `True-Client-IP`, `CF-Connecting-IP`, `X-Original-URL`, `X-Original-Host` and `X-Rewrite-URL` are refused. Proxies read them as where a request came from and what it asked for, and a check has no reason to claim either. The list cannot be complete, as an app may trust a header of its own name, so it keeps honest checks from posing as forwarded requests and nothing more. What a check may reach is decided by `--reach` (see "Reaching targets").
  - `User-Agent` may be set, and is `Davy/<version>` otherwise.
- **Auth.** `--basic-auth USER:PASSWORD` and `--bearer TOKEN`, each also as `@FILE` or `@-`, are a short way to give an `Authorization` header and are stored as one. A second `Authorization` is refused. `@FILE` exists because arguments show up in `ps` and in shell history, as for `DAVY_TOKEN`. A file or standard input loses its trailing CR and LF, as an editor or `echo` adds them. A login that still holds a line break or another control character is refused, as in `--basic-auth holds a line break or another control character`. A credential file over 4 KiB is refused with that limit. Only one flag of an add or an edit may read `@-`, as standard input holds one value.
- **Expected status.** `--expect-status 200-299,301` takes 1 to 10 codes or ranges within 100 to 599, and the check is up when the final status is in one of them. Without it the check is up below 400, as today. `--no-expect-status` on an edit goes back to that.
- **How reqwest redirects.** reqwest 0.13.5 follows redirects through tower-http 0.6.11 (`follow_redirect/mod.rs`). On a `301` or `302` it turns only `POST` into a `GET` without the body. `PUT`, `PATCH` and `DELETE` go to the new URL with their method and body. On a `303` every method but `HEAD` becomes a `GET` without the body, and `HEAD` stays `HEAD`. On a `307` or `308` method and body stay. So a `DELETE` check that is redirected deletes twice, once at each URL.
- **Which methods follow.** `GET`, `HEAD` and `OPTIONS` follow up to 5 redirects, as today. `POST`, `PUT`, `PATCH` and `DELETE` never follow one, as each would repeat or change its effect at a URL the operator did not name. For them a redirect is the first answer, down with the reason `Redirect`, such as `redirect not followed for POST`, unless `--expect-status` names its code. The note of `add` and `edit` says so for those methods. `--no-redirects` judges the first answer for any method, so `--no-redirects --expect-status 301` checks that a redirect is in place, and `--redirects` turns following back on for the methods that may follow. For the others it is refused, with the method the edit leaves, as in `a POST check never follows a redirect, so --redirects has nothing to turn on. Give --method GET, HEAD or OPTIONS with it`.
- **Credentials and redirects.** On a change of host, port or scheme reqwest drops `Authorization`, `Cookie`, `Cookie2`, `Proxy-Authorization` and `WWW-Authenticate` (`src/redirect.rs`), and keeps `X-Api-Key` and every other header. A body never follows a redirect, as only methods without one follow. A monitor that sends `Authorization` or any header outside a short safe list, `Accept`, `Accept-Language`, `Cache-Control`, `Pragma` and `User-Agent`, follows a redirect only within its origin, the same scheme, host and port. A redirect elsewhere is down with the reason `Redirect`, `redirect to another origin, not followed with credentials`, and the fix is the URL the redirect ends at. A monitor with only safe headers follows as one without headers does, so an `Accept` header does not take a site down on its redirect from the apex to `www`. Every hop is judged by `--reach` first, so a hop to a refused address is `not public`. A name resolves only when its hop goes out, so a hop by name to another origin stops at the origin rule before any lookup.
- **Three clients.** `net::Client` fixes its redirect policy when it is built. The checker holds three, one that follows up to 5 redirects, one that follows within the origin, and one that follows none.
- **Never shown back.** Header values and the body are credentials, as channel URLs are. `davy monitor list`, its `--json`, the web UI, the `monitors` tool, doctor and every error text show the header names and the size of the body, never a value. The `sql` tool reads `monitors.headers` and `monitors.body` as `NULL` from the commit that adds the columns. On an edit `--header`, `--bearer` and `--basic-auth` replace the whole list, as a merge with values nobody can read would leave unclear which ones are sent, `--no-headers` clears it, and `--no-body` clears the body. An edit that drops stored headers names them on standard error, as in `note: this edit dropped the headers X-Api-Key, Accept`. One that leaves a kept body without its `Content-Type` is refused, as in `monitor 1 keeps its body of 2 bytes, and the edit replaces every stored header, the Content-Type the body needs among them. Give --header with a Content-Type as well, or --no-body`.
- **What `davy monitor list` shows.** A text line gains a last column, such as `POST headers Content-Type,Authorization body 13 bytes expect 200-299,301 redirects none`, and `-` for a monitor that is not an HTTP check. `--json` gains `method`, `headers` as the list of names, `body_bytes`, `statuses` and `redirects` on an HTTP monitor, or only `unreadable` with the error of the read for a row that does not parse, and keeps every field it had. `redirects` is `all`, `same_origin` or `none` in both, from the same function the checker picks its client with, so a `POST` shows `none` and a check with a bearer token `same_origin`. Both show only with `--unstable-uptime` until step 17. Until then no `--help` shows the new flags, and the usage line of `edit` names only the flags it had.
- **Moving the URL.** `edit --url` to another origin, another scheme, host or port, while a header off the safe list or a body is stored is refused, unless the edit gives the headers again with `--header`, `--bearer` or `--basic-auth` or clears them with `--no-headers`, and gives `--body` again or `--no-body`. A host is compared as the URL parser writes it, so case and a default port make no difference, and a trailing dot does. A stored URL that no longer parses counts as another origin. The refusal names what would move and the flags of each, as in `monitor 1 sends the header Content-Type and a body of 5 bytes, and --url moves them to another origin, which would get them too. Give --header, --bearer or --basic-auth again for the new URL, or --no-headers. Give --body again for the new URL, or --no-body`.
- **Repairing a row.** An edit parses only the columns it keeps, so the flag of a column replaces a value the checker reads as `Unreadable`. A kept column that does not parse is refused with the error of the read and the flags that replace it, as in `HTTP monitor 1: the header Host is set from the URL and the body, so a check does not send it. Give --header or --no-headers to replace it`. Each column is read on its own, so one of the wrong SQLite type, such as a body stored as text, is repaired the same way, as in `HTTP monitor 1: the column body holds a value of the wrong type. Give --body or --no-body to replace it`. `add` and `edit` read their flags, files and standard input before they open the store, so a refused flag is named before an unknown project or monitor.
- **The marker test.** A test puts marker strings in a header value, a bearer token, a basic-auth login and a body, and greps for them the output of every `davy monitor` command, the `sql` tool, the routes of `/ui/api` and doctor. It runs them on the row as stored, with a header Davy refuses, with headers that are not JSON and with columns of the wrong type, and asserts after each that the markers are still stored, so the commands ran on them. The web UI and the `monitors` tool also get a heartbeat token and a URL query string with markers, which they never show either. Each later step that adds a field, a route or a tool adds it to the grep.

### TLS certificate expiry

- **A property, not a kind.** The check has the certificate already. reqwest's `tls_info(true)` puts the leaf certificate of the connection that gave the final answer into the response, so expiry costs no extra connection and is checked as often as the monitor is. A separate expiry monitor would open a second connection to the same place and could disagree with it. TCP monitors with `--tls` read it from their own handshake.
- **Which certificate.** The leaf of the final connection, after redirects, and the host and port that served it, such as `api.example.com:443`. The answering server picks that host, as a redirect leads anywhere, so it is stored only to look at and never names a warning or a notice. A certificate is read only from a handshake that verified, so a parse never sees a certificate rustls refused. An `http` URL that redirects to `https` gets the certificate of the `https` hop, and one that stays on `http` gets none and warns about nothing. The host is the one of the final URL as written in it, an IPv6 literal in brackets, and the port is the URL's own or the scheme's, so a URL whose host is not a DNS name (see `Host::of_url`) still stores the host that served the certificate. Only an answer from an `https` URL has a certificate of its own, as an `http` one through an `https` proxy came over the proxy's.
- **No resumption.** Every client of `net::Client` is built with a rustls `ClientConfig` of its own (`net::tls`), passed through `use_preconfigured_tls`, with the platform's verifier, `http/1.1` as its only ALPN, as before, and resumption off. A resumed session skips the verifier and keeps the certificate of its first handshake, so a renewed certificate would keep its old dates and an expired one would keep passing. A check opens a fresh connection anyway, so a full handshake costs one round trip more at most. `rustls-platform-verifier` is a direct dependency for it, at the version reqwest already uses.
- **What a check stores.** Each answer an HTTP check gets writes the certificate it came over into `tls_host`, `tls_valid_from` and `tls_not_after`, the dates in unix milliseconds, and an answer over plain `http` clears them. A check that got no answer leaves them as they are, as it says nothing of the certificate, and so does an answer over `https` whose certificate the parser cannot read, such as one over 64 KiB. A certificate that never expires, RFC 5280's `notAfter` of `99991231235959Z`, stores `253402300799000` (`cert::NO_EXPIRY`), as jiff's range ends a day short of that date, and no warning point reaches it. An edit that changes the URL clears the three columns in its `UPDATE`, as the old URL's certificate says nothing of the new one. They are written whatever `tls_expiry_s` holds, so a warning turned on later starts from the last check.
- **The parser.** `src/monitor/cert.rs` reads `notBefore` and `notAfter` from the DER of the certificate, UTCTime and GeneralizedTime, and nothing else. It reads only as far as the dates and is more lenient than DER and RFC 5280: it takes a length in more bytes than it needs, a GeneralizedTime before 2050, the year 0000 and a certificate of version 1, and refuses BER's indefinite length. Only a certificate the verifier accepted reaches it, so that is safe. It is a pure function of at most 64 KiB, about 80 lines, fuzzed by a new target `cert_validity`, and tested on leaf certificates captured from real servers into `e2e/fixtures/tls/`. A crate for X.509 would bring a parser for every extension to read two dates.
- **When it warns.** `--tls-expiry 14d` by default, 1 to 90 days, or `off`. The warning point is the threshold or a quarter of the certificate's lifetime before `notAfter`, whichever leaves less time. Certbot renews a certificate when less than a third of its lifetime is left (its docs, "Automated Renewals"), so a renewal that runs on time always comes before the warning. A certificate valid for 6 days warns 36 hours ahead, after its renewal at 2 days left. One valid for 90 days warns 14 days ahead, long after its renewal at 30 days left. A notice goes when a certificate passes its warning point, and one more when less than a day is left.
- **Once per certificate.** The table `expiry_warnings` keeps, per project, subject and stage, the `notAfter` last warned about. The subject of a certificate is the monitor's id in decimal, as the host that served it is the answering server's choice. A check sends `monitor.expiring` only when its certificate's `notAfter` is later than the one stored for its stage, and stores it in the same transaction. So each monitor warns once per certificate and stage, and ten monitors behind one certificate send one notice each, while an endpoint that redirects to a new host at every check still sends one. The notice names the monitor and the host the operator typed. A URL edit and the removal of a monitor delete its rows. Two nodes behind one name that serve certificates with different dates send one notice per certificate and stage, not one at every flip between them. A renewal brings a later date, which warns again only when it too reaches its warning point. A row goes 30 days after its `notAfter`.
- **On by default.** A certificate that expires takes a site down, and a warning costs nothing when it is renewed in time. Every HTTP monitor gets `--tls-expiry 14d`, also on an `http` URL, as only a check that ends on `https` reads a certificate. The migration turns it on for every existing HTTP monitor, and the changelog says so with `--tls-expiry off`. A certificate already past its warning point at the upgrade sends one notice per monitor, and then no more.
- **Expired is an incident.** An expired, not yet valid or otherwise refused certificate fails verification, so the check fails as before, now with the reason `Tls`. `net::causes` walks the error's sources, and an `io::Error` hides the error it wraps from `source()`, so the walk also steps into `io::Error::get_ref()` to reach the `rustls::Error`, through every `io::Error` on the way, as the connector wraps the one of the handshake in another. Its `CertificateError` gives Davy's own text, such as `TLS failed: certificate expired`, as each platform's verifier words its errors differently. Apple's verifier, which `rustls-platform-verifier` uses on macOS, gives an expired and a not yet valid certificate one code, `-67818`, so there both read `TLS failed: certificate expired or not yet valid`, and its code for a chain that ends at no trusted root, `-67843`, reads as an unknown issuer. Every other failure reads as a fixed phrase of Davy's, such as `TLS failed: handshake failed` or `TLS failed: certificate with a bad signature`, an alert from the server by its number, as in `TLS failed: the server sent alert 40`, and a refusal of Apple's verifier that Davy has no words for by its trailing `OSStatus` code alone, as in `TLS failed: certificate refused by the system, code -67603`. The verifier's text names the certificate's subject, which the server chooses, so none of it reaches the reason, which goes into every notice of the incident. The test of an expired certificate runs on every platform the release builds for, Linux in CI and macOS in the pre-commit gate. There is no option to skip verification. A check that accepts any certificate says nothing about the site a visitor reaches.
- **A notice, not an incident.** A certificate that expires in 13 days is not an outage. An incident would turn a status page component red and page whoever is on call, so expiry is its own notice type, `monitor.expiring`, and never changes the monitor's state.

### Domain expiry

- **Naming the domain.** `--domain example.com` on an HTTP, TCP or DNS monitor, with `--domain-expiry 30d` by default, 1 to 90 days, or `off`. The name must be the monitor's host or a parent of it on a label boundary, with at least two labels, and a monitor whose host is an IP address takes none. It is given rather than guessed, as finding the registered part of `api.shop.example.co.uk` needs the Public Suffix List, a large list that changes every week. `--no-domain` removes it. When the host has exactly two labels and no `--domain` is given, `davy monitor add` prints the `--domain` flag that would watch it.
- **Where the date comes from.** RDAP (RFC 9083), the JSON successor of whois that every gTLD registry runs. Davy fetches the IANA bootstrap file, `https://data.iana.org/rdap/dns.json` (RFC 9224), picks the service of the longest matching suffix, and asks `GET <service>domain/<name>` with `Accept: application/rdap+json`. A service URL without a trailing `/` gets one before the path is joined. The date is the `eventDate` of the event whose `eventAction` is `expiration`. Only `https` services are used.
- **How often.** The bootstrap is stored in the database and fetched again after 7 days, and only while some monitor names a domain, so a server without one sends no RDAP request at all. Each domain is looked up once a day, shared by every monitor that names it, which is often enough for a count of days. A failure retries after 1, 2, 4, 8 and 16 hours, then daily. A `429` waits as `Retry-After` says, at most a day.
- **One task.** A new task in `davy serve` makes one RDAP request at a time, at least 2 s apart, with 10 s each, a body of at most 256 KiB for a domain and 1 MiB for the bootstrap, and at most 2 redirects. 1,000 domains, the most 1,000 monitors can name, take about half an hour a day. It uses a `net::Client` of its own with `Reach::Public` whatever the server's reach (see "Reaching targets"), and stores its results through the writer.
- **No data.** Many ccTLDs run no RDAP service, and a registry may answer `404` or leave out the expiration event. The domain then reads "no data from the registry" in the CLI, the web UI, the `monitors` tool and doctor, sends no notice, and is asked again after 7 days. whois is out of scope (see "Out of scope").
- **Errors are Davy's words.** `rdap_domains.error` holds only text Davy writes, such as `registry answered 503`, `no expiration event` or `answer over 256 KiB`, with the error text of `net` for a failed connection, which never holds the URL. A registry's own text never reaches the database, the CLI, a notice or an agent.
- **The notice.** `monitor.expiring` with `what` `domain`, at the threshold and again with less than a day left, once per project, domain and stage through `expiry_warnings`, as for certificates. Many registries renew a domain on auto-renew on the day it expires, so a warning once a year for such a domain is expected, and the notice says to check the registrar's auto-renew.
- **The parser.** `src/monitor/rdap.rs` parses the bootstrap and a domain answer with `serde_json` into structs that hold only the fields it reads, from fixtures captured from real registries into `e2e/fixtures/rdap/`, among them a thin registry, a ccTLD, a `404` and an answer without expiration. A fuzz target `rdap_domain` feeds it bytes.

### TCP checks

- `--tcp HOST:PORT`, a port from 1 to 65535, an IPv6 literal in brackets. Up when the connection is made within the timeout, and with `--tls` when a TLS handshake verifies against the platform's roots too. The check then closes the connection. It sends no byte of its own beyond the TLS handshake, so it reaches nothing an HTTP check to the same port does not reach, and learns less.
- **The name in the handshake.** A host name goes into SNI and is the name the certificate must hold. For an IP literal rustls sends no SNI, as RFC 6066 allows only names there, and the certificate must hold the address as an IP address in its subject alternative names.
- `ms` is the time to connect, and with `--tls` to the end of the handshake. `status` stays empty. The reasons are `Timeout`, `Connect` with the error text, `Tls` and `NotPublic`.
- `net::connect(reach, host, port, timeout)` resolves the name with the filter of the `PublicOnly` resolver, refuses an IP literal or `localhost` the reach refuses before any packet, and tries the allowed addresses in order within the timeout. A name with no allowed address fails as one that does not resolve, with the same text, as for HTTP.
- `tokio-rustls`, `rustls`, `rustls-pki-types` and `rustls-platform-verifier` become direct dependencies. `rustls` and `rustls-platform-verifier` come first, in step 4: `rustls` gives the error type that the reason of an HTTP check is read from and the `ClientConfig` without resumption, and `rustls-platform-verifier` the verifier that config takes. The tests of that step take `tokio-rustls` as a dev-dependency for their TLS server. The other two become direct in step 6, where `rustls-pki-types` gives the server name of the handshake. All four are in the tree already under reqwest, at the versions in `Cargo.lock`, so the build gains no crate, and each commit says so with their licenses in `deny.toml`.
- UDP and ICMP ping are left out. A UDP port says nothing unless the check speaks the service's protocol, and ICMP needs a raw socket or a ping group that the systemd unit does not have. A TCP check of the port the service listens on answers the question ping is used for.

### DNS checks

- `--dns NAME --type A|AAAA|CNAME|MX|NS|TXT [--expect VALUE]... [--resolver IP[:PORT]]`, type `A` by default. Up when the resolver answers `NOERROR` with at least one record of the type for the name, following CNAMEs within the answer for at most 8 steps, and every `--expect` value is among the records. Expected values are a subset, not the whole set, as resolvers rotate and trim answers, and the question is nearly always whether an address is among them.
- **Values.** 1 to 10, normalized before they are compared. A name lowercased without its trailing dot, an address parsed, so `2001:db8::1` and `2001:0db8:0:0:0:0:0:1` are the same, an MX as `10 mx.example.com`, and a TXT record as its strings joined with nothing between them, as SPF and DKIM read them. So a DKIM key split over several strings of 255 bytes is one value. Each at most 255 bytes as written, a TXT value 1,024, as a DKIM record of a 4096-bit key runs to about 750 bytes (an estimate from the key's size in base64). A null MX, `0 .` (RFC 7505), is refused as an expected value, as `DnsName` holds no root name. A check without `--expect` is up on it, as it is a record of the type.
- **Untrusted bytes.** A name and a TXT string in a reply are bytes anyone who runs a zone chose. `dns.rs` turns each into `Printable` before anything else sees it. Printable ASCII stays, a backslash becomes `\\`, and every other byte becomes `\DDD`, as in a zone file. So no control byte, line break or byte outside ASCII from a reply reaches `checks.reason`, an incident's reason, a notice, the CLI or the `monitors` tool. An `--expect` value is written in the same form and compared after the same step. A test answers with a TXT record holding a line break, an escape byte, a NUL and `<!channel>`, and a name label holding a NUL, and asserts the escaped text in the check row, the Slack line, the e-mail and the webhook body.
- **Reasons.** `Dns` with the response code (`DNS NXDOMAIN`, `DNS SERVFAIL`), with no record of the type, or with the missing value and the records that came, such as `no 192.0.2.10 among 198.51.100.7, 198.51.100.8`, cut to 200 characters after escaping.
- **Which resolver.** `--resolver` takes an IP literal and a port, 53 by default. A name would need another resolver to find it. A zone, as `fe80::1%3`, and an unspecified address, `0.0.0.0` or `::`, are refused, as neither names one resolver. Without it the check asks the first `nameserver` of `/etc/resolv.conf`, read at each check. The name is asked as given, without the search domains of `resolv.conf` and without `/etc/hosts`, so the check can differ from what a program on the host gets for a short name or a name listed there.
- **The client.** One query over UDP with the RD bit, EDNS0 with a 1,232 byte payload, a random ID from the operating system's generator and a random source port. A reply counts only from the resolver's address and port, with the same ID and the same question. Any other datagram is dropped and the wait goes on within the timeout. A reply with the TC bit is asked again over TCP within the same timeout, up to 65,535 bytes. No DNSSEC validation, as a resolver that validates says `SERVFAIL` already.
- **The parser.** `src/monitor/dns.rs` writes the query and reads the reply, a pure function of bytes, about 400 lines with the six record types. It is written by hand, with a fuzz target `dns_message` and fixtures captured from a real resolver into `e2e/fixtures/dns/`. `hickory-proto` would bring its dependency tree for one query and six record types (see "Settled questions"). It refuses a compression pointer that does not point backwards and a name longer than 255 bytes or with more than 64 jumps. A record of any other type, such as `OPT`, `RRSIG` or `DNAME`, is skipped by its length. A resolver that answers through a `DNAME` puts the CNAME it made in the answer too, so the chain still holds. The parser reads the first 100 records and stops. The check then judges on the records it read, and a missing value reads `among the first 100 records`.

### Shared rules for the new kinds

- TCP and DNS monitors share the scheduler, its 16 checks at a time, the confirmation rule, the 1,000 monitor limit, the intervals from 30 s to 24 h and the timeouts from 1 to 60 s. `store::due` reads `kind IN ('http','tcp','dns')`.
- **Credentials stay out of the due list.** `store::due` returns only the id of every due monitor, so 1,000 due monitors at the bounds never put 24 MB in memory. The checker holds a pool of 16 read-only connections, one per check in flight, and a check reads its whole row by id through one when it starts, one primary key lookup. It reads the target with the headers and body, so an edit between `due` and that read never sends new headers to an old URL. A monitor edited in between is checked as its row is then, and one removed in between is skipped. The read runs on the blocking pool, as a busy store can hold it for the busy timeout. A row that no longer parses, such as a header the rules refuse, is down with the reason `Unreadable`, `stored request cannot be read`, and no request goes out. The reason is Davy's own text and names nothing from the row. The check is stored as any other, so the monitor waits for its next check and opens an incident as any failing one does. A read that SQLite fails stores nothing. It is reported, and the monitor waits a minute for its next read, so a row that keeps failing neither takes the 16 checks in flight from the other monitors nor writes to stderr every second. A test asserts the type `due` returns has no credential field, a check sends the 24 KiB of headers and body its row holds, and a monitor removed between the two is skipped.
- They can be components of a status page, as Davy checks them itself and nobody outside can drive them. `status::rollup` counts the gaps of TCP and DNS monitors as it counts those of HTTP monitors. The step that adds each kind changes `http: kind == "http"` in `src/status/rollup.rs` to include it, so no monitor exists that a status page does not count.
- Monitors made by check-ins stay heartbeats and take none of these settings.
- `davy monitor edit` keeps the kind, as before. An HTTP flag on a TCP monitor is refused, and so on for each kind. `--tls-expiry` is refused on a TCP monitor without `--tls`. An edit that leaves `--domain` not a parent of the new host is refused and names `--no-domain`.

### Reaching targets

Every new connection obeys a reach, through `src/net.rs`, as checks and channels do:

- **HTTP** goes through `net::Client` as today, with all three redirect policies. A header cannot name the host, so a check cannot reach a virtual host on a shared address that its URL does not name. The forwarding headers are refused, so a check does not pose as a forwarded request, though an app may trust another header (see "HTTP requests"). `--reach` is what keeps a check from inside.
- **TCP** goes through `net::connect` (see "TCP checks").
- **DNS** sends its query only to the resolver. With `--reach public` the resolver, given or read from `/etc/resolv.conf`, must be an address `Reach::allows` passes, with port 53, or the check is `NotPublic`. The system resolver of most hosts, `127.0.0.53` under systemd-resolved, is then refused. It also answers names of the internal network, and a DNS check shows its answers in its reasons, so whoever adds checks could read internal zones through it. The check under `public` takes a public resolver with `--resolver`, and port 53 keeps it from sending datagrams to other services. The names in the answer are never connected to, so a DNS check cannot be turned into a connection to an internal address.
- **A warning at add.** `davy monitor add --dns` without `--resolver` reads this host's `/etc/resolv.conf`. When the first nameserver is not a public address it prints that a server run with `--reach public` will fail the check as `NotPublic`, with the `--resolver 9.9.9.9` that fixes it. The CLI cannot read the running server's flags, so it warns whatever the reach.
- **RDAP** always uses `Reach::Public`, also under `--reach any`. Registries are public services, so the stricter reach costs nothing, and a registry that redirects cannot send the task to an address inside the network. The reach holds on every hop.
- **What stays true.** A name that does not resolve and a name with only private addresses fail alike for every kind. A TCP check under `public` tells open from closed on a public address, which an HTTP check tells already from its connect error.
- `davy doctor`'s check `reach` gains, under `public`, the TCP monitors whose host is a literal address the server refuses or `localhost`, the DNS monitors whose resolver is not public or not on port 53, and the DNS monitors without `--resolver` when the first nameserver of this host's `/etc/resolv.conf` is not public. It names them by id with the fix, `davy monitor edit ID --resolver 9.9.9.9` for the last.
- `e2e/reach.mjs` adds a TCP monitor to its local receiver as `localhost`, and a DNS monitor whose resolver is `127.0.0.1`. Both must store `address is not public` under `public`, and both must pass under `any`.

### Maintenance windows

Two things with one word in them, kept apart on purpose:

- A **maintenance window** holds alerts. It is made only at the CLI, with `davy maintenance`, and changes who is paged, never what the public reads.
- A **status maintenance notice** tells readers, as "A public status page" has it. It changes what the public reads, never who is paged.

A window never publishes and a notice never holds alerts, as a full token unlocked for publishing may publish a notice, and no agent may silence an alert. A person who wants both plans them in one command with `--announce` (below).

- **What a window does.** Checks keep running, and incidents open and close at the times they happen, so the history, the uptime and the status pages show what happened. When an incident opens inside a window that covers its monitor, its `monitor.down` is held until the end of the window's run, and the incident says by which window. If it closes before that end, neither `monitor.down` nor `monitor.up` goes out. If it is still open at that end, the sweep sends `monitor.down` then, with the time the incident started and the window's id. So a window hides a planned restart and never an outage that outlasts the plan.
- **What it does not do.** An incident that opened before the window still gets its `monitor.up`, as the team was told it was down. `monitor.expiring` is not held, as maintenance does not make a certificate expire. Issue alerts are not held, as a deploy that brings new errors is what they are for. A window does not take its time out of the uptime. Only a published status maintenance does that, as the public was told.
- **Better Stack differs.** There a maintenance window skips the checks. Davy keeps them, so the record says when a service was down, and alerts after the window name what the window held.
- **Scope.** `--monitor ID`, repeated, 1 to 100 monitors, or `--project SLUG`, every monitor of the project, those added later included. Davy has no monitor groups, and the project is the group that channels already follow. When the last monitor of a window of listed monitors is removed, the monitor sweep deletes the window.
- **One-off.** `--from TIME --until TIME` in RFC 3339, as `davy status maintenance` takes, or `--for 30m` from now, or `--from TIME --for 2h`. The end must be in the future and at most 7 days after the start.
- **Recurring.** `--cron EXPR [--zone NAME] --for D`, the crontab and zone of check-ins (`src/monitor/schedule.rs`), UTC by default, a length from 1 minute to 24 hours. A run starts at each minute the crontab matches and lasts the length. A time a DST change skips or doubles follows the rules of `next`. `davy maintenance add` and `edit` refuse a length that is not shorter than the gap between two runs, read from the runs of the next 400 days, at most 10,000 of them. So `--cron "0 * * * *" --for 1h` is refused, as it would always be active and hold every alert. A DST change can still bring two runs closer than the length, and then they overlap for that night only.
- **The hold.** Whether an alert is held, and until when, is decided once, in the transaction that opens the incident, so a window added late holds nothing that opened before it. The writer reads the windows that cover the monitor and asks each for its run active at that time. With none, nothing is held. Otherwise the incident stores `held_until`, the end of the run that ends last, and `held_by`, the id of its window, the lowest id on a tie. Two runs of one window that overlap count as one run to the later end. Two different windows that overlap are the same case, and the later end wins. A one-off window holds for at most its 7 days, a recurring one for at most 24 hours. A window that starts while an incident is open changes nothing for it.
- **Releasing.** Release goes by time and never reads the window again. The monitor sweep, every 10 s, reads the incidents whose `held_until` has passed, sends `monitor.down` for each and clears `held_until`, through an index that holds only incidents still held. A sweep that runs late, or a recurring window whose next run has begun, releases the same alerts. An incident that closes while held clears `held_until` and sends nothing. One that closes after `held_until` passed but before a sweep sent it sends the held `monitor.down` and then its `monitor.up`. `held_by` stays on the incident after the window is gone, so its history says why its alert came late.
- **Changing one.** `davy maintenance edit ID --until TIME` or `--for D` moves the end of a one-off window, within its 7 days, and sets `held_until` of the incidents it holds to the new end. `davy maintenance end ID` ends a one-off window now, or the current run of a recurring one by setting `cut_at`, so no run active before `cut_at` counts. `davy maintenance remove ID` deletes it. Ending or removing a window sets `held_until` to now on the incidents it holds, in the same transaction, so their `monitor.down` goes out at the next sweep and none is lost. That holds even when another window covers the monitor too, as the window that held them is the one that ended.
- **Announcing.** `davy maintenance add ... --announce PAGE --title T --message M`, for a one-off window, drafts a status maintenance notice on that page for the same span, naming the page's components whose monitors the window covers, and refuses when it covers none. It then asks `[y/N]` with the preview before it publishes, with the `--yes` rule of `davy status maintenance`. The window keeps the notice's id. `davy maintenance end` and `edit` on an announced window ask to publish the matching update, `completed` or a new span, so the two stay in step through `davy maintenance`. A change made only through `davy status` moves only the notice, and `davy maintenance list` and doctor show the two spans when they differ. Recurring windows cannot announce, as a status maintenance notice is one span.
- **Limits.** At most 100 windows per data directory, counted in the transaction that adds one. A window of listed monitors with none left does not count. The monitor sweep deletes such a window, and a one-off window 30 days after it ends. A note is at most 200 characters.
- **The ledger.** Every add, edit, end and remove leaves a row, actor `davy CLI`, with the actions `maintenance_add`, `maintenance_edit`, `maintenance_end` and `maintenance_remove`, the project, the target `window 3` and a summary such as `every Sunday 03:00 Europe/Prague for 1h, project shop`. An agent reading the ledger then knows why an alert came late.

### Alerts

- One new type, `monitor.expiring`, in the operator's lane of the outbox with the other monitor notices. It does not wait for a digest. A webhook gets:

```json
{"id": 31, "type": "monitor.expiring", "project": "shop", "at": "2026-12-09T09:00:00Z",
 "monitor": {"id": 4, "name": "API"},
 "expiring": {"what": "certificate", "name": "api.example.com:443", "expires_at": "2026-12-22T23:59:59Z", "days_left": 13}}
```

- Slack and e-mail get `[shop] API: certificate for api.example.com expires in 13 days (2026-12-22)`, the port shown only when it is not 443, or `domain example.com expires in 29 days (2027-01-07)`, or `expired 2 days ago` for a domain past its date, with the details as `name: value` lines in the e-mail.
- A `monitor.down` released after a window carries `"held_by": 3` and `"started_at"` in its `incident` object, and its Slack line ends with `(since 02:14 UTC, held by maintenance 3)`. Other payloads do not change.
- The `type` list of "Alerts" in milestone 6 gains `monitor.expiring`.

### Bounds

| What | Bound |
|---|---|
| Headers per monitor | 20, a name of 64 bytes, a value of 4 KiB, 8 KiB in all |
| Body | 16 KiB |
| Expected statuses | 10 codes or ranges |
| DNS expected values | 10 of 255 bytes, a TXT value 1,024 |
| DNS reply | 1,232 bytes over UDP, 65,535 over TCP, 100 records, 64 jumps per name |
| Certificate parsed | 64 KiB |
| RDAP | one request at a time, 2 s apart, 10 s each, 256 KiB a domain, 1 MiB the bootstrap, 2 redirects |
| RDAP cadence | a domain daily, no data weekly, the bootstrap every 7 days |
| Maintenance windows | 100, 100 monitors each, 7 days one-off, 1 minute to 24 hours recurring and shorter than the gap between runs |

- **Memory.** The scheduler's list of due monitors carries no credential. A check reads its own headers and body, at most 24 KiB, and 16 checks run at a time, so under 400 KiB in flight. The windows, at most 100, are read by the writer when an incident opens, and the sweep reads only incidents still held, a few KiB.
- **Disk.** The new columns of `monitors` hold at most about 25 KB a row, 25 MB at 1,000 monitors at the bounds, and usually a few hundred bytes. The RDAP tables hold one row per domain and one bootstrap of about 100 KB. `expiry_warnings` holds at most two rows per project and subject. The windows are a few KiB. Check rows grow by nothing.
- **Work.** A TCP check is one connection. A DNS check is one datagram, two with a TCP retry. RDAP adds at most 1,000 requests a day. The expiry stage is a comparison and one row read in the transaction that stores a check. Refusing a recurring length walks at most 10,000 runs of the crontab once, at `add` and `edit`.

### Security

- **Credentials** in headers and bodies are kept as channel URLs are. In plain text in the database and so in backups, never printed, never in the ledger, never in an error text, `NULL` through `sql`. Encrypting them at rest is out of scope, as the database already holds channel secrets and webhook URLs in the same way, and a key on the same disk would protect nothing.
- **Redirects** keep credentials on their origin, and methods with effects never follow one (see "HTTP requests").
- **Untrusted bytes.** A certificate, a DNS reply and an RDAP answer come from servers anyone may run. Each has a pure parser with a size cap, a fuzz target and fixtures captured from real servers, as every parser in Davy has. Notices cut a text to 200 characters and Slack escapes `&`, `<` and `>` (`src/alert/notice.rs`), which does not remove a control byte or a line break, so nothing from these servers reaches a notice as it came. A certificate gives two dates, and a handshake that fails gives a fixed phrase, an alert number or Apple's numeric code, never a verifier's text. A DNS reply gives values as `Printable`, escaped in `dns.rs`. A registry gives a date, and its errors are Davy's own text. The host in a notice is the one the operator typed.
- **Who changes what.** Monitors and windows are added and changed at the CLI only, as before. A window delays alerts, so an agent that could add one could hide an outage it caused, and a prompt carries text that others wrote. No agent starts or ends a window. Held incidents stay visible everywhere, so a window hides an alert, never an incident.
- **Trust boundaries.** `docs/architecture.md` gains the RDAP task in the list of outbound connections, always under `Reach::Public`, and the module list gains the new files. No new caller.

### MCP tools

One new tool, which takes the server from 25 tools to 26.

| Tool | Level | Input | Output |
|---|---|---|---|
| `monitors` | `read` | `project?` (slug), `monitor?` (id), `checks?` (0 to 100, with `monitor` only, default 20) | Each monitor with its id, project, name, kind, state and target. For HTTP the method, the URL as the web UI shows it without query and user info, the header names, the body's size, the expected statuses and whether it follows redirects. For a heartbeat its schedule, never its token. For TCP the host, port and `tls`. For DNS the name, type, expected values and resolver. Then its interval and timeout, its last check, its open incident with `held_by` and `held_until`, its certificate (`host`, `expires_at`, `days_left`, `warns_at`) and domain (`name`, `state`, `expires_at`, `days_left`, `warns_at`), the windows that cover it with `active` and the next span, and with `monitor` its newest checks. Then every window. Never a header value, a body, a heartbeat token or a query string. |

| Level | What it reaches of monitors and windows |
|---|---|
| `read` | `monitors`, and `sql` with the credential columns read as `NULL` |
| `triage` | the same |
| `full`, unlocked or not | the same |

- No level adds, edits or removes a monitor or a window, starts or ends a window or turns an expiry warning off. An agent with a shell on the host runs the CLI as the person who gave it the shell.
- `monitors` gets its rows in `access::need` and in the tools and classification tables of "Agent tokens", and its call in `e2e/mcp.mjs`. A read leaves no ledger row, as for every read tool.
- `schema` gains the new columns and tables, and `sql` reads them, `monitors.headers` and `monitors.body` as `NULL`.

### CLI

- `davy monitor add PROJECT NAME --url URL [--method M] [--header H]... [--basic-auth U:P | --bearer T] [--body B] [--expect-status S] [--no-redirects] [--keyword K | --no-keyword K] [--tls-expiry 14d|off] [--domain D [--domain-expiry 30d|off]]`.
- `davy monitor add PROJECT NAME --tcp HOST:PORT [--tls [--tls-expiry 14d|off]] [--domain D ...]`.
- `davy monitor add PROJECT NAME --dns NAME [--type T] [--expect V]... [--resolver IP[:PORT]] [--domain D ...]`.
- `davy monitor add` prints a note for a method with effects, the `--domain` hint for a host of two labels, and the resolver warning of "Reaching targets".
- `davy monitor edit ID` takes the same flags for its kind, with `--no-headers`, `--no-body`, `--no-expect-status`, `--redirects`, `--no-tls`, `--no-expect`, `--no-resolver` and `--no-domain`.
- `davy monitor list` keeps its target as today, the full URL of an HTTP monitor and the ping path of a heartbeat, as operators copy them from there and the CLI runs as the person who owns the data directory. A TCP monitor's target is `host:port`, a DNS monitor's `name type`. It adds the header names, the body's size, the expected statuses, the days left of the certificate and the domain, and a held incident. Its `--json` keeps every field it has and gains these new fields, built by the same function as the `monitors` tool's. The tool and the web UI keep their own target without query, user info or token.
- `davy maintenance add (--monitor ID... | --project SLUG) (--from T --until T | --from T --for D | --for D | --cron EXPR [--zone Z] --for D) [--note N] [--announce PAGE --title T --message M [--yes]]` prints the window's id and its next span. A recurring length not shorter than the gap between runs is refused with the two runs that are too close.
- `davy maintenance list [--json]` shows each window with its scope, its span or schedule, whether it is active, its next span, the incidents it holds and its notice. `davy maintenance edit ID (--until T | --for D)`, `end ID`, `remove ID`.
- All of them write the database beside a running server, as `davy monitor add` does, and the server sees the change within a second.

### Web UI

- The Uptime page shows the new kinds with their targets as the `monitors` tool shows them, the header names, the expected statuses, the days left of the certificate and the domain, with a mark at or under the warning point, and an incident held by a window as "held by maintenance 3". A Maintenance list under the monitors shows the windows, the active ones first.
- `GET /ui/api/monitors` and `/ui/api/monitors/{id}` gain the fields of the `monitors` tool, built by the same function, and `GET /ui/api/maintenance` lists the windows.
- No form. Monitors and windows are made at the CLI, and the empty Maintenance list shows the command. The first visit grows by under 1 KB with Brotli, measured with `scripts/ui <dir>`.

### Doctor

- `reach` gains the TCP and DNS cases of "Reaching targets".
- A new check `expiry`. It warns for each monitor whose certificate or domain is at or past its warning point, with the days left, for each domain with no data from its registry, for each domain whose lookups have failed for more than 3 days with the last error, and when the bootstrap is older than 14 days while a monitor names a domain. It names, as a note in its detail, each monitor on an `http` URL whose last check ended on `https`, as the first hop goes in the clear and the `https` URL checks the same site without it. Ok otherwise, with the nearest date.
- A new check `maintenance`. It warns while a window is active, naming it and the incidents it holds, and for an announced window whose notice shows another span. Ok otherwise, with the number of windows and the next span.

### Migrations 35 to 40

Each step that changes the schema brings its own migration (see "Implementation plan").

```sql
-- 35, HTTP requests
ALTER TABLE monitors ADD COLUMN method TEXT;              -- NULL is GET
ALTER TABLE monitors ADD COLUMN headers TEXT;             -- JSON [[name, value], ...], a credential
ALTER TABLE monitors ADD COLUMN body BLOB;                -- a credential
ALTER TABLE monitors ADD COLUMN statuses TEXT;            -- "200-299,301", NULL is below 400
ALTER TABLE monitors ADD COLUMN redirects INTEGER;        -- NULL follows as the method allows, 0 judges the first answer

-- 36, certificates
ALTER TABLE monitors ADD COLUMN tls_expiry_s INTEGER;     -- NULL is off
ALTER TABLE monitors ADD COLUMN tls_host TEXT;            -- "host:port" that served the last certificate, only to look at
ALTER TABLE monitors ADD COLUMN tls_valid_from INTEGER;
ALTER TABLE monitors ADD COLUMN tls_not_after INTEGER;     -- 253402300799000 for a certificate that never expires
UPDATE monitors SET tls_expiry_s = 1209600 WHERE kind = 'http';
CREATE TABLE expiry_warnings(project_id INTEGER NOT NULL REFERENCES projects(id),   -- subject: the monitor id in decimal, or the domain
  what TEXT NOT NULL CHECK(what IN ('certificate','domain')), subject TEXT NOT NULL,
  stage INTEGER NOT NULL CHECK(stage IN (1,2)), not_after INTEGER NOT NULL,
  PRIMARY KEY(project_id, what, subject, stage));
CREATE INDEX expiry_warnings_after ON expiry_warnings(not_after);

-- 37, TCP
ALTER TABLE monitors ADD COLUMN host TEXT;                -- tcp, and the name of dns from 38
ALTER TABLE monitors ADD COLUMN port INTEGER;
ALTER TABLE monitors ADD COLUMN tls INTEGER;              -- 1 makes a handshake

-- 38, DNS
ALTER TABLE monitors ADD COLUMN dns_type TEXT;
ALTER TABLE monitors ADD COLUMN dns_expect TEXT;          -- JSON array of normalized, escaped values
ALTER TABLE monitors ADD COLUMN resolver TEXT;            -- "ip:port", NULL is the first nameserver

-- 39, domains
ALTER TABLE monitors ADD COLUMN domain TEXT;
ALTER TABLE monitors ADD COLUMN domain_expiry_s INTEGER;
CREATE INDEX monitors_domain ON monitors(domain) WHERE domain IS NOT NULL;
CREATE TABLE rdap_bootstrap(id INTEGER PRIMARY KEY CHECK(id = 1), body TEXT NOT NULL, fetched_at INTEGER NOT NULL);
CREATE TABLE rdap_domains(name TEXT PRIMARY KEY,
  state TEXT NOT NULL CHECK(state IN ('pending','ok','no_data','failed')),
  expires_at INTEGER, checked_at INTEGER, next_at INTEGER NOT NULL,
  failures INTEGER NOT NULL DEFAULT 0, error TEXT);        -- error is Davy's own text
CREATE INDEX rdap_domains_next ON rdap_domains(next_at);

-- 40, maintenance windows
CREATE TABLE maintenance(id INTEGER PRIMARY KEY AUTOINCREMENT,
  scope TEXT NOT NULL CHECK(scope IN ('project','monitors')),
  project_id INTEGER REFERENCES projects(id),
  starts_at INTEGER, ends_at INTEGER, cron TEXT, zone TEXT, length_s INTEGER, cut_at INTEGER,
  note TEXT, notice_id INTEGER REFERENCES status_notices(id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL,
  CHECK((scope = 'project') = (project_id IS NOT NULL)),
  CHECK((starts_at IS NOT NULL AND ends_at IS NOT NULL AND ends_at > starts_at
         AND cron IS NULL AND zone IS NULL AND length_s IS NULL AND cut_at IS NULL)
     OR (starts_at IS NULL AND ends_at IS NULL AND notice_id IS NULL
         AND cron IS NOT NULL AND zone IS NOT NULL AND length_s IS NOT NULL AND length_s BETWEEN 60 AND 86400)));
CREATE INDEX maintenance_project ON maintenance(project_id);
CREATE INDEX maintenance_notice ON maintenance(notice_id);
CREATE TABLE maintenance_monitors(
  maintenance_id INTEGER NOT NULL REFERENCES maintenance(id) ON DELETE CASCADE,
  monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  PRIMARY KEY(maintenance_id, monitor_id));
CREATE INDEX maintenance_monitors_monitor ON maintenance_monitors(monitor_id);
ALTER TABLE incidents ADD COLUMN held_by INTEGER;         -- the window that held it, kept after the window goes
ALTER TABLE incidents ADD COLUMN held_until INTEGER;      -- NULL when not held or already sent
CREATE INDEX incidents_held ON incidents(held_until) WHERE held_until IS NOT NULL;
```

- No table is rebuilt. `kind` has no `CHECK`, so `tcp` and `dns` need no change of it, and the store refuses any other value.
- 36 turns TLS expiry on for every HTTP monitor, `http` URLs included, as a check reads a certificate only when it ends on `https`. A filter on `url LIKE 'https:%'` would leave out the `http` URLs that redirect to `https`.
- `expiry_warnings` and `maintenance` have `project_id`, so each takes its place in `OWNED` in `src/removal/sweep.rs`, as the test there requires, with `Lead::Project`. The primary key of `expiry_warnings` and `maintenance_project` let each batch find its rows through an index, as `every_statement_of_the_sweep_finds_its_rows_through_an_index` checks. `maintenance.project_id` has no `ON DELETE CASCADE`, as on `monitors`, because the sweep empties the table before the project's row goes, and a cascade would suggest the row goes another way.
- A window of listed monitors has no project. `monitor remove` and the removal sweep delete its rows of `maintenance_monitors` through the cascade on `monitor_id`, and the monitor sweep deletes each window of scope `monitors` with no row left, reading at most 100 windows. The `CHECK` ties the scope to `project_id`, and a window of scope `monitors` without monitors is the state the sweep clears and the limit does not count.
- `incidents.held_by` has no foreign key. It records which window held an alert, also after the window is removed, and a delete of a window therefore reads no index of `incidents`. Ending or removing a window finds the incidents it holds through `incidents_held`, which holds only incidents still held. `maintenance_notice` serves the foreign key of `notice_id` when a status notice is deleted.
- `rdap_domains` has no project. A domain no monitor names is deleted by the sweep, through `monitors_domain`, and a removed project's monitors take their names with them.
- `sql` reads `monitors.headers` and `monitors.body` as `NULL`, added to the list in `src/query.rs` with a test in the commit of migration 35.
- Each migration has a test from the schema before it. 36 starts with an `https`, an `http` and a heartbeat monitor and asserts that both HTTP monitors get `tls_expiry_s` and the heartbeat does not. 40 asserts the `CHECK` refuses a window without a time or with a project of scope `monitors`, and a project removal that deletes its windows and warnings.

### Out of scope

- Probes in several places, and anything that needs them to agree.
- UDP checks, ICMP ping, SMTP, POP3 and IMAP checks.
- DNSSEC validation and checks of a zone's own name servers one by one.
- whois. Port 43, free text in a format per registry, and rate limits nobody publishes.
- The Public Suffix List and guessing the registered domain.
- Client certificates, skipping TLS verification, and checks of a certificate chain beyond what verification does.
- Alerts on slow answers, JSON assertions on bodies, checks of several steps and checks in a browser.
- Following a redirect with `POST`, `PUT`, `PATCH` or `DELETE`.
- Credentials encrypted at rest.
- Agents adding monitors or windows, starting or ending windows, and forms for either in the web UI.
- Editing one run of a recurring window, and holding issue alerts.

### Implementation plan

Each step is one commit and ends in a check that passes. The hidden flag `--unstable-uptime`, on `davy serve`, `davy monitor` and `davy maintenance`, gates every part until step 17 removes it. Without it the new flags and `davy maintenance` refuse, the server checks no TCP or DNS monitor, sends no RDAP request and no `monitor.expiring`, holds no alert and lists no `monitors` tool. Only tests, `examples/` and `e2e/` set it. Step 2 needs no gate, as no monitor holds a method, a header, a body, a status list or `--no-redirects` until the flags of step 3 store one, and a row from before reads as the `GET` it was. Step 4 needs none either. It stores dates that only the `sql` tool reads and nothing sends before step 5, and a certificate the verifier refuses failed the check before it too, now with the reason `Tls` and Davy's text, which the changelog says.

Each step that changes the schema brings its own migration, 35 to 40, and no step changes a table an earlier step made. `main` is always releasable, and a patch release, such as a security fix, can be cut from any commit between the steps. A migration that shipped in a release never changes, so one migration for all the steps, landed first and shaped later, would freeze in whatever form it had at that release. A release between the steps then holds columns the server does not use yet, and nothing a later step has to undo. The TLS expiry that migration 36 turns on for existing monitors waits for the flag too.

No test sleeps or waits on wall time. The clock is a parameter of the store, the expiry stages, the windows and the RDAP task, timeouts are parameters that tests set to milliseconds, and local servers stand for sites, ports, resolvers and registries. The code goes in `src/monitor/{http,name,tcp,dns,cert,rdap,expiry,maintenance}.rs` and `src/mcp_monitors.rs`, each with its own test file, and `src/net.rs` gains `connect`, the same-origin policy and the walk into `io::Error::get_ref`. `src/monitor/check.rs` dispatches on the kind and stays under 300 lines.

1. **Model.** The types and parsers of "Data shapes", the limits as constants and `Hidden`. No migration. `Target` and `Reason` gain their new variants in the steps that store and produce them (2, 4, 6 and 8), so no match on them meets a kind the store cannot hold yet. `Target::Http { url, expect, timeout }` becomes `Target::Http(HttpTarget)` in step 2. `NewMonitor` carries `Expiry` from step 5 and its domain from step 9. The stages and `warns_at` of `expiry.rs` and the notice come with step 5, `Registration` with step 9, the windows of `maintenance.rs` with step 11 and `Hold` with step 12. Ends in parser tests with literal values for every refusal. They cover each refused header name, also written with `_`, `Accept-Encoding`, a value with a line break, 21 headers, 8 KiB of headers and one byte more, a body without a `Content-Type` value, a status of 600, a range turned around, a body with `GET` or `OPTIONS`, a keyword with `HEAD`, a domain that is not a parent or holds `_`, hosts written to reach another address, a resolver with a zone or an unspecified address, a null MX, and `_dmarc.example.com` and `_acme-challenge.example.com` accepted as `DnsName`.
2. **HTTP requests in the checker.** Migration 35, the store's reads and writes of its columns, `due` without credentials and the pool of read-only connections, the method, headers and body on the wire, expected statuses, which methods follow redirects, the three clients, the same-origin rule and `Redirect`, and `sql` reading `headers` and `body` as `NULL`. Ends in tests against local servers for each method, the headers and body that arrive, each method on a `301`, `302`, `303`, `307` and `308` (a `HEAD` that stays `HEAD` on a `303`, a `DELETE` whose second server gets nothing), a bearer token and an `X-Api-Key` kept from another origin, an `Accept` header that follows, each expected status case, the due type without credentials and a check that reads 24 KiB from its row, `sql` reading `NULL`, and the migration test.
3. **HTTP flags at the CLI.** `--method`, `--header`, `--basic-auth`, `--bearer`, `--body` with `@FILE` and `@-`, `--expect-status`, `--no-redirects` and their `--no-` forms on add and edit, `--header @FILE` dropping a trailing CR from each line so a file saved with CRLF line ends reads as one with LF, the note for methods with effects, and the new fields of `davy monitor list` and its `--json` with the target as today. Until this step `edit --url` keeps the stored headers and body, so a credential would go to the new URL. An edit that moves the URL to another origin while a header off the safe list or a body is stored is refused unless it gives them again or clears them, and the refusal names the flags of each (see "Moving the URL"). An edit repairs a row whose request no longer parses. It parses only the columns the edit keeps, each on its own, so `--header`, `--no-headers`, `--body` and `--no-body` replace a value that is `Unreadable` in the checker, or of the wrong SQLite type, instead of failing to read it. A kept column that does not parse is refused with the error of the read and the flag that replaces it. The new flags carry `hide = true` and `edit` an `override_usage` with the flags it had, so no `--help` shows them before step 17. Ends in CLI tests on a fixture data directory of each flag and refusal, the gate on add and edit, the URL moved to another origin with a bearer token and with a body, to the same origin in each spelling, and with `--no-headers`, the note of dropped headers, a row with a refused header repaired by `--header` and by `--no-headers`, a column of the wrong type repaired by its flags, `redirects` in the list, `--help` without the new flags, the old `--json` fields unchanged byte for byte, and the marker test over every `davy monitor` command, the `sql` tool and doctor. `/ui/api` as it is keeps its own marker test in `src/ui/uptime_tests.rs`.
4. **Certificates in checks.** `cert.rs` with its fuzz target and fixtures, `tls_info` on the checker, migration 36 with `expiry_warnings` in `OWNED`, the default of 14 days for new HTTP monitors, the certificate's host, port and dates stored with each check, `Reason::Tls` read through `get_ref` with Davy's text only, resumption off, a URL edit clearing the stored certificate, and `rustls` and `rustls-platform-verifier` as direct dependencies. Ends in tests with a local TLS server and a test root of the stored dates, one client storing a renewed certificate at its next check, a certificate expiring between two checks failing the second, the leaf's dates read through an intermediate, a certificate for another name, an expired certificate behind a redirect, an unreadable certificate keeping the stored one, a URL edit clearing it, a hostile verifier text reduced to Apple's code, an `http` URL whose host is not a DNS name that redirects to `https` storing the `https` host, an answer over plain `http` clearing the dates and a failed check keeping them, an expired and a not yet valid certificate failing with Davy's text on Linux and macOS, a root not trusted, and the migration test.
5. **Certificate warnings.** The stages and `warns_at` with a quarter of the lifetime, `monitor.expiring` for certificates in the webhook, Slack and e-mail bodies, the dedupe through `expiry_warnings` and the sweep's delete of its old rows, `--tls-expiry` on add and edit, and doctor's `expiry` for certificates. Ends in tests of each stage, a 6 day certificate warning 36 hours ahead, a renewal that warns no more, an endpoint redirecting to a new host at every check sending one notice, the rows of a monitor deleted on a URL edit and on its removal, two certificates that alternate sending one notice each, a certificate already past its point at the upgrade sending one, a fixed webhook body, and doctor's warning and its note for an `http` URL.
6. **TCP checks.** `net::connect`, `tcp.rs`, migration 37, `--tcp` and `--tls`, the direct dependencies, the rollup and status components counting TCP monitors, doctor's `reach` for TCP, and the TCP part of `e2e/reach.mjs`. Ends in tests of a local listener, a closed port, a handshake that never answers within a short timeout, a certificate for another name, an IP literal verified against its IP address, `NotPublic` for a literal and for `localhost` under `public`, a status component over a TCP monitor, doctor naming the monitor by id, and `e2e/reach.mjs` passing.
7. **The DNS message.** `dns.rs` writing the query and reading the reply into `Printable` values, where a name's labels are joined by `.` and a dot inside a label prints as `\046`, so `a.b` as one label never reads as two, the fuzz target `dns_message` and the fixtures. No migration and no network. Ends in tests of each record type from the fixtures, a compression loop and a forward pointer refused, `OPT`, `RRSIG` and `DNAME` records skipped, a reply of 150 records read to 100, and the control bytes escaped.
8. **DNS checks.** The UDP and TCP client, the resolver rules, migration 38, `--dns`, the warning of `add` about the first nameserver, the rollup and status components counting DNS monitors, doctor's `reach` for DNS, and the DNS part of `e2e/reach.mjs`. Ends in tests against a local responder of a CNAME chain, `NXDOMAIN`, a missing value, a reply with a wrong ID or from another port dropped, a truncated reply asked again over TCP, the control bytes escaped in the check row and every notice body, the system resolver refused under `public`, the warning of `add`, a status component over a DNS monitor, and `e2e/reach.mjs` passing.
9. **Domains in the store.** `rdap.rs` with its fuzz target `rdap_domain` and fixtures, migration 39, `--domain`, `--domain-expiry` and `--no-domain`, an HTTP monitor whose URL host `Host::of_url` refuses, such as `https://a*b.example/` that the URL parser takes, built with no host, so it keeps its TLS warning and `--domain` on it is refused with the error of `Expiry::new`, the hint of `add` for a host of two labels, and the state `pending` in `davy monitor list`. No request yet. Ends in parser tests of each fixture, CLI tests of each refusal and of the hint, and the migration test.
10. **The RDAP task.** The eighth task of `davy serve` with `Reach::Public`, the bootstrap and its URLs with and without a trailing `/`, the cadence and backoff, the errors in Davy's words, the domain notices through `expiry_warnings`, and doctor's `expiry` for domains. Ends in tests against a local RDAP server whose bootstrap URL the task takes as a parameter, of an expiry, no data, a `404`, a `429` with `Retry-After`, a body over 256 KiB, the backoff, one request for two monitors naming one domain, no request when no monitor names one, a redirect to a private address refused under `--reach any`, a registry error text kept out of the database, and each doctor warning.
11. **Windows in the store.** `maintenance.rs` with `run_at`, `next` and `fits`, migration 40, adding, editing, ending and removing a window in the store with their ledger rows, the 100 limit, the deletes of the sweep, and `maintenance` in `OWNED`. Ends in tests with literal times of a one-off window, a recurring window across a DST change in `Europe/Prague`, `--cron "0 * * * *" --for 1h` refused with its two runs, `end` on a recurring run, two connections at the limit, a window whose last monitor is removed deleted and not counted, a project removal, and the migration test.
12. **Holding and releasing alerts.** The hold when an incident opens, `held_until` and `held_by`, the release by time in the sweep, the close while held and the close after `held_until`, the effect of `edit`, `end` and `remove` on held incidents, and `held_by` and `started_at` in the released `monitor.down`. Ends in tests of an incident held and closed quietly, one held and sent at the end, one opened before the window that still gets its `monitor.up`, a sweep that runs after the next run began still releasing, two windows that overlap holding to the later end, a recurring run that overlaps its next run on a DST night, a removal that releases what it holds, and the fixed webhook and Slack bodies.
13. **`davy maintenance` and doctor.** `add`, `list`, `edit`, `end` and `remove` behind the flag, their output and `--json`, and doctor's `maintenance`. Ends in CLI tests on a fixture data directory of each command and refusal and of doctor while a window is active.
14. **Announcing.** `--announce` on `add`, the publish questions of `end` and `edit` on an announced window, the two spans in `list`, and doctor's warning when they differ. Ends in tests of a window that publishes its notice after the question, a refusal without a terminal and without `--yes`, a refusal for a window that covers no component of the page, and doctor naming a window whose notice was moved through `davy status`.
15. **MCP.** `monitors` in `src/mcp_monitors.rs`, its `access::need` row, its rows in "Agent tokens", `schema`, and its call in `e2e/mcp.mjs`. Ends in a test per field, the marker test extended to its answer with the heartbeat token and the query string, and access tests that a `read` token reads it and that no tool of any level changes, starts or ends a monitor or a window.
16. **Web UI.** The Uptime page and its API fields, the Maintenance list and its route. Ends in UI tests of a monitor of each kind, a held incident and a window, the marker test extended to the new routes and fields, and the bundle size printed by `scripts/ui`.
17. **Open it, end to end and docs.** The flag goes. The flags of `src/monitor/cli_request.rs` and the `--no-` forms of `edit` lose `hide = true`, `edit` loses its `override_usage`, and the help of `edit --url` names the origin rule again, as in `The URL an HTTP check GETs. Refused for another origin while a header off the safe list or a body is stored, unless the edit gives them again or clears them`. A test then asserts both `--help` texts list the flags. `e2e/uptime.mjs` in `e2e/run.sh` starts `davy serve` with a local site, TLS server, TCP listener, DNS responder and webhook receiver. It adds a `POST` monitor with a bearer token and checks the receiver saw it, then a TCP and a DNS monitor, takes each down and back, and asserts the notices. It opens a window, takes the site down and up inside it and asserts nothing was sent, then takes it down across the window's end and asserts one `monitor.down` with `held_by`. `docs/install.md` gains the resolver advice for `--reach public`. README, CHANGELOG with the upgrade line on TLS expiry, and the roadmap. Ends in `e2e/run.sh` passing.

### Settled questions

- Expiry is a property of a monitor, not a kind. The certificate comes with the check, and a domain belongs to the host a monitor already names.
- Certificate expiry is a notice, not an incident. An incident means down, and a certificate that expires in two weeks is not.
- TLS expiry is on by default for HTTP monitors, existing ones included, at 14 days or a quarter of the lifetime. The changelog says so, a certificate already past its point at the upgrade sends one notice per monitor, and off is one flag.
- A warning goes once per project, subject, stage and `notAfter`, so certificates that alternate behind one name do not repeat it. The subject of a certificate is the monitor, never the host that served it, which the answering server picks.
- Domain expiry is opt-in with an explicit name, as there is no Public Suffix List in the binary. `add` hints at `--domain` for a host of two labels.
- RDAP only, the bootstrap cached for 7 days, a domain daily, always under `Reach::Public`. No data is a state, shown and not alerted.
- Header values and bodies are credentials, kept as channel URLs are. Edits replace the list. The due list carries none.
- `POST`, `PUT`, `PATCH` and `DELETE` never follow a redirect. A monitor with `Authorization` or headers beyond the safe list follows redirects only within its origin.
- `Host`, `Accept-Encoding` and the forwarding headers are refused, so a header cannot pick a target the URL does not, and `--reach` stays the guard.
- `davy monitor list` keeps its full target. The tool and the web UI never show a query, a login or a token.
- A TCP check sends nothing but a TLS handshake. No UDP and no ICMP.
- A DNS check uses its own small parser, written by hand with a fuzz target, not `hickory-proto`. One query, six record types, and a fuzz target cost less than a dependency tree. Every value from a reply is escaped to printable ASCII.
- The DNS resolver is an IP literal. Under `public` it must be public and on port 53, so the system resolver of most hosts is refused, and `add` warns about it.
- Expected DNS values are a subset of the answer.
- A maintenance window holds alerts and keeps checks, history and status pages as measured. A status maintenance notice tells readers. A window can announce a notice, and a notice never holds alerts.
- A held alert carries its own end, set when the incident opens, and is released by time. A recurring window must be shorter than the gap between its runs.
- Windows cover listed monitors or a project. There are no monitor groups.
- Agents read monitors and windows at `read` and change neither at any level. No agent starts or ends a window.
- Each step that changes the schema brings its own migration, as `main` is always releasable.
