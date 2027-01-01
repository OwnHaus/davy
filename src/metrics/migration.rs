//! Migration 48 ("Migration 48" under "Metrics" in docs/design.md): the
//! project columns of metrics, `metric_days`, `removed_projects.metrics_cut`,
//! `rule_firings.reading`, and `drop_rules` rebuilt with a `metric` column.
//! It is not gated by `--unstable-metrics`, as no migration is: every new
//! column is `NULL` or has a default, the new table is empty, and the
//! rebuild keeps every rule, its id and `sqlite_sequence`.

/// Migration 48. SQLite cannot change a table's check in place, so
/// `drop_rules` is copied into a new table with the check of four and
/// renamed back, ids and all, with the new table's `sqlite_sequence` row
/// set from the old one's, so a new rule never takes the id of a removed
/// one. No table refers to `drop_rules` and no view or trigger reads it.
pub const MIGRATION: &str = "ALTER TABLE projects ADD COLUMN quota_metrics INTEGER CHECK(quota_metrics >= 0);
ALTER TABLE projects ADD COLUMN spike_metrics INTEGER CHECK(spike_metrics >= 0);
ALTER TABLE projects ADD COLUMN metric_series INTEGER CHECK(metric_series BETWEEN 100 AND 100000);
ALTER TABLE projects ADD COLUMN metric_retention_days INTEGER CHECK(metric_retention_days BETWEEN 1 AND 36500);
CREATE TABLE metric_days(day TEXT NOT NULL, project_id INTEGER NOT NULL REFERENCES projects(id), points INTEGER NOT NULL DEFAULT 0, bytes INTEGER NOT NULL DEFAULT 0, rows INTEGER NOT NULL DEFAULT 0, series INTEGER NOT NULL DEFAULT 0, names INTEGER NOT NULL DEFAULT 0, overflow INTEGER NOT NULL DEFAULT 0, skipped INTEGER NOT NULL DEFAULT 0, baselines INTEGER NOT NULL DEFAULT 0, refused INTEGER NOT NULL DEFAULT 0, filtered INTEGER NOT NULL DEFAULT 0, cut INTEGER NOT NULL DEFAULT 0 CHECK(cut IN (0, 1)), PRIMARY KEY(day, project_id)) WITHOUT ROWID;
ALTER TABLE removed_projects ADD COLUMN metrics_cut INTEGER NOT NULL DEFAULT 0 CHECK(metrics_cut IN (0, 1));
ALTER TABLE rule_firings ADD COLUMN reading REAL;
CREATE TABLE drop_rules_new(id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL REFERENCES projects(id), position INTEGER NOT NULL, live INTEGER NOT NULL CHECK(live IN (0,1)), by TEXT NOT NULL CHECK(by IN ('person','agent')), pattern INTEGER, level INTEGER, message TEXT, service TEXT, keep_percent INTEGER NOT NULL CHECK(keep_percent BETWEEN 0 AND 99), any_level INTEGER NOT NULL DEFAULT 0 CHECK(any_level IN (0,1)), created_at INTEGER NOT NULL, changed_at INTEGER NOT NULL, expires_at INTEGER, metric TEXT, CHECK((pattern IS NOT NULL)+(level IS NOT NULL)+(message IS NOT NULL)+(metric IS NOT NULL)=1), CHECK(any_level=0 OR pattern IS NOT NULL));
INSERT INTO drop_rules_new(id, project_id, position, live, by, pattern, level, message, service, keep_percent, any_level, created_at, changed_at, expires_at) SELECT id, project_id, position, live, by, pattern, level, message, service, keep_percent, any_level, created_at, changed_at, expires_at FROM drop_rules;
DELETE FROM sqlite_sequence WHERE name='drop_rules_new';
INSERT INTO sqlite_sequence(name, seq) SELECT 'drop_rules_new', seq FROM sqlite_sequence WHERE name='drop_rules';
DROP TABLE drop_rules;
DELETE FROM sqlite_sequence WHERE name='drop_rules';
ALTER TABLE drop_rules_new RENAME TO drop_rules;
CREATE UNIQUE INDEX drop_rules_match ON drop_rules(project_id, coalesce(pattern,-1), coalesce(level,-1), coalesce(message,''), coalesce(metric,''), coalesce(service,''), keep_percent, any_level);";

/// Undoes [`MIGRATION`], for tests that run the migrations again: rules
/// that name a metric go, the others keep their ids.
pub const UNDO: &str = "CREATE TABLE drop_rules_old(id INTEGER PRIMARY KEY AUTOINCREMENT, project_id INTEGER NOT NULL REFERENCES projects(id), position INTEGER NOT NULL, live INTEGER NOT NULL CHECK(live IN (0,1)), by TEXT NOT NULL CHECK(by IN ('person','agent')), pattern INTEGER, level INTEGER, message TEXT, service TEXT, keep_percent INTEGER NOT NULL CHECK(keep_percent BETWEEN 0 AND 99), any_level INTEGER NOT NULL DEFAULT 0 CHECK(any_level IN (0,1)), created_at INTEGER NOT NULL, changed_at INTEGER NOT NULL, expires_at INTEGER, CHECK((pattern IS NOT NULL)+(level IS NOT NULL)+(message IS NOT NULL)=1), CHECK(any_level=0 OR pattern IS NOT NULL)); INSERT INTO drop_rules_old SELECT id, project_id, position, live, by, pattern, level, message, service, keep_percent, any_level, created_at, changed_at, expires_at FROM drop_rules WHERE metric IS NULL; DELETE FROM sqlite_sequence WHERE name='drop_rules_old'; INSERT INTO sqlite_sequence(name, seq) SELECT 'drop_rules_old', seq FROM sqlite_sequence WHERE name='drop_rules'; DROP TABLE drop_rules; DELETE FROM sqlite_sequence WHERE name='drop_rules'; ALTER TABLE drop_rules_old RENAME TO drop_rules; CREATE UNIQUE INDEX drop_rules_match ON drop_rules(project_id, coalesce(pattern,-1), coalesce(level,-1), coalesce(message,''), coalesce(service,''), keep_percent, any_level); ALTER TABLE rule_firings DROP COLUMN reading; ALTER TABLE removed_projects DROP COLUMN metrics_cut; DROP TABLE metric_days; ALTER TABLE projects DROP COLUMN metric_retention_days; ALTER TABLE projects DROP COLUMN metric_series; ALTER TABLE projects DROP COLUMN spike_metrics; ALTER TABLE projects DROP COLUMN quota_metrics;";

#[cfg(test)]
#[path = "migration_tests.rs"]
mod tests;
