//! Starting metrics with `--unstable-metrics`, and stopping them: the
//! metric writer, and `streams.bin`, the state of OTLP's cumulative
//! streams, read at the start, removed once the server serves, and saved
//! after the last commit of a clean stop. See "Writer and memory" under
//! "Metrics" in docs/design.md.

use super::{Metrics, otlp};
use crate::{
    http::body::{self, Budget},
    metrics::{
        HashKey,
        cumulative::{self, Streams, saved},
        minutes::Refusals,
        writer::{self, Clock, MetricWriter, Serving},
    },
    self_report,
    traces::store::floor::Volume,
};
use anyhow::{Context as _, Result};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    thread::JoinHandle,
};

/// What stops metrics once every [`Metrics`] is dropped.
pub struct Stop {
    thread: JoinHandle<bool>,
    state: Arc<otlp::State>,
    root: PathBuf,
    serving: Serving,
}

impl Metrics {
    /// Starts metrics on the data directory `data`, read on Davy's clock.
    pub fn start(data: &Path) -> Result<(Self, Stop)> {
        Self::start_with(
            data,
            crate::traces::store::floor::statvfs,
            Arc::new(crate::time::now_ns),
        )
    }

    /// Starts metrics on `data`, reading the free space with `volume` and
    /// the time with `clock`. The hash keys are new and random, but for
    /// those of a `streams.bin` that reads.
    pub fn start_with(data: &Path, volume: Volume, clock: Clock) -> Result<(Self, Stop)> {
        let root = writer::dir(data);
        let mut keys = [[0; 32]; 3];
        for key in &mut keys {
            getrandom::fill(key).context("hash keys")?;
        }
        let streams = match load(&root, clock()) {
            Some((streams, saved)) => {
                keys[0] = saved.bounds;
                keys[1] = saved.streams;
                streams
            }
            None => Streams::default(),
        };
        let refusals = Refusals::default();
        let w = MetricWriter::start_on(
            root.clone(),
            HashKey::new(keys[0]),
            refusals.clone(),
            volume,
            Arc::clone(&clock),
        )?;
        let state = Arc::new(otlp::State::new(keys, streams, clock));
        let metrics = Self {
            queue: w.queue,
            refusals,
            budget: Budget::new(body::METRIC_MEMORY),
            taken: Arc::default(),
            otlp: Arc::clone(&state),
            #[cfg(test)]
            kept: Arc::new(std::sync::Mutex::new((None, Vec::new()))),
        };
        let stop = Stop {
            thread: w.thread,
            state,
            root,
            serving: w.serving,
        };
        Ok((metrics, stop))
    }
}

impl Stop {
    /// The server serves from now: the writer marks the minutes from the
    /// next one, and `streams.bin` is removed, so a kill never reads it
    /// again. A start that fails before keeps it for the next.
    pub fn serving(&self) {
        self.serving_with(|file| fs::remove_file(file), empty);
    }

    /// [`Stop::serving`], removing `streams.bin` with `remove`. When it
    /// stays, the streams it gave are forgotten: their next points are
    /// baselines, not increments a later start counts again. And it is
    /// emptied, with `empty`, so a start after a kill never reads it
    /// again and counts once more what this run counted.
    fn serving_with(
        &self,
        remove: impl FnOnce(&Path) -> io::Result<()>,
        empty: impl FnOnce(&Path) -> io::Result<()>,
    ) {
        self.serving.since((self.state.clock())());
        let file = saved::file(&self.root);
        match remove(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                self.state.forget();
                let emptied = match empty(&file) {
                    Ok(()) => "emptied".to_owned(),
                    Err(e) => format!(
                        "not emptied either ({e}), a start after a kill may count its streams twice"
                    ),
                };
                self_report::warn(
                    "metrics",
                    format_args!(
                        "{} not removed, cumulative streams start over, {emptied}: {e}",
                        file.display()
                    ),
                );
            }
        }
    }

    /// Waits for the metric writer, which stops once every [`Metrics`] is
    /// dropped and commits every open minute. When that last commit
    /// landed, saves `streams.bin` for the next start.
    pub fn finish(self) -> Result<()> {
        let clean = self
            .thread
            .join()
            .map_err(|_panic| anyhow::anyhow!("metric writer panicked"))?;
        if !clean {
            return Ok(());
        }
        let file = saved::file(&self.root);
        let part = file.with_extension("bin.part");
        fs::write(&part, self.state.save())
            .and_then(|()| fs::rename(&part, &file))
            .with_context(|| format!("saving {}", file.display()))
    }
}

/// Empties `file` in place, as a directory that refuses a removal may
/// still let a file be written.
fn empty(file: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(file)?
        .sync_all()
}

/// The cumulative streams and their keys `streams.bin` under `root`
/// holds, when it reads whole and is fresh. An empty one was read by a
/// run that could not remove it. The file stays until the
/// server serves: see [`Stop::serving`].
fn load(root: &Path, now: i64) -> Option<(Streams, saved::Keys)> {
    let file = saved::file(root);
    let bytes = match fs::read(&file) {
        Ok(bytes) if bytes.is_empty() => return None,
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            self_report::warn("metrics", format_args!("{} not read: {e}", file.display()));
            return None;
        }
    };
    Streams::load(&bytes, cumulative::BUDGET, now)
        .inspect_err(|e| {
            self_report::warn(
                "metrics",
                format_args!(
                    "{} ignored, cumulative streams start over: {e:#}",
                    file.display()
                ),
            );
        })
        .ok()
}

#[cfg(test)]
#[path = "start_tests.rs"]
mod tests;
