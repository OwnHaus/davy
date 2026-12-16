//! `event_hourly`, the error events of each project per hour, release,
//! environment and issue, which the errors of a comparison read.
//!
//! `events` is indexed by time only through `(project_id, received_at)`,
//! so counting a release's events over 30 days would read every event row
//! of the window. Triggers on `events` keep the rollup in step with every
//! insert, delete and change of an event, as they keep `issue_days`, so
//! ingest, retention, the removal of a project and any later path that
//! deletes an event count the same. Timings in docs/design.md, "Errors"
//! under "Comparing cohorts".

/// The table, filled from the events stored so far, and its triggers.
///
/// `hour` floors the event's own timestamp, as `issue_hourly` does. A
/// release or environment of none counts as `''`, as the key may not be
/// null, so an empty one counts as none too. `errors` counts the events of
/// level `fatal` or `error`. A row whose `events` reaches 0 is deleted.
/// The rows of an issue are not deleted with it: the key leads with the
/// project, so they could only be found by reading all of the project's,
/// and the triggers leave none once its last event is gone. `issue_id`
/// names no foreign key for the same reason: SQLite would check it on
/// every delete of an issue by reading the whole table, and a row could
/// keep an issue alive. `project_id` keeps its own, as the key leads with
/// it, so deleting a project checks one range. The backfill is one upsert
/// per event in rowid order, so SQLite sorts nothing and builds no
/// temporary B-tree.
///
/// The triggers see plain `INSERT`, `DELETE` and `UPDATE` only. An
/// `INSERT OR REPLACE` into `events` deletes the row it replaces without
/// firing the delete trigger, as `recursive_triggers` is off, and the
/// count would keep the replaced event: a writer of `events` uses plain
/// statements, as `store.rs` and the error sweep do.
pub const MIGRATION: &str = "CREATE TABLE event_hourly(project_id INTEGER NOT NULL REFERENCES projects(id), hour INTEGER NOT NULL, release TEXT NOT NULL, environment TEXT NOT NULL, issue_id INTEGER NOT NULL, events INTEGER NOT NULL, errors INTEGER NOT NULL, PRIMARY KEY(project_id, hour, release, environment, issue_id)) WITHOUT ROWID;
INSERT INTO event_hourly SELECT project_id, timestamp - ((timestamp % 3600000) + 3600000) % 3600000, coalesce(release, ''), coalesce(environment, ''), issue_id, 1, level IN ('fatal', 'error') FROM events WHERE true ORDER BY id ON CONFLICT DO UPDATE SET events=events+1, errors=errors+excluded.errors;
CREATE TRIGGER events_hourly_insert AFTER INSERT ON events BEGIN
INSERT INTO event_hourly VALUES(new.project_id, new.timestamp - ((new.timestamp % 3600000) + 3600000) % 3600000, coalesce(new.release, ''), coalesce(new.environment, ''), new.issue_id, 1, new.level IN ('fatal', 'error')) ON CONFLICT DO UPDATE SET events=events+1, errors=errors+excluded.errors;
END;
CREATE TRIGGER events_hourly_delete AFTER DELETE ON events BEGIN
UPDATE event_hourly SET events=events-1, errors=errors-(old.level IN ('fatal', 'error')) WHERE project_id=old.project_id AND hour=old.timestamp - ((old.timestamp % 3600000) + 3600000) % 3600000 AND release=coalesce(old.release, '') AND environment=coalesce(old.environment, '') AND issue_id=old.issue_id;
DELETE FROM event_hourly WHERE project_id=old.project_id AND hour=old.timestamp - ((old.timestamp % 3600000) + 3600000) % 3600000 AND release=coalesce(old.release, '') AND environment=coalesce(old.environment, '') AND issue_id=old.issue_id AND events<=0;
END;
CREATE TRIGGER events_hourly_update AFTER UPDATE OF project_id, issue_id, timestamp, level, release, environment ON events BEGIN
UPDATE event_hourly SET events=events-1, errors=errors-(old.level IN ('fatal', 'error')) WHERE project_id=old.project_id AND hour=old.timestamp - ((old.timestamp % 3600000) + 3600000) % 3600000 AND release=coalesce(old.release, '') AND environment=coalesce(old.environment, '') AND issue_id=old.issue_id;
DELETE FROM event_hourly WHERE project_id=old.project_id AND hour=old.timestamp - ((old.timestamp % 3600000) + 3600000) % 3600000 AND release=coalesce(old.release, '') AND environment=coalesce(old.environment, '') AND issue_id=old.issue_id AND events<=0;
INSERT INTO event_hourly VALUES(new.project_id, new.timestamp - ((new.timestamp % 3600000) + 3600000) % 3600000, coalesce(new.release, ''), coalesce(new.environment, ''), new.issue_id, 1, new.level IN ('fatal', 'error')) ON CONFLICT DO UPDATE SET events=events+1, errors=errors+excluded.errors;
END;";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "DROP TRIGGER events_hourly_update; DROP TRIGGER events_hourly_delete; DROP TRIGGER events_hourly_insert; DROP TABLE event_hourly;";

#[cfg(test)]
#[path = "rollup_tests.rs"]
mod tests;
