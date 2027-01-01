# Security

## Reporting a vulnerability

Report it privately through GitHub's "Report a vulnerability" button on this repository. Do not open a public issue.

- You get a first answer within 3 working days and an assessment within 7.
- A critical or high finding is fixed in a patch release within 30 days of the assessment, others in the next release.
- The fix ships before the details are public. Details go public with the fix, at the latest 90 days after the report, as a GitHub security advisory with a CVE. The reporter is credited unless they ask not to be.

## Supported versions

Before 1.0 only the latest release gets security fixes. See `RELEASING.md`.

## What Davy protects

Davy stores error events, logs and source maps. Ingest scrubs sensitive keys, credential patterns, issuer-prefixed Luhn-valid cards and standalone IP addresses by default. Scrubbing runs before queueing, grouping, storage or indexing. E-mail and personal identity filtering are opt-in. Each project can add sensitive keys, which apply even with the built-in key class off, and the operator can disable individual classes with the CLI. Keys are compared after look-alike letters fold to ASCII. Existing records and admin-uploaded source maps are not rewritten. Pattern filtering cannot recognize arbitrary encodings or natural-language personal information. Davy assumes its operator controls the machine and the data directory. It defends the network side.

What leaves the server to a GitHub or Linear channel, once a person adds one and a rule names it: for each issue that fires the rule, one ticket with the issue's title and culprit, its id, level and release, the project's slug, the rule's name and numbers, a link to the issue in Davy, and for GitHub a marker that is a hash of ids. No stack, event payload, user id or log line goes, and the token or API key goes only to `api.github.com` or `api.linear.app`. The ticket is as visible as the repository or team is, so a public repository makes those fields public. Details are in `docs/design.md` under "Alert rules and integrations".

## Threat model

Every byte that arrives over the network is hostile until a parser accepts it. Davy defends against:

