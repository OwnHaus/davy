<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/davy-mark-dark.svg">
    <img alt="" src="docs/images/davy-mark-light.svg" width="96" height="96">
  </picture>
</p>

<h1 align="center">Davy</h1>

<p align="center">
  Error tracking, traces, logs, uptime and alerts in one self-hosted binary.<br>
  Your existing Sentry SDK and log shippers send to it unchanged.
</p>

<p align="center">
  <a href="https://ownhaus.dev/davy/">Website</a> ·
  <a href="https://ownhaus.dev/docs">Docs</a> ·
  <a href="https://ownhaus.dev/davy/install">Install</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

<p align="center">
  <a href="https://github.com/OwnHaus/davy/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/OwnHaus/davy/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/OwnHaus/davy/releases/latest"><img alt="Latest release" src="https://img.shields.io/badge/release-v0.12.1-orange"></a>
  <a href="LICENSE"><img alt="License AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-blue"></a>
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/issues-dark.png">
  <img alt="The issue list: errors grouped into issues, each with a 24-hour strip of events, and an inspector with the latest stack trace." src="docs/images/issues-light.png">
</picture>

Davy replaces Sentry and Better Stack for a team that wants to run its own. It is one Rust binary of about 50 MB, with SQLite and Tantivy inside. There is no database server, queue or cache to run next to it. Apps switch by changing the DSN or the log token, not their code. Coding agents read errors, traces and logs and mark issues fixed over MCP.

## What it does

- **Errors.** Takes what the official Sentry SDKs send, groups it into issues and reopens an issue when it comes back in the release that fixed it or a newer one. Minified browser stacks turn back into source through maps uploaded with `sentry-cli`. What users write in the SDK's feedback widget shows up on the issue, and the SDK's client reports say what it dropped before sending. Release health counts the sessions the SDKs send, so crash-free sessions and users show per release.
- **Logs.** Takes logs from Logtail shippers (pino, Vector, Fluent Bit), OpenTelemetry, Vercel Log Drains and Sentry's logger, with full-text search, a histogram and live tail. Logs next to an error show up on the error.
- **Traces.** Takes the spans the Sentry SDKs send with a sample rate and what OpenTelemetry trace exporters send, links them to the errors and logs of the same request, and shows each trace as a waterfall. An agent sees which call threw and which one was slow.
- **Uptime.** HTTP checks with any method, headers, body, expected statuses and keyword, TCP checks with or without TLS, DNS checks, and heartbeats for cron jobs, which also take the cron check-ins of the Sentry SDKs (`Sentry.withMonitor`) with their crontab schedule and time zone. A warning before a certificate or a domain expires. Maintenance windows hold the alerts of a planned restart and send the ones that outlast it.
- **Alerts.** A notice when an issue is new or regressed, when a monitor goes down or comes back and before a certificate or domain expires, never on every event. Alert rules add conditions of your own: an issue that floods, logs that match a query too often, slow or failing requests, new issues of one level, with a cap per hour and a resolve when it is over. To webhooks (signed), Slack, e-mail, Microsoft Teams and PagerDuty, and a rule opens one GitHub or Linear issue per Davy issue.
- **Comparing.** Two to six releases, environments, projects, services or span attribute values side by side over one window: error events per hour and per 1,000 sessions, the issues only one of them has, crash-free sessions and users, and the median, p95 and p99 of the entry spans with their spread. An agent asks whether a release made things worse, a person opens Compare in the web UI or from the releases of an issue, and `davy compare` prints the same numbers.
- **Status pages.** A public page over chosen monitors with 90 days of history, incidents and maintenance, JSON and an Atom feed, on a host of its own if you like. Agents draft notices; a person publishes them.
- **Agents.** An MCP server with thirty-one tools: `schema`, `sql`, `search_logs`, `count_logs`, `log_patterns`, `get_trace`, `search_spans`, `span_stats`, `release_health`, `compare_cohorts`, `issue_context`, `mark_fixed`, `monitors`, `submit_feedback`, `connect_project`, `project_status`, `set_retention`, `usage`, `drop_rules`, `drop_rule_shadow`, `drop_rule_remove`, `drop_rule_live`, `ledger`, `status_pages`, `status_draft`, `status_publish`, `status_discard`, `rules`, `rule_test`, `rule_draft` and `rule_remove`. Each agent gets a token of its own with a level, and the ledger records what each one changed. Every operator step is also a CLI command with `--json`.
- **Web UI.** Triage issues from the keyboard, read stack traces and breadcrumbs, follow a trace, search logs, compare releases side by side. Light and dark.

