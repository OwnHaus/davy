/// Schema changes after the first release, applied in order. `PRAGMA
/// user_version` counts how many ran.
pub(super) const MIGRATIONS: [&str; 48] = [
    "CREATE TABLE releases(project_id INTEGER NOT NULL REFERENCES projects(id), version TEXT NOT NULL, first_seen INTEGER NOT NULL, PRIMARY KEY(project_id, version));
INSERT INTO releases SELECT project_id, release, min(received_at) FROM events WHERE release IS NOT NULL GROUP BY project_id, release;",
    "CREATE TABLE monitors(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id), name TEXT NOT NULL, kind TEXT NOT NULL, url TEXT, expect TEXT, keyword TEXT, heartbeat_token TEXT UNIQUE, every_s INTEGER NOT NULL, timeout_s INTEGER, grace_s INTEGER, state TEXT NOT NULL, last_check_at INTEGER, last_ping_at INTEGER, created_at INTEGER NOT NULL);
CREATE TABLE checks(monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE, at INTEGER NOT NULL, ok INTEGER NOT NULL, status INTEGER, ms INTEGER, reason TEXT);
CREATE INDEX checks_monitor_at ON checks(monitor_id, at);
CREATE TABLE incidents(id INTEGER PRIMARY KEY, monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE, started_at INTEGER NOT NULL, resolved_at INTEGER, reason TEXT NOT NULL);
CREATE INDEX incidents_open ON incidents(monitor_id) WHERE resolved_at IS NULL;",
    "CREATE TABLE channels(id INTEGER PRIMARY KEY, project_id INTEGER REFERENCES projects(id), kind TEXT NOT NULL, url TEXT NOT NULL, secret TEXT, dropped INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL);
CREATE TABLE notifications(id INTEGER PRIMARY KEY, channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE, type TEXT NOT NULL, payload TEXT NOT NULL, created_at INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, next_at INTEGER NOT NULL, sent_at INTEGER, failed_at INTEGER, last_error TEXT);
CREATE INDEX notifications_pending ON notifications(channel_id, id) WHERE sent_at IS NULL AND failed_at IS NULL;",
    "CREATE TABLE feedback(id INTEGER PRIMARY KEY, at INTEGER NOT NULL, client TEXT, tried TEXT NOT NULL, happened TEXT NOT NULL, fix TEXT);
ALTER TABLE channels ADD COLUMN feedback INTEGER NOT NULL DEFAULT 0;",
    "CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, password TEXT, created_at INTEGER NOT NULL);
CREATE TABLE sessions(hash BLOB PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, created_at INTEGER NOT NULL, used_at INTEGER NOT NULL);
CREATE INDEX sessions_user ON sessions(user_id);
CREATE TABLE invites(hash BLOB PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE, expires_at INTEGER NOT NULL);
CREATE INDEX invites_user ON invites(user_id);",
    "CREATE INDEX IF NOT EXISTS issues_project_status ON issues(project_id, status, last_seen DESC);",
    // The issues list. Each index holds every sort key, so a list in any
    // order with any status reads only the index, and two indexes instead of
    // nine keep ingest, which updates last_seen and event_count, cheap.
    // issues_text and issue_tags turn the text, environment and release
    // filters into sets of ids instead of a scan. Timings in docs/design.md,
    // "Load check".
    "DROP INDEX IF EXISTS issues_last_seen;
DROP INDEX IF EXISTS issues_project_status;
CREATE INDEX issues_status_sorts ON issues(status, last_seen, event_count, first_seen);
CREATE INDEX issues_project_sorts ON issues(project_id, status, last_seen, event_count, first_seen);
CREATE VIRTUAL TABLE issues_text USING fts5(title, culprit, content='issues', content_rowid='id', tokenize='trigram');
INSERT INTO issues_text(issues_text) VALUES('rebuild');
CREATE TRIGGER issues_text_insert AFTER INSERT ON issues BEGIN INSERT INTO issues_text(rowid, title, culprit) VALUES (new.id, new.title, new.culprit); END;
CREATE TRIGGER issues_text_update AFTER UPDATE OF title, culprit ON issues BEGIN INSERT INTO issues_text(issues_text, rowid, title, culprit) VALUES ('delete', old.id, old.title, old.culprit); INSERT INTO issues_text(rowid, title, culprit) VALUES (new.id, new.title, new.culprit); END;
CREATE TRIGGER issues_text_delete AFTER DELETE ON issues BEGIN INSERT INTO issues_text(issues_text, rowid, title, culprit) VALUES ('delete', old.id, old.title, old.culprit); END;
CREATE TABLE issue_tags(key TEXT NOT NULL CHECK(key IN ('environment', 'release')), value TEXT NOT NULL, issue_id INTEGER NOT NULL REFERENCES issues(id), PRIMARY KEY(key, value, issue_id)) WITHOUT ROWID;
INSERT OR IGNORE INTO issue_tags SELECT 'environment', environment, issue_id FROM events WHERE environment IS NOT NULL;
INSERT OR IGNORE INTO issue_tags SELECT 'release', release, issue_id FROM events WHERE release IS NOT NULL;
CREATE TRIGGER events_tags AFTER INSERT ON events BEGIN INSERT OR IGNORE INTO issue_tags SELECT 'environment', new.environment, new.issue_id WHERE new.environment IS NOT NULL; INSERT OR IGNORE INTO issue_tags SELECT 'release', new.release, new.issue_id WHERE new.release IS NOT NULL; END;",
    // What the setup page shows that no other table holds.
    "CREATE TABLE firsts(what TEXT PRIMARY KEY, at INTEGER NOT NULL);",
    // Client reports and user feedback from the SDKs, see src/items.
    "CREATE TABLE client_reports(day INTEGER NOT NULL, project_id INTEGER NOT NULL REFERENCES projects(id), reason TEXT NOT NULL, category TEXT NOT NULL, quantity INTEGER NOT NULL, PRIMARY KEY(day, project_id, reason, category)) WITHOUT ROWID;
CREATE TABLE user_feedback(id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id), received_at INTEGER NOT NULL, event_id TEXT, issue_id INTEGER REFERENCES issues(id), message TEXT NOT NULL, name TEXT, email TEXT, url TEXT);
CREATE INDEX user_feedback_project ON user_feedback(project_id, received_at);
CREATE INDEX user_feedback_issue ON user_feedback(issue_id, received_at) WHERE issue_id IS NOT NULL;",
    // Release health. session_seen counts each session once however many
    // updates its SDK sends. release_users.user is a hash of the SDK's user id.
    "CREATE TABLE release_sessions(project_id INTEGER NOT NULL REFERENCES projects(id), hour INTEGER NOT NULL, release TEXT NOT NULL, environment TEXT NOT NULL, started INTEGER NOT NULL, errored INTEGER NOT NULL, crashed INTEGER NOT NULL, abnormal INTEGER NOT NULL, PRIMARY KEY(project_id, hour, release, environment)) WITHOUT ROWID;