- **Anyone on the internet with an ingest URL.** Ingest keys are public by design, because browser SDKs ship them. A key lets a sender write events and logs into one project and nothing else. Davy caps every body before and after decompression, prices what a body parses into before it parses it, pays for that from one memory budget, answers `429` when the budget or a writer queue is full and never buffers without a bound.
- **Anyone without the admin token.** `/mcp`, the source map upload and `/api/projects/{project}/scrub` need `Authorization: Bearer <token>`. The server keeps only a hash of the token and compares in constant time. Without a token, the upload and scrub routes are not mounted at all, and `/mcp` takes agent tokens alone.
- **An agent with its own token that tries to do more than its level.** An agent token (`davy token add`) reaches `/mcp` alone, and only the tools its level, `read`, `triage` or `full`, allows: the others are not listed, and a call to one is refused with the level it needs. The server keeps only a hash of each agent token, found by one indexed lookup of the hash. No level deletes data but an agent's own: a shorter retention or a live drop rule needs a token of level `full` that a person unlocked in the web UI or with `davy token unlock`, and neither the admin token nor any MCP tool can unlock one. The one deletion a token makes without an unlock is `rule_remove`, which takes only an alert rule draft that same token made over MCP, with the firings that draft recorded; a person's rule, a live rule and another token's draft are refused. A revoked token's next call answers `401`.
- **An agent that wants to send notices.** Alert rules are on in every server, and none sends until a person acts. `rule_draft` stores a draft, which records what it would send and sends nothing, takes no channel, and expires after 14 days; tokens hold at most 10 drafts per project, apart from a person's 50 rules. Only a person makes a rule live and names its channels, with `davy rule live` or on the Rules page, each with a ledger row, and only a person adds a channel. `rule_test` reads within the evaluator's time budget, two at a time per server. Each live rule sends at most its cap an hour, 100 at most, and a rule adds notices but silences none.
- **Credentials of the channels that leave the network.** A PagerDuty integration key, a GitHub token and a Linear API key are read from a file or standard input, never from the command line, and printed nowhere. Each goes only to its vendor's fixed host, `events.pagerduty.com` or its EU host, `api.github.com` or `api.linear.app`, at a public address whatever `--reach` says, and the client follows no redirect, so a key never reaches another host. A Teams workflow's URL is its credential and is treated as a webhook's. `sql` reads `channels.url` and `channels.secret` as `NULL`, and no answer of `rules`, `/ui/api/rules` or the issue page holds a channel's URL, host or credential. Text from ingest goes into a Teams card only where Teams reads no Markdown, and into a GitHub or Linear ticket escaped.
- **An agent with the admin token that tries to see more.** The scrub API only tightens a project's policy. A PUT must name every field, and one that turns a class off or removes an extra key answers `403`. Weakening needs `davy project scrub` and the data directory. Every change is logged with the old and new policy and who made it.
- **A browser page that points at a local Davy.** `/mcp` and `/ui/` accept only known `Host` headers, which stops DNS rebinding. A UI write needs JSON and the exact `Origin` of the public URL, so a page on another site or on another port of the same host cannot send one. Every response forbids sniffing and framing. API responses forbid caching, and UI pages carry a strict content security policy.
- **Anyone who guesses passwords.** Passwords are hashed with Argon2id. A login for an unknown e-mail checks a dummy hash, so it answers like a wrong password. After a failed attempt an e-mail waits 1 second, doubling up to 15 minutes. A password change in an open session counts apart, so failed logins do not lock out a person who is logged in. A new password needs at least 12 characters and may not be one of the 3,000 most common. At most two hashes run at once, and up to 32 more logins wait at most 3 seconds for one before they get `429`. A login body must arrive within 5 seconds, so slow bodies cannot keep others from logging in. The session cookie is `__Host-`, `Secure`, `HttpOnly` and `SameSite=Lax`. The server keeps only a hash of each session and of each welcome link.
- **An agent with the admin token that runs arbitrary SQL.** `query.rs` opens the database read-only behind an SQLite authorizer, and limits rows, text size and run time. Credential columns read as `NULL`, password hashes and session and welcome link hashes among them, so an agent that an event prompt-injects cannot leak them.
- **People who add checks and channels and aim them inward.** With `davy serve --reach public`, HTTP checks, webhooks, Slack and Teams channels connect only to public addresses that are not the host's own, after DNS and on every redirect, so a URL cannot reach the host's loopback, its private networks or a service on one of its own addresses. The default `--reach any` allows every address, for an operator who adds the checks. Other machines with public addresses behind the same firewall need an egress rule (`docs/install.md`).
- **Uploaded files that name paths.** Chunks and builds are stored under names Davy computes (a SHA-1 or a debug ID). Nothing from a request becomes a path.

Out of scope:

