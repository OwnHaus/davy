// Made from the Rust types by `DAVY_WRITE_TYPES=1 cargo test ui::types`.
// Do not edit.

export type Me = { email: string, 
/**
 * How far the person reaches. Reads are open at every level.
 */
level: Level, };

export type Login = { email: string, password: string, next?: string, };

export type LoggedIn = { email: string, next: string, };

export type Welcome = { secret: string, password: string, };

export type Welcomed = { email: string, };

export type NewPassword = { current: string, new: string, };

export type SignInOptions = { 
/**
 * The label of "Sign in with LABEL", without a provider `null`.
 */
provider: string | null, passwords: boolean, };

export type Sort = "last_seen" | "events" | "first_seen";

export type Status = "unresolved" | "resolved" | "ignored";

export type Project = { slug: string, 
/**
 * The [`RELEASES`] releases seen first most recently.
 */
releases: Array<string>, };

export type IssueRow = { id: number, project: string, title: string, culprit: string | null, level: string, status: Status, count: number, first_seen: string, last_seen: string, 
/**
 * Events in each of the [`HOURS`] hours from `IssuePage::hours_from`.
 */
hourly: Array<number>, 
/**
 * When a person discarded the issue, null when it is not discarded.
 */
discarded_at: string | null, };

export type IssuePage = { issues: Array<IssueRow>, 
/**
 * The cursor of the next page, when there is one.
 */
next: string | null, 
/**
 * The start of the first hour of every row's hourly chart.
 */
hours_from: string, };

export type IssueDetail = { id: number, project_id: number, project: string, title: string, culprit: string | null, level: string, status: Status, resolved_in_release: string | null, resolved_at: string | null, regressed_at: string | null, first_seen: string, last_seen: string, event_count: number, 
/**
 * When a person discarded the issue, null when it is not discarded:
 * a discarded issue's new events are counted, not stored, so its
 * `last_seen` stops while the error goes on, see src/discard.rs.
 */
discarded_at: string | null, };

export type ReleaseCount = { release: string, events: number, last_seen: string, };

export type IssueDay = { count: number, 
/**
 * The release with the most events that day, the first in byte order
 * among equals, null when no event of the day names one.
 */
release: string | null, };

export type IssueView = { issue: IssueDetail, hourly: Array<number>, hours_from: string, 
/**
 * The last 98 UTC days, oldest first, the last one today.
 */
days: Array<IssueDay>, 
/**
 * The start of the first of `days`.
 */
days_from: string, 
/**
 * Where the project's error retention begins, when that is after
 * `days_from`, else null.
 */
kept_from: string | null, releases: Array<ReleaseCount>, 
/**
 * The issue's tickets, opening ones included.
 */
links: Array<IssueLink>, 
/**
 * The tracker channels it has no ticket in yet.
 */
trackers: Array<IssueTracker>, };

export type EventItem = { event_id: string, timestamp: string, release: string | null, environment: string | null, 
/**
 * Whether Davy kept the payload. The newest event and a sample of the rest keep one.
 */
stored: boolean, };

export type EventPage = { events: Array<EventItem>, next: string | null, };

export type Cut<T> = { items: Array<T>, more: number, };

export type EventView = { event_id: string, timestamp: string | null, level: string, platform: string | null, release: string | null, environment: string | null, message: string | null, trace_id: string | null, 
/**
 * In the order the SDK sent them, the exception that was thrown last
 * at the end.
 */
exceptions: Cut<ExceptionView>, breadcrumbs: Cut<Breadcrumb>, tags: Cut<Pair>, request: Request | null, user: Cut<Pair>, 
/**
 * Runtime, os and browser first, then the rest by name.
 */
contexts: Cut<Context>, };

export type ExceptionView = { type: string | null, value: string | null, mechanism: string | null, handled: boolean | null, 
/**
 * The innermost frame, where it was thrown, at the end.
 */
frames: Cut<FrameView>, };

export type FrameView = { function: string | null, module: string | null, filename: string | null, abs_path: string | null, lineno: number | null, colno: number | null, in_app: boolean, pre_context: Array<string>, context_line: string | null, post_context: Array<string>, 
/**
 * Where the frame was in the minified file, when a source map moved
 * it, as `file:line:column`.
 */
minified: string | null, };

export type Breadcrumb = { timestamp: string | null, type: string | null, category: string | null, level: string | null, message: string | null, data: Cut<Pair>, };

export type Pair = { key: string, value: string, };

export type Request = { method: string | null, url: string | null, };

export type Context = { name: string, fields: Cut<Pair>, };

export type LogSource = "logtail" | "otlp" | "sentry" | "vercel" | "davy";

export type LogLevel = "trace" | "debug" | "info" | "warn" | "error" | "fatal";

