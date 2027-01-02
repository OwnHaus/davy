//! Starting metrics with `--unstable-metrics`, and stopping them: the
//! metric writer, `streams.bin`, the state of OTLP's cumulative streams,
//! and `book.bin`, the series book, each read at the start, removed once
//! the server serves, and saved after the last commit of a clean stop.
//! See "Writer and memory" and "The cap" under "Metrics" in
//! docs/design.md.

use super::{Metrics, otlp};
use crate::{
    http::body::{self, Budget},
    logs::store::{cold::layout::sync_dir, log_days::LogDays},
    metrics::{
        HashKey,
        cap::{self, Book, Caps},
        cumulative::{self, Streams, saved},
        cut_only::CutOnly,
        minutes::Refusals,
        retention::Retention,
        store,
        writer::{self, Clock, MetricWriter, Serving},
    },
    self_report,
    traces::store::floor::Volume,
};
use anyhow::{Context as _, Result};
use std::{
    fs,
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
    thread::JoinHandle,
};

/// What stops metrics once every [`Metrics`] is dropped.
pub struct Stop {
    thread: JoinHandle<bool>,
    book: Arc<Book>,
    state: Arc<otlp::State>,
    root: PathBuf,
    serving: Serving,
    marks: LogDays,
}

impl Metrics {
    /// Starts metrics on the data directory `data`, read on Davy's clock,
    /// with the series caps `caps` in force and `retention` cutting them.
    pub fn start(data: &Path, caps: Caps, retention: Retention) -> Result<(Self, Stop)> {
        let (metrics, stop) = Self::start_full(
            data,
            crate::traces::store::floor::statvfs,
            Arc::new(crate::time::now_ns),
            Some(retention),
        )?;
        metrics.restore(data, caps);
        Ok((metrics, stop))
    }

    /// Puts `caps` in force and, unless `book.bin` gave the book, rebuilds
    /// it from the series documents of yesterday and today, segment by
    /// segment, so a restart keeps yesterday's reserve and today's count.
    /// The rebuild reads series by the day they were stored, so after an
    /// unclean stop a series whose points are stamped an earlier day can
    /// take cap room again: at most one more cap per unclean restart. A
    /// segment that does not read is left out, with a warning: its series
    /// find room again.
    pub fn restore(&self, data: &Path, caps: Caps) {
        self.book.set_caps(caps);
        if !self.book.is_new() {
            return;
        }
        let root = writer::dir(data);
        let today = crate::time::day_of((self.otlp.clock())());
        for day in [today.yesterday().ok(), Some(today)].into_iter().flatten() {
            let errors = store::day_series(&root, day, |project, key| {
                self.book.restore(today, day, project, key);
            });
            for e in errors {
                self_report::warn(
                    "metrics",
                    format_args!("series of {day} not read, the cap gives them room again: {e:#}"),
                );
            }
        }
    }

    /// Starts metrics on `data`, reading the free space with `volume` and
    /// the time with `clock`. The hash keys are new and random, but for
    /// those of a `streams.bin` or a `book.bin` that reads.
    pub fn start_with(data: &Path, volume: Volume, clock: Clock) -> Result<(Self, Stop)> {
        Self::start_full(data, volume, clock, None)
    }

    /// [`Metrics::start_with`], with `retention` when there is one.
    pub fn start_full(
        data: &Path,
        volume: Volume,
        clock: Clock,
        retention: Option<Retention>,
    ) -> Result<(Self, Stop)> {
        let root = writer::dir(data);
        let mut keys = [[0; 32]; 3];
        let mut book = [0; 32];
        for key in keys.iter_mut().chain([&mut book]) {
            getrandom::fill(key).context("hash keys")?;
        }
        let book = load_book(&root, crate::time::day_of(clock()))
            .unwrap_or_else(|| Book::new(HashKey::new(book)));
        let streams = match load(&root, clock()) {
            Some((streams, saved)) => {
                keys[0] = saved.bounds;
                keys[1] = saved.streams;
                streams
            }
            None => Streams::default(),
        };
        let refusals = Refusals::default();
        let marks = retention.as_ref().map(Retention::marks).unwrap_or_default();
        let w = MetricWriter::spawn(
            root.clone(),
            HashKey::new(keys[0]),
            refusals.clone(),
            (volume, Arc::clone(&clock)),
            retention,
        )?;
        let state = Arc::new(otlp::State::new(keys, streams, clock));
        let metrics = Self {
            queue: w.queue,
            refusals,
            budget: Budget::new(body::METRIC_MEMORY),
            taken: Arc::default(),
            otlp: Arc::clone(&state),
            book: Arc::new(book),
            drops: Arc::new(crate::drops::MetricJudge::new(crate::drops::Live::default())),
            #[cfg(test)]
            kept: Arc::new(std::sync::Mutex::new((None, Vec::new()))),
        };
        let stop = Stop {
            thread: w.thread,
            book: Arc::clone(&metrics.book),
            state,
            root,
            serving: w.serving,
            marks,
        };
        Ok((metrics, stop))
    }
}

