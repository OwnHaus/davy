//! Cold span files in the object store: the uploader of the trace root
//! and the writer's steps 6 and 7, the recovery and the tombstones, all
//! the log tier's code (`src/logs/cold_upload.rs`, `cold_settle.rs`) run
//! with the trace retention lock on the trace root's own store.

use super::super::State;
use crate::{
    logs::store::cold::{
        Kind,
        settle::{settle_link, tombstone_day, tombstones},
        upload::Link,
    },
    retention::Lock,
};
use anyhow::Result;
use jiff::civil::Date;

impl State {
    /// Starts the uploader when the root has a store, for a writer that
    /// takes spans.
    pub(in crate::traces::store) fn start_uploads(&mut self, lock: &Lock) -> Result<()> {
        let Some(remote) = self.cold.remote.clone() else {
            return Ok(());
        };
        self.cold.upload = Some(Link::start(&self.root, remote, lock.clone())?);
        Ok(())
    }

    /// Steps 6 and 7 for each file the uploader checked, under `lock`.
    /// Called on each commit tick; a lock that cannot be had leaves them
    /// for the next.
    pub(in crate::traces::store) fn settle_uploads(&mut self, lock: &Lock) -> Result<()> {
        let crash = self.cold.crash;
        match &mut self.cold.upload {
            Some(link) => settle_link(link, Kind::Spans, lock, crash),
            None => Ok(()),
        }
    }

    /// Starts an upload pass now rather than at the next minute.
    pub(in crate::traces::store) fn nudge(&self) {
        if let Some(link) = &self.cold.upload {
            link.nudge();
        }
    }

    /// Stops the uploader, for a server shutting down.
    pub(in crate::traces::store) fn stop_uploads(&mut self) {
        if let Some(mut link) = self.cold.upload.take() {
            link.stop();
        }
    }

    /// Writes a tombstone for each of `projects` in segment `seq` of
    /// `day`, before their files go, when the root has a store. Called
    /// under the lock.
    pub(in crate::traces::store) fn tombstones(
        &self,
        day: Date,
        seq: u32,
        projects: &[u64],
    ) -> Result<()> {
        if self.cold.remote.is_none() {
            return Ok(());
        }
        tombstones(&self.root, day, seq, projects)
    }

    /// The tombstones of every file of `day`, before the day goes whole.
    pub(in crate::traces::store) fn tombstone_day(&self, day: Date) -> Result<()> {
        if self.cold.remote.is_none() {
            return Ok(());
        }
        tombstone_day(&self.root, Kind::Spans, day)
    }
}

#[cfg(test)]
#[path = "cold_settle_tests.rs"]
mod tests;