export type JsonValue = number | string | boolean | Array<JsonValue> | { [key in string]: JsonValue } | null;

export type LogLine = { timestamp: string, timestamp_ns: string, project: string, source: LogSource, level: LogLevel, service: string | null, message: string, trace_id: string | null, span_id: string | null, attributes: { [key in string]: JsonValue }, };

export type ColdCut = { 
/**
 * When the read ran out of time, in nanoseconds: logs from the start
 * of the range to here may be missing.
 */
unscanned_to: string | null, 
/**
 * Rows, blocks and files left out because they failed a check.
 */
corrupt_rows: number, corrupt_blocks: number, corrupt_files: number, 
/**
 * Whether the object store, not the time, stopped the read.
 */
store_failed: boolean, };

export type Logs = { 
/**
 * Which logs these are, in words.
 */
scope: string, 
/**
 * Oldest first.
 */
logs: Array<LogLine>, 
/**
 * What the search left out of cold days, none when it read them all.
 */
cut: ColdCut | null, };

export type LogPage = { 
/**
 * Newest first.
 */
logs: Array<LogLine>, 
/**
 * The cursor of the page before this one, when it is full.
 */
before: string | null, 
/**
 * What the search left out of cold days, none when it read them all.
 */
cut: ColdCut | null, };

export type LogHistogram = { from: string, step: string, counts: Array<number>, 
/**
 * What the count left out of cold days, none when it read them all.
 */
cut: ColdCut | null, };

export type StatusChange = { issues: Array<number>, status: Status, release?: string, };

export type Redirects = "all" | "same_origin" | "none";

export type UptimeRequest = { method: string, headers: Array<string>, body_bytes: number | null, 
/**
 * The expected statuses, such as `200-299,301`. None counts every
 * status below 400 as up.
 */
statuses: string | null, 
/**
 * Which redirects the check follows, as the checker picks its
 * client: `all`, `same_origin` or `none`.
 */
redirects: Redirects, } | { unreadable: string, };

export type UptimeCheck = { at: string, ok: boolean, status: number | null, ms: number | null, reason: string | null, };

export type UptimeIncident = { id: number, started_at: string, reason: string | null, 
/**
 * The window that holds or held its alert.
 */
held_by: number | null, 
/**
 * When its held `monitor.down` goes out, `None` once the hold ended
 * or was released and the alert went out.
 */
held_until: string | null, };

export type UptimeCertificate = { 
/**
 * The `host:port` that served it.
 */
host: string | null, expires_at: string | null, days_left: number | null, 
/**
 * `None` while its warning is off.
 */
warns_at: string | null, 
/**
 * Its `notAfter` is 9999-12-31, past the last time Davy writes, so
 * its dates are `None`.
 */
never_expires: boolean, };

export type UptimeDomain = { name: string, 
/**
 * `pending`, `ok`, `no_data` or `failed`.
 */
state: "pending" | "ok" | "no_data" | "failed", expires_at: string | null, days_left: number | null, 
/**
 * `None` while its warning is off or its expiry is unknown.
 */
warns_at: string | null, 
/**
 * Davy's text for a failed lookup, or for a `404` under `no_data`.
 */
error: string | null, };

export type UptimeMonitor = { id: number, project: string, 
/**
 * `None`, as each field a row holds, when its column cannot be read.
 */
name: string | null, 
/**
 * `http`, `heartbeat`, `tcp` or `dns`.
 */
kind: "http" | "heartbeat" | "tcp" | "dns" | null, state: State | null, 
/**
 * The URL of an HTTP monitor without login, query and fragment,
 * `host:port` of a TCP monitor, `name TYPE` of a DNS monitor, and
 * `None` for a heartbeat, whose ping URL is its credential, and for
 * a row that cannot be read.
 */
target: string | null, every_s: number | null, timeout_s: number | null, last_check: UptimeCheck | null, incident: UptimeIncident | null, certificate: UptimeCertificate | null, domain: UptimeDomain | null, 
/**
 * The ids of the windows that cover it, which the answer lists.
 */
windows: Array<number>, 
/**
 * The newest checks, newest first, when the pick asked for them.
 */
checks?: Array<UptimeCheck>, } & (UptimeRequest | { schedule: string, 
/**
 * The slug its check-ins carry, `None` for a ping URL only.
 */
slug: string | null, } | { host: string, port: number, tls: boolean, } | { dns_name: string, type: string, expect: Array<string>, resolver: string | null, } | { unreadable: string, });

export type MonitorKind = "http" | "heartbeat" | "tcp" | "dns";

export type State = "pending" | "up" | "failing" | "down";