/// The series book of metrics and the server's series cap, with
/// `--unstable-metrics`, and the marks of what metric retention cut.
pub type SeriesBook = (Option<(Arc<Book>, u32)>, LogDays);

/// What runs of metrics on a server: the writer with
/// `--unstable-metrics`, or retention alone on a server that stored
/// metrics once and runs without it.
#[derive(Default)]
pub struct Running {
    pub stop: Option<Stop>,
    cut_only: Option<CutOnly>,
}

impl Running {
    /// The marks of what metric retention cut, which the usage flush
    /// writes, none when it does not run.
    pub fn marks(&self) -> LogDays {
        match (&self.stop, &self.cut_only) {
            (Some(stop), _) => stop.marks(),
            (None, Some(cut_only)) => cut_only.marks(),
            (None, None) => LogDays::default(),
        }
    }

    /// The series book and the server's series cap `series`, with
    /// `--unstable-metrics`, and the marks of what metric retention cut.
    pub fn book(&self, series: u32) -> SeriesBook {
        let book = self.stop.as_ref().map(|s| (s.book(), series));
        (book, self.marks())
    }

    /// Stops what runs, once every [`Metrics`] is dropped.
    pub fn finish(self) -> Result<()> {
        let stopped = self.stop.map_or(Ok(()), Stop::finish);
        let cut = self.cut_only.map_or(Ok(()), CutOnly::finish);
        stopped.and(cut)
    }
}

/// The flags metrics start by: `--unstable-metrics` (`on`), the series
/// a project may start a day by the server (`series`), and
/// `--metric-retention-days` (`days`), which retention keeps also on a
/// server without `--unstable-metrics`.
#[derive(Clone, Copy, Debug)]
pub struct Flags {
    pub on: bool,
    pub series: u32,
    pub days: crate::retention::Days,
}

/// Starts metrics on the data directory `data` of a server, with its
/// retention `defaults` and `flags`, and the projects' retention read
/// under `lock`: with `--unstable-metrics`, the writer; without,
/// retention alone on a metric directory there is, and when there is
/// none, the projects being removed have no metric to cut, see
/// [`crate::removal::no_metrics_stored`].
pub fn on_serve(
    data: &Path,
    defaults: crate::retention::Defaults,
    lock: crate::retention::MetricLock,
    flags: Flags,
) -> Result<(Option<Metrics>, Running)> {
    on_serve_at(data, defaults, lock, flags, Arc::new(crate::time::now_ns))
}

/// [`on_serve`], retention alone reading the time on `clock`.
fn on_serve_at(
    data: &Path,
    defaults: crate::retention::Defaults,
    lock: crate::retention::MetricLock,
    flags: Flags,
    clock: Clock,
) -> Result<(Option<Metrics>, Running)> {
    let root = writer::dir(data);
    let hot_days = defaults.hot_days.get();
    if !flags.on {
        if !root.is_dir() {
            crate::removal::no_metrics_stored(&crate::store::open(data)?)?;
            return Ok((None, Running::default()));
        }
        // The flag's days, not the default: Defaults.metrics is None here,
        // and a restart without the flag must not cut what it keeps.
        let retention = retention(data, flags.days, hot_days, lock)?;
        let running = Running {
            stop: None,
            cut_only: Some(CutOnly::start(root, retention, clock)?),
        };
        return Ok((None, running));
    }
    let caps = crate::metrics::cap_store::caps(&crate::store::open(data)?, Some(flags.series))?;
    let retention = retention(data, flags.days, hot_days, lock)?;
    let (metrics, stop) = Metrics::start(data, caps, retention)?;
    let running = Running {
        stop: Some(stop),
        cut_only: None,
    };
    Ok((Some(metrics), running))
}

/// The metric retention of `data`, `days` for a project without a
/// setting of its own, kept hot `hot_days`, and the projects' settings,
/// read under `lock`.
fn retention(
    data: &Path,
    days: crate::retention::Days,
    hot_days: Option<u32>,
    lock: crate::retention::MetricLock,
) -> Result<Retention> {
    let lock_dir = crate::metrics::retention::lock_dir(&writer::dir(data));
    fs::create_dir_all(&lock_dir)?;
    let projects = crate::store::open(data)?;
    Retention::new(
        days.get(),
        move || crate::retention::metric_days(&projects),
        lock.with_dir(&lock_dir),
    )
    .with_hot_days(hot_days)
    .with_remotes(&writer::dir(data))
}