- An attacker with a shell on the host or write access to the data directory.
- Denial of service by a sender with a valid key that stays under the caps. A person can bound what one project stores a day with a daily quota (`davy project quota`), which Davy checks before it reads a body, so a key past it costs a lookup in memory, a body drained unread for at most 2 s, and a `429`. Quotas are off by default, and a sender under them can still fill a disk that has no room for them. A spike rate of error events per project, on by default at 4,000 a second with a burst of ten seconds, refuses a key that sends faster, so one project cannot take the store writer from the others; an envelope past it is still read and parsed, so its check-ins are kept. Log records have no spike rate by default: the body budget and the full log queue bound them, and a person can set one with `--spike-logs`. A flood of valid keys of several projects, or one under the rates for a whole day, is still bounded only by the quotas a person set.
- Limits per client address. The login backoff counts per e-mail. Davy reads `X-Forwarded-For` only from the proxies named with `--trusted-proxy`, and only to name the client in its sign-in log lines, so a limit per address belongs in the reverse proxy, on `/ui/api/login`, `/ui/api/welcome` and `/ui/api/oidc/start` above all. Started sign-ins through a provider are capped at 10,000, the oldest pushed out first, and a callback waits in the same queue as password logins. The back-channel logout route takes a form of at most 16 KiB and refuses it with `400` unless it holds a logout token the provider signed. It reads the header of a token before the token waits for anything. A key Davy fetched less than an hour ago is used at once. At most 16 tokens wait for the provider's documents, and at most 4 signatures are checked at once, with 16 more tokens waiting up to 3 seconds for a slot. The rest get `503` with `Retry-After`. Its refusals are logged once per 10 seconds, counted apart from failed sign-ins, and are not in the fail2ban filter, as the caller is the provider's server.
- Access inside the team. Every person with a login sees every project with its DSN and log key, and every event, log, monitor and channel. Every person reads all of it, whatever their level, so add only people who may. With a mapping of roles from the provider (`davy oidc set --role`) a person's level is read, triage or full, and it limits what they change, not what they read. A session keeps the roles of its sign-in: a role removed at the provider keeps the person's level until their session ends, at most 12 hours, unless the provider sends a back-channel logout (`docs/install.md`). A person who holds an agent token's secret acts at that token's level, whatever their own; with `davy oidc set --new-people`, everyone the provider vouches for in the allowed domains gets in.
- Search text kept as history. Davy keeps the log searches run on the web UI's logs page and with the MCP tools `search_logs` and `count_logs` for up to 90 days, query text included, and any agent with the admin token on `/mcp` can read them through `sql`. A person who pastes a secret into a log search leaves it there until the history drops it.
- Keeping a person out by guessing for them. Anyone who knows a person's e-mail can keep them from logging in, for up to 15 minutes at a time. A session already open keeps working.
- Other servers on the same host. A browser sends a cookie to every port of a host, so a server on another port of Davy's host receives the session cookie. Give Davy a host name of its own.
- Guessing log text from the size of compressed answers. The web UI's JSON is gzip, and a list of logs or issues packs text that anyone with an ingest key sent together with the project's other lines. No `/ui/api` answer holds a credential and the session cookie is `HttpOnly` and `SameSite=Lax`, so what is left is guessing log content, by someone who can both ingest and watch the sizes of the operator's TLS traffic.
- Secrets outside the configured scrub classes that the sending app puts into events. The SDK's `beforeSend` remains an additional defense for application-specific data.
- Made-up user feedback and client reports. A browser app's DSN is public, so anyone can send feedback in its name and claim counts of dropped events. Davy keeps at most 1,000 feedback messages and 100 report reasons per project and day, and treats both as what a client said, not as fact.
- Made-up sessions. The same public DSN lets anyone send sessions and lower a release's crash-free rate. Davy counts at most 1,000,000 sessions and 100 release and environment pairs per project, per day and per hour, and `release_health` reports what SDKs claimed.
- Made-up cron check-ins. Anyone with a project's DSN can create monitors in it, open and resolve their incidents and so send alerts. Davy lets check-ins create at most 100 monitors per project, takes 6 results per monitor and minute, and never lets them change a monitor made with `davy monitor add`. Send a job's check-ins to a project whose DSN no browser app holds.

## Running it safely

- Put Davy behind TLS. It speaks plain HTTP. The session cookie is `Secure`, so the web UI needs HTTPS. Chrome and Firefox also keep it on `http://localhost`. Safari may not, so test the UI locally in one of the others or behind HTTPS.
- Add people with `davy user add <email>` and send them the link it prints. The link works once and for 24 hours.
- Generate the admin token with at least 32 random bytes, for example `openssl rand -hex 32`, and pass it through `DAVY_TOKEN`, not the command line.
- Davy creates every file readable only by the user that runs it. Keep the data directory that way, and keep backups of it as private.

## Security program

What runs when. Items marked planned have a milestone in `docs/design.md`.