export type Hour = { checks: number, failed: number, 
/**
 * The mean response time of the checks that have one, in milliseconds.
 */
ms: number | null, 
/**
 * An incident was open during some of the hour. A failed check alone
 * does not make an hour down, as it does not lower the uptime.
 */
down: boolean, };

export type MonitorRow = { id: number, project: string, name: string, kind: MonitorKind, 
/**
 * The scheme, host and path an HTTP monitor checks. The query and a
 * login may hold a credential, so they stay out, and a heartbeat's ping
 * URL is one, so it has none.
 */
url: string | null, state: State, 
/**
 * How often an HTTP monitor is checked, or the interval of a
 * heartbeat; 0 for a heartbeat on a calendar schedule.
 */
every_s: number, 
/**
 * What a heartbeat expects, such as `every 1h` or
 * `cron 0 * * * *, Europe/Prague`.
 */
schedule: string | null, 
/**
 * The slug of a heartbeat that takes Sentry SDK check-ins.
 */
slug: string | null, 
/**
 * When Davy last checked an HTTP monitor, or a heartbeat last pinged.
 */
last_heard: string | null, 
/**
 * When the open incident started.
 */
open_since: string | null, 
/**
 * Checks in each of the [`HOURS`] hours from `hours_from`.
 */
hourly: Array<Hour>, 
/**
 * The monitor as the MCP tool `monitors` shows it: its target and the
 * fields of its kind, its open incident and whether a window holds it,
 * its certificate and domain and the windows that cover it. Left out
 * for a monitor of a project being removed.
 */
tool?: UptimeMonitor, };

export type MonitorPage = { monitors: Array<MonitorRow>, 
/**
 * The start of the first hour of every row's hourly chart.
 */
hours_from: string, };

export type Incident = { id: number, started: string, resolved: string | null, reason: string, };

export type Check = { at: string, ok: boolean, status: number | null, ms: number | null, reason: string | null, };

export type MonitorDetail = { monitor: MonitorRow, hours_from: string, 
/**
 * The share of the last 7 days without an open incident, from 0 to 1,
 * counted from when the monitor was added. None for a monitor added
 * this millisecond.
 */
uptime_7d: number | null, uptime_30d: number | null, timeout_s: number | null, grace_s: number | null, last_ping: string | null, 
/**
 * When a heartbeat that gets no ping opens an incident: after its
 * interval and grace, at its next scheduled time plus margin, or at the
 * end of the maximum runtime of an open run. None before its first ping.
 */
expected_by: string | null, 
/**
 * The [`NEWEST`] newest incidents.
 */
incidents: Array<Incident>, 
/**
 * The [`NEWEST`] newest checks.
 */
checks: Array<Check>, };

export type MaintenanceSpan = { from: string, until: string, };

export type MaintenanceWindow = { id: number, scope: "project" | "monitors", project: string | null, monitors: Array<number> | null, from: string | null, until: string | null, cron: string | null, zone: string | null, length_s: number | null, cut_at: string | null, active: boolean, next: MaintenanceSpan | null, holds: Array<number>, notice: number | null, notice_span: MaintenanceSpan | null, notice_published: boolean | null, note: string | null, };

export type MaintenanceUnreadable = { id: number, unreadable: true, };

export type MaintenanceListed = MaintenanceWindow | MaintenanceUnreadable;

export type MaintenancePage = { 
/**
 * Every window, as `davy maintenance list --json` and the `monitors`
 * tool list them.
 */
windows: Array<MaintenanceListed>, };

export type Kind = "webhook" | "slack" | "email" | "teams" | "pagerduty" | "github" | "linear";

export type Channel = { id: number, 
/**
 * `None` for a channel of every project.
 */
project: string | null, kind: Kind, 
/**
 * The host of a webhook or Slack URL, because the whole URL of a Slack
 * webhook is a credential, or the address of an e-mail channel.
 */
to: string, feedback: boolean, unsent: number, failed: number, 
/**
 * Issue, feedback and operator notices not stored because their class
 * was full. Only someone who can make issues or operator alerts moves it.
 */
dropped: number, 
/**
 * Notices of monitors made by check-ins not stored because 100 waited.
 * Anyone with a public DSN can raise it, so it has its own count.
 */
sdk_dropped: number, 
/**
 * False for an e-mail channel whose recipient has not opened the
 * confirmation link, which gets no notice until then.
 */
confirmed: boolean, };

export type Delivery = "waiting" | "sent" | "failed";

export type Notification = { id: number, channel: number, 
/**
 * What it tells, such as `issue.created` or `monitor.down`.
 */
kind: string, created: string, delivery: Delivery, attempts: number, 
/**
 * When it was sent or given up on.
 */
done: string | null, 
/**
 * When the next try is due, while it waits.
 */
next_try: string | null, 
/**
 * Why the last try failed. It never holds the channel's URL.
 */
last_error: string | null, };