CREATE TABLE release_users(day INTEGER NOT NULL, project_id INTEGER NOT NULL REFERENCES projects(id), release TEXT NOT NULL, environment TEXT NOT NULL, user INTEGER NOT NULL, flags INTEGER NOT NULL, PRIMARY KEY(day, project_id, release, environment, user)) WITHOUT ROWID;
CREATE TABLE session_seen(project_id INTEGER NOT NULL, sid BLOB NOT NULL, flags INTEGER NOT NULL, started INTEGER NOT NULL, PRIMARY KEY(project_id, sid)) WITHOUT ROWID;
CREATE INDEX session_seen_started ON session_seen(started);",
    // The issue an issue notice reports, so the issue notices that wait
    // together go out as one digest, see src/alert/digest.rs.
    "ALTER TABLE notifications ADD COLUMN issue TEXT;",
    crate::monitor::checkin_store::MIGRATION,
    // Notices of monitors made by check-ins that a full outbox dropped, kept
    // apart from `dropped` because anyone with a public DSN can raise them.
    "ALTER TABLE channels ADD COLUMN sdk_dropped INTEGER NOT NULL DEFAULT 0;",
    // Retention per project, and what deleting old events needs.
    crate::retention::MIGRATION,
    // Scrubbing settings per project.
    "ALTER TABLE projects ADD COLUMN scrub TEXT NOT NULL DEFAULT '{}';",
    // The oldest and newest timestamp of an issue's events, one lookup each,
    // which the error sweep needs after it deletes. IF NOT EXISTS, because
    // the schema built it at every start before it was a migration.
    "CREATE INDEX IF NOT EXISTS events_issue_timestamp ON events(issue_id, timestamp);",
    // The issues whose last event expired and that user feedback still
    // points at, so the error sweep finds them without reading every issue.
    "CREATE INDEX IF NOT EXISTS issues_emptied ON issues(id) WHERE event_count=0;",
    // Records and bytes accepted per day, project and signal.
    crate::usage::MIGRATION,
    // The payload of each issue's newest event in a table of its own.
    super::latest::MIGRATION,
    // Raw log bytes stored per index day and project, with the pairs
    // retention cut, and SQLite's size once a day, which the disk forecast
    // cannot rebuild later.
    crate::usage::stored::MIGRATION,
    // The secret a Vercel Log Drain signs its requests with, per project.
    crate::vercel::MIGRATION,
    // Which project is Davy's own, where it records its own lines and
    // crashes, so it is never found by a slug a person may have taken.
    crate::self_report::own::MIGRATION,
    // The discard mark of an issue and the events discarded per day, and
    // the log searches the savings view reads, see src/usage/savings.rs.
    crate::usage::savings::MIGRATION,
    // Drop rules for logs and the lines each dropped or would drop per day,
    // see src/drops.rs.
    crate::drops::MIGRATION,
    // Daily quotas and spike protection per project, and the alerts each
    // sent today, see src/quota.rs.
    crate::quota::MIGRATION,
    // Agent tokens for /mcp, each with a level, kept as hashes, see
    // src/tokens.rs.
    crate::tokens::MIGRATION,
    // What agents and people changed, and the calls a token's level
    // refused, see src/ledger.rs.
    crate::ledger::MIGRATION,
    // The ledger's indexes by age, by capped group and of the changes that
    // deleted data, so its upkeep costs the same at any size, see
    // src/ledger.rs.
    crate::ledger::CAPS,
    // Who signs in through the OpenID Connect provider, and the fixed end
    // of the sessions it opens, see src/accounts/sso.rs.
    crate::accounts::sso::MIGRATION,
    // Whether the recipient of an e-mail channel confirmed, and the
    // confirmation mails, see src/alert/confirm.rs.
    crate::alert::confirm::MIGRATION,
    super::new_issues::MIGRATION,
    // The projects being removed or removed, so their DSN is refused,
    // their data deleted and their ids never used again, see
    // src/removal.rs.
    crate::removal::MIGRATION,
    // Trace settings per project, the stored trace days, and the index that
    // finds a trace's day from an error event, see src/traces/mod.rs.
    crate::traces::MIGRATION,
    // Status pages, their components and notices, the daily rollup of the
    // monitors behind them, each monitor's past intervals, and the publish
    // unlock of agent tokens, see src/status/mod.rs.
    crate::status::MIGRATION,
    // What an HTTP monitor sends, its method, headers, body, expected
    // statuses and redirects, see src/monitor/http_store.rs.
    crate::monitor::http_store::MIGRATION,
    // The certificate each HTTP check last got, its expiry warning, on for
    // every HTTP monitor, and the warnings sent, see
    // src/monitor/cert_store.rs.
    crate::monitor::cert_store::MIGRATION,
    // The host, port and TLS of a TCP monitor, see
    // src/monitor/tcp_store.rs.
    crate::monitor::tcp_store::MIGRATION,
    // The name's type, expected values and resolver of a DNS monitor, see
    // src/monitor/dns_store.rs.
    crate::monitor::dns_store::MIGRATION,
    // The domain a monitor names and the RDAP tables of what its registry
    // said, see src/monitor/domain_store.rs.
    crate::monitor::domain_store::MIGRATION,
    // Maintenance windows, the monitors they list and the hold columns of
    // incidents, see src/monitor/maintenance_store.rs.
    crate::monitor::maintenance_store::MIGRATION,
    // The events of each issue per UTC day and release, for the calendar
    // of the issue page, see src/issues/days.rs.
    crate::issues::days::MIGRATION,
    // The events of each project per hour, release, environment and issue,
    // for the errors of a comparison, see src/compare/rollup.rs.
    crate::compare::rollup::MIGRATION,
    // Alert rules, the channels each tells and what each fired, see
    // src/rules/store.rs.
    crate::rules::store::MIGRATION,
    // The issue each tracker channel opened for an issue, and the labels or
    // team of each such channel, see src/alert/tracker.rs.
    crate::alert::tracker::MIGRATION,
    // The round of each issue and tracker channel, which a forgotten
    // ticket ends, and why its last try failed, see src/alert/tracker.rs.
    crate::alert::tracker::ROUNDS,
    // The hash of the provider's session id of each session it opened,
    // for back-channel logout, see src/accounts/sso.rs.
    crate::accounts::sso::SIDS,
    // The roles a provider's sign-in held, for the level of its session,
    // see src/accounts/sso.rs.
    crate::accounts::sso::ROLES,
    // The project columns of metrics, the metric counts of each day, the
    // exact reading of a firing, and drop rules that name a metric, see
    // src/metrics/migration.rs.
    crate::metrics::migration::MIGRATION,
];