## Quick start

### Docker

```sh
docker volume create davy
docker run --rm -v davy:/data ghcr.io/ownhaus/davy \
  setup --data /data --public-url http://127.0.0.1:8000 --listen 0.0.0.0:8000
docker run -d --name davy --restart unless-stopped \
  -p 127.0.0.1:8000:8000 -v davy:/data ghcr.io/ownhaus/davy serve --data /data

docker exec davy /davy project create my-app --data /data      # prints the DSN
docker exec davy /davy user add you@example.com --data /data   # prints a sign-in link
```

Open the link, set a password, and put the DSN into `Sentry.init({ dsn })`. The UI is at http://127.0.0.1:8000/ui/. [docs/docker.md](docs/docker.md) adds TLS, MCP, backups and upgrades.

### Binary

Builds for Linux (static, x86_64 and aarch64) and macOS (Apple silicon and Intel) are on the [releases page](https://github.com/OwnHaus/davy/releases/latest). On a Mac with Apple silicon:

```sh
FILE=davy-aarch64-apple-darwin
curl -fsSLO "https://github.com/OwnHaus/davy/releases/latest/download/$FILE"
curl -fsSLO "https://github.com/OwnHaus/davy/releases/latest/download/SHA256SUMS"
grep " $FILE\$" SHA256SUMS | shasum -a 256 -c -   # on Linux: sha256sum -c -
install -m 755 "$FILE" ./davy

./davy setup --data ./data --public-url http://127.0.0.1:8000
./davy serve --data ./data &
./davy project create my-app --data ./data
./davy user add you@example.com --data ./data
```

### With a coding agent

For a server with systemd and TLS, or a Mac that keeps Davy running, give your agent this prompt in the app's repository:

```text
Install Davy on this machine and connect this app to it.
Follow docs/install.md in https://github.com/OwnHaus/davy from top to bottom.
```

The agent asks for the public URL and, optionally, an SMTP server. It installs and checks the binary, sets up the service and TLS, connects the SDK in your app and adds MCP for itself. `davy doctor` tells it what is still wrong and the command that fixes it. CI follows the same page in Debian with systemd, every step but the download.

## Connect your app

Run `davy connect my-app --data /var/lib/davy --sdk node` for JSON with the DSN, SDK setup and a test-event command. Add `--local` for an app on the Davy host. [The agent flow](docs/connect/agents.md#connect-a-new-app) verifies delivery over MCP.

| What you have | What changes | Guide |
| --- | --- | --- |
| `@sentry/node` | the DSN | [Node](docs/connect/node.md) |
| `@sentry/browser` | the DSN, plus `sentry-cli` for source maps | [Browser](docs/connect/browser.md) |
| `sentry-sdk` for Python | the DSN | [Python](docs/connect/python.md) |
| `sentry-android` | the DSN, with an unminified build | [Android](docs/connect/android.md) |
| `sentry` for Rust | the DSN | [Rust](docs/connect/rust.md) |
| `Sentry.AspNetCore` | the DSN | [.NET](docs/connect/dotnet.md) |
| `sentry-go` | the DSN | [Go](docs/connect/go.md) |
| pino, Vector, Fluent Bit or another Logtail shipper | the endpoint and source token | [Logtail](docs/connect/logtail.md) |
| an OpenTelemetry log or trace exporter | two environment variables | [OpenTelemetry](docs/connect/opentelemetry.md) |
| a Vercel Log Drain | the endpoint and a custom header | [Vercel](docs/connect/vercel.md) |
| Claude Code, Codex or Cursor | one MCP config from `davy mcp-config` | [Agents](docs/connect/agents.md) |

The tests run the real `@sentry/node` 7 and 10, `@logtail/pino`, the OpenTelemetry exporters, `sentry-cli` and an MCP client against the release binary. The spans of sentry-python 3 are tested from a capture of the real SDK; its errors and the Go SDK speak the same protocol and are not in the tests yet.

## A look around

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/issue-dark.png">
  <img alt="An issue: the stack trace with source lines, breadcrumbs, context and the logs around the error." src="docs/images/issue-light.png">
</picture>

An issue shows the stack trace with source, the breadcrumbs, tags and context of each event, and the logs written around it.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/logs-dark.png">
  <img alt="Log search: a histogram of the matches over 24 hours above a list of log lines with levels and services." src="docs/images/logs-light.png">
</picture>

Log search takes the same query as `davy logs`. Drag across the histogram to zoom, open a row to see every attribute.

## For coding agents

`davy mcp-config --client claude-code` (or `codex`, `cursor`) prints the config. The agent then gets:

- `issue_context`: the stack with source lines, breadcrumbs, releases, the logs around the error, the trace it happened in and what users wrote about it, in one call.
- `sql`: one read-only SQLite query, with `schema` to see the tables.
- `search_logs`: the log search the UI uses. A bare word such as a request ID matches the message and every attribute value.
- `count_logs`: how many logs match per time bucket, with the filters of `search_logs`, to see how often something happens and since when. With `by` it lists the levels, services, patterns, projects or attribute values with the most logs, such as the status codes a route answered.
- `log_patterns`: what fills the logs. The line shapes with the most bytes in a window, each with an example, its share and its levels and services. Its id filters `search_logs` and `count_logs`.
- `get_trace`, `search_spans` and `span_stats`: one trace as a tree, spans by what they did, and counts and durations per group, as [Traces](#traces) shows.
- `connect_project`: existing project DSN, SDK setup and a test-event command; creating projects requires local `davy connect`.
- `project_status`: event and issue counts and last event, log and span times to confirm ingest, and how long the project keeps its logs, errors and spans.
- `set_retention`: how many days a project keeps its logs, errors and spans. Errors are kept 100 years, logs and spans 30 days unless a project or `davy serve` says otherwise.
- `usage`: what each project stores, how fast the logs and spans grow and when the disk fills, with a what-if for another retention or log volume. `davy usage` prints the same in a terminal.
- `release_health`: crash-free sessions and users per release, from the sessions the SDKs send, to tell whether a new release crashes more than the one before.
- `compare_cohorts`: two to six releases, environments, projects, services or span attribute values side by side, as [Comparing releases](#comparing-releases) shows.
- `mark_fixed`: resolves an issue in a release. It reopens only if the error comes back in that release or a newer one, not from older ones still running.
- `submit_feedback`: tells whoever runs Davy that a tool was missing or wrong. Davy sends it nowhere else.
- `ledger`: what agents and people changed through Davy, newest first, with who asked and how it ended.
- `status_pages`, `status_draft`, `status_publish` and `status_discard`: read the status pages, draft an incident, update or maintenance, and publish a draft once a person unlocked the token for it. A person can publish any draft from the web UI or `davy status publish`.
- `rules`, `rule_test`, `rule_draft` and `rule_remove`: read alert rules and why each fired, try a condition on the data as it is now, stage a draft that records what it would send and sends nothing, and remove a draft of its own. A person makes a draft live, as [Alert rules](#alert-rules) shows.

The same is in the CLI:

```sh
davy issues --data ./data
davy context 12 --data ./data
davy logs --data ./data --project my-app --since 1h --level warn 'timeout AND attributes.provider:acme'
davy logs --data ./data --since 30d --count timeout
davy logs --data ./data --since 1h --level error --count --by attributes.res.statusCode
davy resolve 12 --data ./data --release 1.4.0
```

## Traces

Spans show what a request did before it failed: which calls it made, which one was slow and which one threw. Davy takes them from the SDKs that already send it errors, with the same DSN.

- **Sentry SDKs.** Set `tracesSampleRate` in `Sentry.init` (`traces_sample_rate` in Python), such as `1` to send every trace or `0.1` for a tenth. Transactions and the v2 span stream (`traceLifecycle: 'stream'` in JavaScript, the default of sentry-python 3) both work.
- **OpenTelemetry.** Point the trace exporter at Davy with the key of the project's DSN:

  ```sh
  export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://davy.example.com/v1/traces
  export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer $DAVY_LOG_KEY"
  ```

An error event and the log lines written during a request carry its trace id, so `issue_context` gives the trace of the latest event: the root span, the span that threw with the path down to it, and the slowest spans. The web UI shows a waterfall of each trace, linked from an event and from a log line.

Over MCP, an agent gets three more tools:

- `get_trace`: one trace as a tree, with its error events and log lines, or one span with every attribute.
- `search_spans`: spans by text, service, name, status, duration and time, newest or slowest first.
- `span_stats`: span counts, error rates and durations per name, service, op, project, release, environment or attribute, to see which call got slow and since when.

The same is in the CLI:

```sh
davy trace 4bf92f3577b34da6a3ce929d0e0e4736 --data ./data
davy traces --data ./data --project my-app --status error --since 1h --order slowest
davy traces --data ./data --stats --by name --since 24h
davy traces 'release:"my-app@1.5.0" AND status:error' --data ./data --stats --by name
davy project traces my-app --data ./data --keep 0.1
```

A span query takes `release:` and `environment:` as it takes `service:`: a span's `sentry.release` and `sentry.environment` as a whole value in exact case, so `release:"1.5"` finds no `1.5.0`. OpenTelemetry spans get them from the resource's `service.version` and `deployment.environment.name`. `by: release` and `by: environment` group by them, the same as `attributes.sentry.release` and `attributes.sentry.environment`. Spans keep both in fields of their own, so these filters and groups, and comparisons of releases and environments, read no stored span; a day of spans begun by an older Davy, or one with more than 10,000 distinct releases or environments, answers the same, slower, until it turns cold.

Spans are kept 30 days unless `davy serve --trace-retention-days` or `davy project retention --traces` says otherwise, and a project stores at most 5,000,000 a UTC day unless `--span-quota-default` or `davy project quota --spans` says otherwise. They have their own writer, memory and disk floor, so a flood of spans never costs an error or a log line. While the data volume has less free space than 5% of its size, at least 1 GiB and at most 10 GiB, the server refuses new spans with `429` until 1% more, at most 2 GiB, is free; errors and logs go on, and `davy doctor` warns. `davy usage` shows what they take and adds them to the forecast of when the disk fills.

## Comparing releases

Did the release make things worse, and is one region slower than another? `compare_cohorts` answers both in one call. It takes a dimension, `release`, `environment`, `project`, `service` or a span attribute such as `attributes.resource.cloud.region`, and 2 to 6 of its values, each one cohort, over one window of whole hours, 7 days unless `since` and `until` say otherwise. Leave the values out of `release` to compare the project's two newest releases.

Each cohort gets its error events per hour and per 1,000 sessions, its issues with those seen only in it, its crash-free sessions and users, and the median, p95 and p99 of its entry spans, with the spans per latency bin on request. `service` and span attributes read spans only, as errors and sessions carry neither. Counts are of what Davy stores, never scaled, percentiles are within 1%, and the answer says where retention or a time budget left part of the window out.

The same is in the CLI, as a table or with `--json` the tool's answer:

```sh
davy compare release --project my-app --data ./data
davy compare environment production staging --project my-app --since 24h --data ./data
davy compare attributes.resource.cloud.region eu-central-1 us-east-1 --project my-app --data ./data
```

Two releases also get a gate: a verdict of `holding`, `worse` or `fine` with the four checks behind it (crash-free sessions, errors per 1,000 sessions, failed spans and p95 latency against limits set from the release before). A release is `worse` when any check is over its limit and `holding` when there is too little data to judge. It is in the tool's answer as `gate`, so an agent can decide whether to roll back.

In the web UI, Compare shows that verdict above a card per cohort side by side, each with the change of every number against the first and a small histogram of its durations. An issue seen in more than one release links "Compare these releases" with its two newest.

## Alert rules

A rule is a condition on one project's issues, logs or spans, the channels it tells and how many notices it may send in an hour. Nothing sends until a person adds a channel and makes a rule live: a server without rules sends what it sent before, and a draft only records what it would have sent.

```sh
davy channel add webhook https://hooks.example.com/davy --project shop --data ./data
davy rule add --project shop --name 'checkout flood' --when issue.frequency --threshold 100 --window 10m --to 1 --data ./data
davy rule add --project shop --name 'payment errors' --when log.count --query 'payment AND "card declined"' --threshold 50 --window 5m --severity critical --to 2 --data ./data
davy rule add --project shop --name 'failed requests' --when span.error_rate --query segment:true --threshold 5 --window 10m --to 1 --data ./data
davy rule add --project shop --name 'new fatal' --when issue.new --level fatal --to 3 --data ./data
davy rule test 1 --data ./data
davy rule show 1 --data ./data
```

`issue.new` and `issue.regressed` fire with the event that opens or reopens an issue. `issue.frequency`, `log.count`, `span.latency` and `span.error_rate` are read once a minute, fire once per issue or rule while the condition holds, and send `rule.resolved` once the number has stayed under the threshold for the window, 5 minutes at least, or the issue was resolved. `span.latency` takes its threshold in milliseconds and compares the p95 of the matching spans with it, `span.error_rate` takes a percent of them that failed; both take a query as `davy traces` does, where `segment:true` means requests, and count only once 20 spans matched, or as many as `--min-spans` says. `davy rule test` shows what a rule would read now, before it sends anything. A rule sends 20 notices an hour at most unless `--max-per-hour` says otherwise. `davy rule pause`, `resume` and `remove` change it later, and the Rules page shows each rule with its firings and what became of every notice.

An agent tries a condition with `rule_test` and stages it with `rule_draft`. A draft sends nothing, and one made over MCP expires after 14 days. It prints the command a person runs to make it live, `davy rule live 7 --to 1`, which shows the rule and its channels and asks first; the Rules page has the same button. No tool names a channel or makes a rule live.

A channel that should hear of issues through rules only, and no longer of every new issue, is set with `davy channel issues 1 rules`.

Each new kind of channel needs a credential with the least it can be given:

- **Microsoft Teams.** A workflow made from the Teams template "Send webhook alerts to a channel", then `davy channel add teams URL --project shop`. The URL is the credential: keep it as you keep a key.
- **PagerDuty.** An Events API v2 integration on one service, then `davy channel add pagerduty --key-file KEY --project shop`, with `--region eu` for a service in the EU region. A rule's severity becomes the incident's, and its resolve closes the incident. Monitors page there too.
- **GitHub.** A fine-grained token for the one repository with the repository permission Issues, read and write, then `davy channel add github OWNER/REPO --key-file TOKEN --project shop`, with `--label NAME` for labels. A rule opens one issue per Davy issue, never closes one, and the Davy issue links it.
- **Linear.** A personal API key that can read and create issues, limited to the team where Linear allows it, then `davy channel add linear TEAM_UUID --key-file KEY --project shop`.

`--key-file -` reads the key from standard input. `davy channel test ID` proves a channel: PagerDuty opens and resolves one test incident, and GitHub and Linear only read, so a test opens nothing. Notices to PagerDuty, GitHub and Linear go to their fixed public hosts only, whatever `--reach` says.

## What it does not do yet

One team per server, no roles. Sign-in through an OpenID Connect provider, but no SAML or SCIM. No profiling, session replay or dashboards, and traces have a waterfall per trace but no service map or span search page. Uptime checks from one place, with no regions, and has no on-call or escalation. Status pages have no e-mail subscribers, and their drafts are written in the CLI or by agents, not the UI. Monitors, channels and projects are created from the CLI, not the UI. The scope of each part is in [docs/design.md](docs/design.md).

## Security

Every release ships with checksums, a CycloneDX SBOM per binary, build provenance and a signed multi-arch image. [RELEASING.md](RELEASING.md) shows how to verify them. Before 0.1.0 the server and the web UI each went through an internal penetration test, followed by two security reads of the fixes. The reports list every finding and what became of it: [server](docs/security/pentest-0.1.0.md), [web UI](docs/security/pentest-ui-0.1.0.md).

Report a vulnerability privately as [SECURITY.md](SECURITY.md) says, never in a public issue.

## Docs

- [Install](docs/install.md), step by step for a server with systemd or a Mac.
- [Docker](docs/docker.md), the image with TLS, backups and upgrades.
- [Design](docs/design.md), what each part does and why.
- [Architecture](docs/architecture.md), how the binary is built inside.
- [Changelog](CHANGELOG.md).
- [llms.txt](llms.txt), the index for agents.

## Contributing

How changes land is in [CONTRIBUTING.md](CONTRIBUTING.md) and how versions ship in [RELEASING.md](RELEASING.md). Build and test:

```sh
scripts/ui && cargo build --release
cargo test
bash e2e/run.sh       # needs Node and pnpm
bash e2e/install.sh   # needs Docker, follows docs/install.md in Debian with systemd
```

## License

[AGPL-3.0](LICENSE).