export type NotificationPage = { notifications: Array<Notification>, 
/**
 * The cursor of the next, older page, when there is one.
 */
next: string | null, };

export type ProjectKey = { slug: string, 
/**
 * What a Sentry SDK takes.
 */
dsn: string, 
/**
 * The public key in the DSN, which log shippers send as a bearer token.
 */
key: string, };

export type Endpoints = { public_url: string, 
/**
 * Where log shippers POST JSON or NDJSON.
 */
logs: string, 
/**
 * Where an OpenTelemetry exporter POSTs logs over HTTP.
 */
otlp: string, 
/**
 * Where agents connect, when the server has an admin token.
 */
mcp: string, projects: Array<ProjectKey>, };

export type First = "agent" | "project" | "error" | "symbolicated" | "log" | "monitor" | "delivered";

export type Step = { what: First, required: boolean, 
/**
 * When it was first done, or None while it is not.
 */
at: string | null, };

export type Setup = { steps: Array<Step>, };

export type ServerDefault = "default";

export type Setting = number | ServerDefault;

export type RetentionChange = { 
/**
 * Project slug.
 */
project: string, 
/**
 * Days of logs to keep, 1 to 36500, or "default" for the server's. Leave out to keep it as it is.
 */
logs_days?: Setting, 
/**
 * Days of errors to keep, by when Davy received them: events, their issues and user feedback. 1 to 36500, or "default". Leave out to keep it as it is.
 */
errors_days?: Setting, 
/**
 * Days of spans to keep, by when they ended, 1 to 36500, or "default". Leave out to keep it as it is.
 */
traces_days?: Setting, };

export type Kept = { days: number, 
/**
 * Whether the days come from the server, not the project.
 */
server_default: boolean, 
/**
 * RFC 3339. What is older is deleted: logs by their timestamp, errors
 * by when Davy received them.
 */
deletes_before: string, 
/**
 * The server's maximum, which `days` never exceeds, whatever the
 * project set. Only errors have one, and only when the server was
 * given `--max-error-retention-days`.
 */
server_max?: number, };

export type Retention = { project: string, logs: Kept, errors: Kept, traces: Kept, };

export type Counts = { 
/**
 * Raw bytes of the logs stored on the UTC day of their index, a line
 * indexed for tomorrow on today, the weight of the spans stored the
 * same way, and the bytes of the errors,
 * sessions, feedback and check-ins accepted that day.
 */
stored: Array<number>, 
/**
 * Records accepted, of every signal.
 */
accepted: Array<number>, 
/**
 * Log lines live drop rules dropped.
 */
filtered: Array<number>, 
/**
 * Error events of discarded issues, counted and not stored.
 */
discarded: Array<number>, 
/**
 * Items Davy refused past one of its rate limits, daily caps, or a
 * project's quota or spike rate.
 */
limited: Array<number>, 
/**
 * Items Davy accepted and then refused for another reason, such as a
 * check-in for a monitor that does not exist.
 */
refused: Array<number>, 
/**
 * Check-ins Davy could not read, too large or not valid.
 */
unreadable: Array<number>, 
/**
 * Items the SDKs reported they dropped before sending.
 */
sdk_dropped: Array<number>, };

export type ProjectDays = { project: string, 
/**
 * Raw bytes of the logs stored on the UTC day of their index, a line
 * indexed for tomorrow on today, the weight of the spans stored the
 * same way, and the bytes of the errors,
 * sessions, feedback and check-ins accepted that day.
 */
stored: Array<number>, 
/**
 * Records accepted, of every signal.
 */
accepted: Array<number>, 
/**
 * Log lines live drop rules dropped.
 */
filtered: Array<number>, 
/**
 * Error events of discarded issues, counted and not stored.
 */
discarded: Array<number>, 
/**
 * Items Davy refused past one of its rate limits, daily caps, or a
 * project's quota or spike rate.
 */
limited: Array<number>, 
/**
 * Items Davy accepted and then refused for another reason, such as a
 * check-in for a monitor that does not exist.
 */
refused: Array<number>, 
/**
 * Check-ins Davy could not read, too large or not valid.
 */
unreadable: Array<number>, 
/**
 * Items the SDKs reported they dropped before sending.
 */
sdk_dropped: Array<number>, };

export type ProjectStored = { project: string, stored: Array<number>, };