**On every commit.** `scripts/check` denies `unwrap`, `panic` and silent error drops through clippy, and runs `cargo deny` for RustSec advisories, licenses and crate sources. Each route has a test that a wrong or missing credential is refused, and each cap has a test that a request over it is refused. A change to a trust boundary gets a security read by a second model (`CONTRIBUTING.md`).

**On every push.** CI repeats the gate on a clean runner, with every action pinned to a commit SHA, no stored credentials in the checkout, and `zizmor` checking the workflows. `scripts/check-commits` checks each new commit message.

**Every week.** CI runs the gate against the newest advisories, because a new advisory can hit code that did not change. Dependabot proposes updates for crates, e2e packages and actions.

**At the end of each milestone.** A security review of everything since the last one, by a model that did not write the code, against the threat model above. The first one, of `370e4cd`, produced the rules in the Hardening section of `docs/design.md`. Each finding becomes a fix with a test, or an entry under "Before the cloud launch".

**Before release 0.1.0 (planned).**

- Fuzz targets with `cargo fuzz` for every parser: the envelope, the event, Logtail JSON and msgpack, OTLP logs and traces in protobuf and JSON, the Sentry log, check-in, transaction and span items, crontabs, artifact bundles, source maps, cold log files, server certificates, DNS replies, and RDAP answers and the RDAP bootstrap file. Each runs for at least an hour before the release, and CI runs each for a few minutes every night. A crash becomes a fixture and a unit test.
- An internal penetration test of a running server, against OWASP ASVS 5.0 level 2 and the OWASP API Security Top 10, with a written report. Open findings stay private until fixed. Fixed ones are summarized under Security in the changelog.
- Signed releases with SBOM and build provenance, as described in `RELEASING.md`.

**Before Davy runs as a service for outside users (planned).**

- Every item under "Before the cloud launch" in `docs/design.md` is closed, and tests show that no key, token or agent tool of one tenant reaches another tenant's data.
- An internal penetration test of that service, grey box with source access, by a review agent that did not write the code, against OWASP ASVS 5.0 level 2 and the OWASP API Security Top 10. It covers the router, the control plane, sign-in and tenant isolation, and ends in a written report like the ones in `docs/security/`. Its critical and high findings are fixed before the beta opens. It repeats every year and after a change to the tenant model.

**After the public release (planned).**

- Private vulnerability reporting is enabled on the public repository, with CodeQL and the OpenSSF Scorecard in CI.
- The project earns the OpenSSF Best Practices badge, passing first, then silver.
- A bug bounty program opens once Davy has paying customers.

**EU Cyber Resilience Act.** Selling Davy under a commercial license makes the binary a product with digital elements under the CRA. The duty to report an actively exploited vulnerability to ENISA applies from 11 September 2026. The full duties, among them an SBOM, vulnerability handling and security updates for the support period, apply from 11 December 2027. The release pipeline and this program are built to meet them. A lawyer confirms the scope before the first commercial sale.

## Public DSNs and cron monitors

Anyone holding a public project DSN can create SDK cron monitors and change their schedules, including extending them enough to silence missed-run alerts. The monitor list exposes a config change count for investigation. Create a CLI heartbeat to fix its schedule. With `--slug`, anyone with the DSN can ping or fail that heartbeat by guessing the slug. Its down and up notices are operator alerts that skip the SDK digest, so a sender who guessed the slug can make up to six a minute reach the channel. Omit the slug to require the random heartbeat token. `davy monitor edit <id> --no-slug` does that for an existing heartbeat and keeps its token. A DSN holder can also take a slug first by sending a check-in for it, and `davy monitor add --slug` then refuses that slug. Remove the SDK monitor with `davy monitor remove` and pick a slug that is hard to guess, or use the token.

Check-ins, including starts, share six accepted requests per minute per monitor. Starts cannot extend an open run or change a CLI expectation, and a run left open on a monitor that is down ends at its maximum runtime. Resolved incident and completed notification history expires after 30 days; open incidents remain.