impl Stop {
    /// The series book, whose days the usage flush writes, the last time
    /// after the writer stopped.
    pub fn book(&self) -> Arc<Book> {
        Arc::clone(&self.book)
    }

    /// The marks of what metric retention cut, which the usage flush
    /// writes into `metric_days` and `removed_projects.metrics_cut`.
    pub fn marks(&self) -> LogDays {
        self.marks.clone()
    }

    /// The server serves from now: the writer marks the minutes from the
    /// next one, and `streams.bin` and `book.bin` are removed, the
    /// removal made durable, so a kill, or a power loss, never reads them
    /// again. A start that fails before keeps them for the next.
    pub fn serving(&self) {
        self.serving_with(|file| fs::remove_file(file), empty);
    }

    /// [`Stop::serving`], removing each file with `remove`. When
    /// `streams.bin` stays, the streams it gave are forgotten: their next
    /// points are baselines, not increments a later start counts again.
    /// And a file that stays is emptied, with `empty`, so a start after a
    /// kill never reads it again and counts once more what this run
    /// counted, or gives a project its cap again.
    fn serving_with(
        &self,
        remove: impl Fn(&Path) -> io::Result<()>,
        empty: impl Fn(&Path) -> io::Result<()>,
    ) {
        self.serving.since((self.state.clock())());
        let twice = [
            (saved::file(&self.root), "may count its streams twice"),
            (cap::file(&self.root), "may give projects their caps twice"),
        ];
        for (i, (file, twice)) in twice.into_iter().enumerate() {
            let e = match remove(&file) {
                Ok(()) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => e,
            };
            let then = if i == 0 {
                self.state.forget();
                "cumulative streams start over"
            } else {
                "the series book stays"
            };
            let emptied = match empty(&file) {
                Ok(()) => "emptied".to_owned(),
                Err(e) => format!("not emptied either ({e}), a start after a kill {twice}"),
            };
            self_report::warn(
                "metrics",
                format_args!("{} not removed, {then}, {emptied}: {e}", file.display()),
            );
        }
        if let Err(e) = sync_dir(&self.root) {
            self_report::warn(
                "metrics",
                format_args!("a power loss may bring back the saved state a kill would not: {e:#}"),
            );
        }
    }

    /// Waits for the metric writer, which stops once every [`Metrics`] is
    /// dropped and commits every open minute. When that last commit
    /// landed, saves `streams.bin` and `book.bin` for the next start.
    pub fn finish(self) -> Result<()> {
        let clean = self
            .thread
            .join()
            .map_err(|_panic| anyhow::anyhow!("metric writer panicked"))?;
        if !clean {
            return Ok(());
        }
        let streams = write(&saved::file(&self.root), &self.state.save());
        let book = (self.book.save()).map_or(Ok(()), |b| write(&cap::file(&self.root), &b));
        streams.and(book)
    }
}

/// Writes `bytes` to `file` whole or not at all, through a power loss:
/// to a part file, synced, renamed over it, and the directory synced.
fn write(file: &Path, bytes: &[u8]) -> Result<()> {
    let part = file.with_extension("bin.part");
    fs::File::create(&part)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&part, file))
        .with_context(|| format!("saving {}", file.display()))?;
    file.parent().map_or(Ok(()), sync_dir)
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

/// The series book `book.bin` under `root` holds, when it reads whole
/// and is of `today` or the day before. An empty one was read by a run
/// that could not remove it. The file stays until the server serves: see
/// [`Stop::serving`].
fn load_book(root: &Path, today: jiff::civil::Date) -> Option<Book> {
    load_book_within(root, today, cap::MAX_FILE)
}

/// [`load_book`], reading at most `max` bytes: a larger file is ignored.
fn load_book_within(root: &Path, today: jiff::civil::Date, max: u64) -> Option<Book> {
    let file = cap::file(root);
    let bytes = match read_within(&file, max) {
        Ok(bytes) if bytes.is_empty() => return None,
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            self_report::warn("metrics", format_args!("{} not read: {e}", file.display()));
            return None;
        }
    };
    Book::load(&bytes, today)
        .inspect_err(|e| {
            self_report::warn(
                "metrics",
                format_args!(
                    "{} ignored, the series book is rebuilt: {e:#}",
                    file.display()
                ),
            );
        })
        .ok()
}

/// `file` whole when it holds at most `max` bytes, reading no more than
/// one byte past them.
fn read_within(file: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(file)?
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::other(format!("larger than {max} bytes")));
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "start_tests.rs"]
mod tests;