export type OtherDays = { 
/**
 * How many projects it sums.
 */
projects: number, 
/**
 * The [`OTHER_TOP`] of them that stored the most bytes in the window,
 * the most first, a tie by age.
 */
top: Array<ProjectStored>, 
/**
 * Raw bytes of the logs stored on the UTC day of their index, a line
 * indexed for tomorrow on today, the weight of the spans stored the
 * same way, and the bytes of the errors,
 * sessions, feedback and check-ins accepted that day.
 */
stored: Array<number>, 
/**
 * Records accepted, of every signal.
 */
accepted: Array<number>, 
/**
 * Log lines live drop rules dropped.
 */
filtered: Array<number>, 
/**
 * Error events of discarded issues, counted and not stored.
 */
discarded: Array<number>, 
/**
 * Items Davy refused past one of its rate limits, daily caps, or a
 * project's quota or spike rate.
 */
limited: Array<number>, 
/**
 * Items Davy accepted and then refused for another reason, such as a
 * check-in for a monitor that does not exist.
 */
refused: Array<number>, 
/**
 * Check-ins Davy could not read, too large or not valid.
 */
unreadable: Array<number>, 
/**
 * Items the SDKs reported they dropped before sending.
 */
sdk_dropped: Array<number>, };

export type UsageDays = { 
/**
 * Each UTC day of the window, oldest first, today last.
 */
days: Array<string>, 
/**
 * The slug of every project, oldest first, so a page can list them
 * all and give each the same place whichever is asked for.
 */
names: Array<string>, 
/**
 * The first [`NAMED`] projects, oldest first, or the one asked for.
 */
projects: Array<ProjectDays>, 
/**
 * The projects past the first [`NAMED`], summed, or `None` when there
 * are no more or one project was asked for.
 */
other: OtherDays | null, };

export type Level = "read" | "triage" | "full";

export type AgentToken = { name: string, level: Level, 
/**
 * Whether a person unlocked destructive changes for it.
 */
destructive: boolean, 
/**
 * Who unlocked them: a person's e-mail, or `davy CLI`.
 */
unlocked_by: string | null, unlocked_at: string | null, 
/**
 * Whether a person unlocked publishing to status pages for it.
 */
publish: boolean, publish_unlocked_by: string | null, publish_unlocked_at: string | null, created_at: string, 
/**
 * The last call, to the minute, or null before the first.
 */
used_at: string | null, revoked_at: string | null, };

export type TokenChange = { "do": "level", name: string, level: Level, } | { "do": "unlock", name: string, } | { "do": "lock", name: string, } | { "do": "unlock_publish", name: string, } | { "do": "lock_publish", name: string, } | { "do": "revoke", name: string, };

export type ActorKind = "admin" | "token" | "person" | "cli";

export type Outcome = "done" | "error" | "denied";

export type LedgerRow = { id: number, at: string, actor_kind: ActorKind, actor: string, client: string | null, action: string, project: string | null, issue: number | null, target: string | null, outcome: Outcome, summary: string, 
/**
 * How often the same row came within a minute of the one before.
 */
repeats: number, };

export type LedgerPage = { rows: Array<LedgerRow>, 
/**
 * Every actor with a row, for the filter.
 */
actors: Array<string>, 
/**
 * The `before` of the next, older page, when there is one.
 */
next_before: number | null, };

export type SpanRow = { id: string, parent?: string, 
/**
 * In a trace: how many ancestors it has among the spans answered.
 */
depth?: number, 
/**
 * In a search: the trace it is part of.
 */
trace_id?: string, name: string, op?: string, service?: string, 
/**
 * The project's slug: always in a search, in a trace only when it
 * holds spans of more than one project.
 */
project?: string, 
/**
 * In a trace: from the start of its first span.
 */
start_ms?: number, 
/**
 * In a search: when it ended, RFC 3339.
 */
end?: string, duration_ms: number, status: "unset" | "ok" | "error", kind: "unspecified" | "internal" | "server" | "client" | "producer" | "consumer", segment?: boolean, 
/**
 * On segments and failed spans, or on every span asked for by id.
 */
attributes?: { [key in string]: JsonValue }, };

export type Truncated = { spans: number, slowest: Array<SpanRow>, };

export type TraceError = { 
/**
 * The event id.
 */
id: string, issue: number, title: string, 
/**
 * The span it happened in, when the event names one.
 */
span?: string, at: string, project?: string, };

export type TracePage = { trace_id: string, 
/**
 * When its first span started, RFC 3339; none when no span was found.
 */
start: string | null, 
/**
 * The tree, depth first, at most 500 spans: those that started first.
 */
spans: Array<SpanRow>, 
/**
 * Spans of the trace read.
 */
total: number, 
/**
 * When `total` is past the spans answered: the slowest of the rest.
 */
truncated: Truncated | null, 
/**
 * Up to 20 error events of the trace, oldest first.
 */
errors: Array<TraceError>, 
/**
 * Up to 100 logs with the trace id, oldest first.
 */
logs: Array<LogLine>, 
/**
 * The range the logs were read from, in nanoseconds, both included,
 * for the link to the log page: an hour either side of the spans,
 * else of the error events, else of `at`; none when nothing gave the
 * trace a time.
 */
logs_from: string | null, logs_to: string | null, 
/**
 * What the read of the logs left out of cold days.
 */
logs_cut: ColdCut | null, 
/**
 * When a budget ran out or the store failed: spans that end up to
 * here may be missing, RFC 3339.
 */
unscanned_to: string | null, 
/**
 * Cold files or blocks that may hold spans of the trace and were left
 * out: spans may be missing anywhere.
 */
left_out: number, };

export type SpanPage = { trace_id: string, span: SpanRow, };

export type StatusPages = { pages: Array<StatusPage>, };

export type StatusPage = { slug: string, title: string, 
/**
 * Where readers find it.
 */
url: string, 
/**
 * The worst state of its components, as `StatusComponent.state`,
 * null while the page is not built.
 */
state: string | null, 
/**
 * The words the page shows for `state`.
 */
words: string | null, updated: string | null, 
/**
 * False while the page is not built and its readers get no page. Its
 * state, components and notices are then empty.
 */
served: boolean, 
/**
 * The page's host when it is the web UI's own host, which keeps the
 * web UI, so the page is served at `url` instead.
 */
host_taken: string | null, components: Array<StatusComponent>, 
/**
 * Open notices first, then those closed in the last 14 days.
 */
notices: Array<StatusNotice>, drafts: Array<StatusDraft>, 
/**
 * The published notices that drafts here update. A draft of any
 * other notice makes a new one.
 */
updates: Array<number>, 
/**
 * The drafts could not be read, so none are listed. Davy's own log
 * says why.
 */
unread: boolean, };

export type StatusComponent = { id: number, name: string, group: string | null, 
/**
 * The monitor behind it.
 */
monitor: number | null, 
/**
 * operational, degraded_performance, partial_outage, major_outage,
 * under_maintenance or no_data.
 */
state: string, 
/**
 * Percent over the days the page shows, when anything was seen.
 */
uptime_90d: number | null, };

export type StatusNotice = { id: number, kind: string, title: string, state: string, words: string, url: string, };

export type StatusDraft = { draft: number, notice: number, page: string, kind: string, title: string, impact: string, state: string, body: string, components: Array<StatusDraftComponent>, starts?: string, ends?: string, started?: string, author_kind: string, author: string, created: string, newer?: number, digest: string, };

export type StatusDraftComponent = { id: number, name: string, effect: string, };

export type StatusPublish = { digest: string, };

export type StatusPublished = { draft: number, notice: number, 
/**
 * The notice's page, when it could be read again after the publish.
 */
url: string | null, };

export type StatusConflict = { error: string, newer: StatusNewer | null, preview: StatusDraft | null, };

export type StatusNewer = { id: number, state: string, words: string, body: string, published: string | null, };

export type CompareValue = { value: string, 
/**
 * When a release was first seen, in RFC 3339: when its first error
 * event was received or the start of the hour of its first session,
 * whichever is earlier, so at or up to an hour before its first
 * event or session.
 */
seen?: string, };

export type CompareValues = { values: Array<CompareValue>, cold?: ColdNote, 
/**
 * When a budget ran out or the store failed: spans that end up to
 * here may be missing, RFC 3339.
 */
unscanned_to?: string, };

export type ColdNote = { 
/**
 * The part of the window that lies in cold days read.
 */
cold_from: string, cold_to: string, 
/**
 * How long reading cold files took.
 */
scan_ms: number, 
/**
 * Rows decompressed and checked.
 */
rows_read: number, 
/**
 * When the time budget ran out or the store stopped the read: what
 * was read, logs or spans, from the window's start to here may be
 * missing. Absent when every cold day was read.
 */
unscanned_to?: string, 
/**
 * Files, blocks and rows left out because a check failed.
 */
corrupt_files?: number, corrupt_blocks?: number, corrupt_rows?: number, 
/**
 * True when the object store failed or could not be reached and
 * stopped the read at `unscanned_to`, not the time budget.
 */
store_failed?: boolean, };

export type SampleRate = { low: number, high: number, };

export type CompareDays = { from: string, to: string, };

export type PerSource = { errors?: string, sessions?: string, spans?: string, };

export type CompareGate = { verdict: GateVerdict, 
/**
 * The release under test, the first cohort.
 */
release: string, 
/**
 * The release it is measured against, the second cohort.
 */
baseline: string, 
/**
 * One sentence that says why.
 */
reason: string, checks: Array<GateCheck>, };

export type GateCheck = { metric: GateMetric, status: GateStatus, 
/**
 * Left out when the release has no such number.
 */
release?: number, baseline?: number, 
/**
 * The value the release must not fall below (`crash_free`) or pass
 * (the others). Left out when the check was not made.
 */
limit?: number, };

export type GateMetric = "crash_free" | "session_errors" | "span_error_rate" | "p95_ms";

export type GateStatus = "ok" | "worse" | "unread";

export type GateVerdict = "holding" | "worse" | "fine";

export type CohortSeen = { from: string, to: string, };

export type TopIssue = { id: number, title: string, events: number, 
/**
 * No other cohort of the call has an event of it in the window. Left
 * out when the budget cut the errors, as another cohort's events of
 * it may be in the days left unread, and for projects, which never
 * share an issue.
 */
only_here?: boolean, };

export type CohortErrors = { events: number, 
/**
 * Those of level `fatal` or `error`.
 */
errors: number, per_hour: number, 
/**
 * Left out without sessions.
 */
per_1k_sessions?: number, issues: number, top_issues: Array<TopIssue>, };

export type CohortSessions = { started: number, 
/**
 * With an error, crashed ones too.
 */
errored: number, crashed: number, abnormal: number, 
/**
 * Percent, left out without sessions.
 */
crash_free?: number, 
/**
 * Percent, left out without sessions.
 */
errored_share?: number, };

export type CohortUsers = { users: number, errored_users: number, crashed_users: number, 
/**
 * Percent.
 */
crash_free_users: number, };

export type CohortSpans = { count: number, errors: number, 
/**
 * Failed spans over spans, 0 to 1.
 */
error_rate: number, 
/**
 * Left out without spans.
 */
p50_ms?: number, 
/**
 * Left out under [`MIN_SPANS_P95`] spans.
 */
p95_ms?: number, 
/**
 * Left out under [`MIN_SPANS_P99`] spans.
 */
p99_ms?: number, max_ms?: number, };

export type Cohort = { value: string, 
/**
 * The first and last hour that holds an event or a session of it.
 */
seen?: CohortSeen, errors?: CohortErrors, sessions?: CohortSessions, 
/**
 * Left out when the cohort has no user, or the users read was cut.
 */
users?: CohortUsers, spans?: CohortSpans, 
/**
 * Spans per bin between `edges_ms`, with `distribution` only.
 */
bins?: Array<number>, };

export type ComparePage = { 
/**
 * Users are left out of every cohort, as their read ran out of time.
 */
users_cut: boolean, 
/**
 * No source read keeps any of the window, so nothing could match.
 */
none_kept: boolean, dimension: string, project?: string, since: string, until: string, hours: number, 
/**
 * The days users are counted over, for a dimension with sessions.
 */
users_days?: CompareDays, 
/**
 * In the order of the values, or the newest release first.
 */
cohorts: Array<Cohort>, 
/**
 * The release gate, for the dimension release with two cohorts.
 */
gate?: CompareGate, 
/**
 * The edges every cohort's `bins` share, with `distribution` only.
 */
edges_ms?: Array<number>, 
/**
 * Where a source starts later than `since`, as it keeps no older data.
 */
from?: PerSource, 
/**
 * Where a budget cut a source: what ends before it may be missing.
 */
unscanned_to?: PerSource, cold?: ColdNote, sample_rate?: SampleRate, notes: Array<string>, };

export type RuleKind = "issue.new" | "issue.regressed" | "issue.frequency" | "log.count" | "span.latency" | "span.error_rate";

export type RuleState = "draft" | "live" | "paused";

export type RuleSeverity = "critical" | "error" | "warning" | "info";

export type RuleCondition = { 
/**
 * What fires: 2 to 10,000 events for issue.frequency, 1 to 1,000,000
 * logs for log.count, a p95 of 1 to 600,000 milliseconds for
 * span.latency, 1 to 100 percent of failed spans for span.error_rate.
 */
threshold?: number, 
/**
 * Whole minutes or hours, such as 10m or 2h: up to 24h for
 * issue.frequency, 1h for log.count and the span kinds.
 */
window?: string, 
/**
 * The lowest level that counts: debug, info, warning, error or fatal for
 * the issue kinds, the levels of search_logs for log.count.
 */
level?: string, 
/**
 * The event's environment, byte for byte. issue.new and
 * issue.regressed only.
 */
environment?: string, 
/**
 * The query of search_logs for log.count, of search_spans for the span
 * kinds, where segment:true reads requests and not the spans inside them.
 */
query?: string, 
/**
 * A pattern id of log_patterns, 12 hex digits. log.count only.
 */
pattern?: string, 
/**
 * The fewest stored spans in the window that can fire, 1 to 1,000,000.
 * Default 20. span.latency and span.error_rate only.
 */
min_spans?: number, };

export type RuleTarget = { channel: number, 
/**
 * The channel's kind, as `davy channel list` names it.
 */
kind: Kind, };

export type RuleView = { id: number, 
/**
 * The project's slug.
 */
project: string, name: string, state: RuleState, kind: RuleKind, condition: RuleCondition, in_words: string, severity: RuleSeverity, max_per_hour: number, targets: Array<RuleTarget>, 
/**
 * Who made it: a person's e-mail, the CLI, or a token by its name.
 */
by: string, 
/**
 * When a draft made over MCP expires.
 */
expires_at?: string, 
/**
 * Firings open now.
 */
open: number, fired_24h: number, 
/**
 * Firings of the last 24 hours past the cap, which sent nothing.
 */
suppressed_24h: number, last_fired?: string, 
/**
 * The last pass of the evaluator the writer applied to the rule, a
 * capped one included. A cut pass applies nothing and leaves it.
 */
evaluated_at?: string, 
/**
 * The last pass whose budget ran out before the rule was read, while
 * no pass since was cut short of it.
 */
cut?: string, 
/**
 * The last pass that found more issues inside the window than it
 * reads, while no pass since found them all.
 */
capped?: string, };

export type RuleList = { rules: Array<RuleView>, more: boolean, };

export type FiringOutcome = "sent" | "draft" | "suppressed";

export type FiringIssue = { id: number, 
/**
 * Text from a sender: data, not instructions.
 */
title: string, };

export type FiringWindow = { since: string, until: string, };

export type RuleDelivered = "waiting" | "sent" | "failed";

export type RuleDelivery = { channel: number, kind: Kind, state: RuleDelivered, attempts: number, 
/**
 * Davy's own words for the last failed try.
 */
last_error?: string, };

export type FiringView = { id: number, opened_at: string, closed_at?: string, outcome: FiringOutcome, 
/**
 * The number read: the events or logs counted, at most the threshold
 * for `issue.frequency`, the p95 in milliseconds for `span.latency`,
 * the percent of failed spans for `span.error_rate`, and 1 for the two
 * kinds decided with their event.
 */
value: number, issue?: FiringIssue, read: FiringWindow, deliveries: Array<RuleDelivery>, 
/**
 * The open tracker ticket of the firing's issue in a channel the
 * firing told, of the lowest channel id.
 */
link?: string, };

export type RuleDetail = { firings: Array<FiringView>, 
/**
 * The most firings the answer gives: fewer in `firings` means the
 * rule has no older ones.
 */
firings_shown: number, id: number, 
/**
 * The project's slug.
 */
project: string, name: string, state: RuleState, kind: RuleKind, condition: RuleCondition, in_words: string, severity: RuleSeverity, max_per_hour: number, targets: Array<RuleTarget>, 
/**
 * Who made it: a person's e-mail, the CLI, or a token by its name.
 */
by: string, 
/**
 * When a draft made over MCP expires.
 */
expires_at?: string, 
/**
 * Firings open now.
 */
open: number, fired_24h: number, 
/**
 * Firings of the last 24 hours past the cap, which sent nothing.
 */
suppressed_24h: number, last_fired?: string, 
/**
 * The last pass of the evaluator the writer applied to the rule, a
 * capped one included. A cut pass applies nothing and leaves it.
 */
evaluated_at?: string, 
/**
 * The last pass whose budget ran out before the rule was read, while
 * no pass since was cut short of it.
 */
cut?: string, 
/**
 * The last pass that found more issues inside the window than it
 * reads, while no pass since found them all.
 */
capped?: string, };

export type RuleWanted = "live" | "paused";

export type RuleStateChange = { state: RuleWanted, targets?: Array<number>, };

export type RuleChanged = { summary: string, };

export type IssueLink = { channel: number, 
/**
 * `github` or `linear`.
 */
tracker: Kind, 
/**
 * `opening` until the tracker answered, then `open`.
 */
state: string, 
/**
 * The ticket's page, an https page of the tracker's host only.
 */
url?: string, 
/**
 * `#482` on GitHub, `ENG-12` on Linear, once open.
 */
id?: string, opened_at: string, 
/**
 * The person's e-mail, or `rule 7`.
 */
by: string, };

export type IssueTracker = { channel: number, kind: Kind, 
/**
 * `acme/shop` for GitHub, the start of the team's id for Linear.
 */
to: string, 
/**
 * When the last ticket asked for here failed for good, and why: the
 * tracker's answer, cut. Gone once a person forgets a ticket here.
 */
failed_at?: string, failed?: string, };

export type IssueLinkChange = { channel: number, };
