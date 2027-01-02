//! The cap: the series and the metrics a project keeps a UTC day,
//! checked in the HTTP layer against a book of the series and metrics of
//! today and yesterday. A metric is a name with its kind and unit. A new
//! series past the cap folds into the overflow series of its metric; a
//! new metric past [`NAMES`] is refused as `davy_series_cap`. A batch's
//! verdicts are staged and kept only once the queue takes it, see
//! [`Staged`]. See "The cap" under "Metrics" in docs/design.md.

mod inner;
mod saved;

use super::{
    AttrValue, Point, SeriesKey,
    series::{self, HashKey},
};
use crate::usage::Count;
use inner::{Inner, Pending, Prepared};
use jiff::civil::Date;
pub use saved::{MAX_FILE, file};
use std::{
    collections::HashMap,
    fmt,
    hash::{Hash, Hasher},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// The series a project keeps a day unless its `metric_series` or the
/// server's `--metric-series` says otherwise.
pub const DEFAULT_SERIES: u32 = 5_000;
/// The least `metric_series` may be.
pub const MIN_SERIES: u32 = 100;
/// The most `metric_series` may be.
pub const MAX_SERIES: u32 = 100_000;
/// The names a project keeps a day.
pub const NAMES: u32 = 1_000;
/// The bytes the book of every project may hold. Past it new series fold
/// as past the cap, once yesterday's not seen today are evicted.
pub const BOOK_BYTES: usize = 16 << 20;
/// What the cap does with a point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Its series is in today's book, or took room in it now.
    Keep,
    /// Its series is new past the cap, or past the book's bytes: it goes
    /// into the overflow series of its name.
    Fold,
    /// Its metric is new past the metric cap, or finds no room in the
    /// book: refused as `davy_series_cap`.
    Refuse,
}

/// The bit of a value in its key's sketch, from a blake3 keyed with
/// `key`, so a sender cannot pick values that all land on one bit.
fn value_bit(key: &[u8; 32], v: &AttrValue) -> u8 {
    let mut h = Keyed(blake3::Hasher::new_keyed(key));
    v.hash(&mut h);
    u8::try_from(h.finish() % 128).unwrap_or_default()
}

/// A keyed blake3 as a [`Hasher`], to hash a value as its [`Hash`] does.
struct Keyed(blake3::Hasher);

impl Hasher for Keyed {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn finish(&self) -> u64 {
        let mut first = [0; 8];
        first.copy_from_slice(&self.0.finalize().as_bytes()[..8]);
        u64::from_le_bytes(first)
    }
}

/// Why a project's series fold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// It reached its cap of today.
    Cap(u32),
    /// The book of every project is full.
    Full,
}

/// The warning the first fold of a project's day writes to Davy's own
/// project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub project: String,
    pub why: Why,
    pub name: String,
    /// The attribute key of the name with the most values today, as sent:
    /// [`fmt::Display`] hides what a terminal would act on.
    pub key: Option<String>,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { project, name, .. } = self;
        match self.why {
            Why::Cap(cap) => {
                let cap = thousands(u64::from(cap));
                write!(f, "project \"{project}\" reached {cap} series today")?;
            }
            Why::Full => write!(f, "the series book is full, project \"{project}\"")?,
        }
        write!(f, "; new series of {name} fold into its overflow series")?;
        if let Some(key) = &self.key {
            let key = crate::text::printable(key, char::REPLACEMENT_CHARACTER)
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            write!(f, "; its attribute \"{key}\" has the most values")?;
        }
        Ok(())
    }
}

/// `n` with a comma between each three digits.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A series cap as a flag gives it: a whole number from [`MIN_SERIES`]
/// to [`MAX_SERIES`].
pub fn parse_series(s: &str) -> Result<u32, String> {
    s.parse()
        .ok()
        .filter(|n| (MIN_SERIES..=MAX_SERIES).contains(n))
        .ok_or_else(|| {
            format!(
                "expected new series a day from {} to {}, got {s:?}",
                thousands(MIN_SERIES.into()),
                thousands(MAX_SERIES.into())
            )
        })
}

/// What one project's metrics did on one day, until the flusher stores
/// it in `metric_days`: the series and names kept so far, and since the
/// last flush the points folded and refused by the cap, and the points
/// and raw bytes received, the minute rows written, the points skipped
/// and taken as baselines by the cumulative state, and the points live
/// drop rules dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Day {
    pub series: u64,
    pub names: u64,
    pub overflow: u64,
    pub refused: u64,
    pub points: u64,
    pub bytes: u64,
    pub rows: u64,
    pub skipped: u64,
    pub baselines: u64,
    pub filtered: u64,
}

impl Day {
    /// Adds the counts of `other`, and keeps the larger series and names.
    fn add(&mut self, other: &Self) {
        self.series = self.series.max(other.series);
        self.names = self.names.max(other.names);
        self.overflow += other.overflow;
        self.refused += other.refused;
        self.points += other.points;
        self.bytes += other.bytes;
        self.rows += other.rows;
        self.skipped += other.skipped;
        self.baselines += other.baselines;
        self.filtered += other.filtered;
    }
}

/// What a batch of one project met: the points folded and refused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capped {
    pub folded: u64,
    pub refused: u64,
}

/// The caps in force: the server's default and each project's own, and
/// the projects' slugs for the warning.
#[derive(Debug, Clone, Default)]
pub struct Caps {
    pub default: Option<u32>,
    pub projects: HashMap<i64, u32>,
    pub slugs: HashMap<i64, String>,
}

/// The series book of every project. See the module.
pub struct Book {
    key: HashKey,
    /// The key of the sketches' bits, derived from `key`.
    sketch_key: [u8; 32],
    inner: Mutex<Inner>,
    /// What metric drop rules dropped, or would drop, since the last
    /// flush, which the usage flush brings to `drop_daily`.
    drops: Mutex<HashMap<crate::drops::Key, Count>>,
}

/// The verdicts on a batch of one project, taken under the book's lock,
/// which it holds: [`Staged::commit`] keeps the changes, the counts and
/// the warning once the queue took the batch, and a drop undoes them.
pub struct Staged<'a> {
    inner: MutexGuard<'a, Inner>,
    project: i64,
    pending: Pending,
}

impl Staged<'_> {
    /// Keeps what the batch staged, and returns what the cap did to it.
    pub fn commit(mut self) -> Capped {
        let pending = std::mem::take(&mut self.pending);
        self.inner.commit(self.project, pending)
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if !self.pending.settled() {
            self.inner.undo(self.project, &mut self.pending);
        }
    }
}

impl Book {
    /// A book whose series are found by the keyed hash `key`.
    pub fn new(key: HashKey) -> Self {
        Self::with_bytes(key, BOOK_BYTES)
    }

    /// A book bounded at `limit` bytes, for tests.
    pub fn with_bytes(key: HashKey, limit: usize) -> Self {
        Self::of(key, Inner::new(limit))
    }

    fn of(key: HashKey, inner: Inner) -> Self {
        Self {
            sketch_key: blake3::derive_key("davy series book sketch", &key.raw()),
            key,
            inner: Mutex::new(inner),
            drops: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the caps in force.
    pub fn set_caps(&self, caps: Caps) {
        self.lock().caps = caps;
    }

    /// The cap of `project` today.
    pub fn cap(&self, project: i64) -> u32 {
        self.lock().cap(project)
    }

    /// Whether the book never saw a day: a start rebuilds it.
    pub fn is_new(&self) -> bool {
        self.lock().day.is_none()
    }

    /// What a verdict on a point of `key` in `project` needs, worked out
    /// without the lock; no sketch bits when `warned`, as the project's
    /// sketches went with its warning.
    fn prepare(&self, project: i64, key: &SeriesKey, warned: bool) -> Prepared {
        let values = key
            .attrs()
            .as_slice()
            .iter()
            .take(if warned { 0 } else { usize::MAX });
        Prepared {
            ident: key.ident(project, &self.key),
            metric: key.metric().into(),
            bits: values
                .map(|(_, v)| value_bit(&self.sketch_key, v))
                .collect(),
        }
    }

    /// Whether `project` wrote its warning on `day`, so its points need
    /// no sketch bits. Read under the lock apart from the verdicts; a day
    /// that rolls in between only costs the sketch of one batch.
    fn warned(&self, day: Date, project: i64) -> bool {
        let inner = self.lock();
        inner.day == Some(day) && inner.projects.get(&project).is_some_and(|p| p.warned)
    }

    /// Stages the cap of `day` on the points of `project`: a point of a
    /// series past the cap moves into its overflow series, one of a
    /// metric past the metric cap goes. `noisy`, indexes into `points`,
    /// follows. A point that comes as an overflow series is a series like
    /// any other. The book keeps the changes only once the returned
    /// [`Staged`] is committed; until then it holds the book's lock.
    pub fn stage(
        &self,
        day: Date,
        project: i64,
        points: &mut Vec<Point>,
        noisy: &mut Vec<usize>,
    ) -> Staged<'_> {
        let warned = self.warned(day, project);
        let prepared: Vec<_> = (points.iter())
            .map(|p| self.prepare(project, &p.series, warned))
            .collect();
        let mut staged = Staged {
            inner: self.lock(),
            project,
            pending: Pending::default(),
        };
        let Staged { inner, pending, .. } = &mut staged;
        inner.roll(day);
        let verdicts = inner.judge_all(project, points, &prepared, pending);
        let mut kept = Vec::with_capacity(points.len());
        let mut now_noisy = Vec::with_capacity(noisy.len());
        let mut loud = noisy.iter().copied().peekable();
        let points_in = std::mem::take(points).into_iter().enumerate();
        for ((i, mut point), verdict) in points_in.zip(verdicts) {
            let was_loud = loud.next_if_eq(&i).is_some();
            match verdict {
                Verdict::Keep => {}
                Verdict::Fold => {
                    pending.capped.folded += 1;
                    point.series = point.series.overflow();
                }
                Verdict::Refuse => {
                    pending.capped.refused += 1;
                    continue;
                }
            }
            if was_loud {
                now_noisy.push(kept.len());
            }
            kept.push(point);
        }
        *points = kept;
        *noisy = now_noisy;
        staged
    }

    /// [`Book::stage`] committed at once.
    #[cfg(test)]
    pub fn apply(
        &self,
        day: Date,
        project: i64,
        points: &mut Vec<Point>,
        noisy: &mut Vec<usize>,
    ) -> Capped {
        self.stage(day, project, points, noisy).commit()
    }

    /// What the cap does with a point of `series` in `project` on `day`,
    /// taking room for it when it keeps it.
    #[cfg(test)]
    pub fn admit(&self, day: Date, project: i64, series: &SeriesKey) -> Verdict {
        let prep = self.prepare(project, series, false);
        self.admit_prepared(day, project, series, &prep)
    }

    /// [`Book::admit`] with the series' id and check given, so a test can
    /// force a collision.
    #[cfg(test)]
    fn admit_as(&self, day: Date, project: i64, series: &SeriesKey, ident: (u128, u64)) -> Verdict {
        let mut prep = self.prepare(project, series, false);
        prep.ident = ident;
        self.admit_prepared(day, project, series, &prep)
    }

    #[cfg(test)]
    fn admit_prepared(&self, day: Date, project: i64, key: &SeriesKey, prep: &Prepared) -> Verdict {
        let mut staged = Staged {
            inner: self.lock(),
            project,
            pending: Pending::default(),
        };
        let Staged { inner, pending, .. } = &mut staged;
        inner.roll(day);
        let verdict = inner.judge(project, key, prep, pending);
        match verdict {
            Verdict::Keep => {}
            Verdict::Fold => pending.capped.folded += 1,
            Verdict::Refuse => pending.capped.refused += 1,
        }
        staged.commit();
        verdict
    }

    /// Puts back into the book the series of `project` whose canonical
    /// encoding is `encoded`, as a series document of `day` stores it,
    /// as a start does: yesterday's first, then today's, in the order
    /// they were written. An overflow series puts back only its metric:
    /// the store does not tell one that came as such from one the cap
    /// made. A day before yesterday, an encoding that does not read, or
    /// an entry past the book's bytes changes nothing.
    pub fn restore(&self, today: Date, day: Date, project: i64, encoded: &[u8]) {
        let Some((metric, overflow)) = series::metric_of(encoded) else {
            return;
        };
        let ident = (!overflow).then(|| series::ident(project, encoded, &self.key));
        let mut inner = self.lock();
        inner.roll(today);
        if day == today {
            inner.replay(project, metric, ident);
        } else if today.yesterday().is_ok_and(|y| y == day) {
            inner.remember(project, metric, ident);
        }
    }

    /// The warnings of the first folds since the last call.
    pub fn warnings(&self) -> Vec<Warning> {
        std::mem::take(&mut self.lock().warnings)
    }

    /// The counts of each project and day since the last call.
    pub fn take_days(&self) -> Vec<(Date, i64, Day)> {
        let mut days: Vec<_> = (self.lock().days.drain())
            .map(|((day, project), d)| (day, project, d))
            .collect();
        days.sort_unstable_by_key(|(day, project, _)| (*day, *project));
        days
    }

    /// Puts back counts [`Book::take_days`] gave that were not stored,
    /// under those counted since, which hold the later series and names.
    pub fn put_back(&self, days: Vec<(Date, i64, Day)>) {
        let mut inner = self.lock();
        for (day, project, d) in days {
            inner.days.entry((day, project)).or_default().add(&d);
        }
    }

    /// Adds `counts`, of points read, written or dropped rather than of
    /// the cap, to `project` on `day`.
    pub fn count(&self, day: Date, project: i64, counts: &Day) {
        let mut inner = self.lock();
        inner.days.entry((day, project)).or_default().add(counts);
    }

    /// Adds what metric drop rules counted in one request.
    pub fn add_drops(&self, counts: HashMap<crate::drops::Key, Count>) {
        if counts.is_empty() {
            return;
        }
        let mut drops = self.drops.lock().unwrap_or_else(PoisonError::into_inner);
        for (key, n) in counts {
            drops.entry(key).or_default().add(n);
        }
    }

    /// What metric drop rules counted since the last call, in order.
    pub fn take_drops(&self) -> Vec<(crate::drops::Key, Count)> {
        let taken = std::mem::take(&mut *self.drops.lock().unwrap_or_else(PoisonError::into_inner));
        let mut drops: Vec<_> = taken.into_iter().collect();
        drops.sort_unstable_by_key(|(key, _)| *key);
        drops
    }

    /// The series and the metrics `project` keeps today.
    pub fn kept(&self, project: i64) -> (u64, u64) {
        let inner = self.lock();
        inner.projects.get(&project).map_or((0, 0), |p| {
            (p.series.today.len() as u64, p.names.today.len() as u64)
        })
    }

    /// The bytes the book holds.
    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// The bytes the book holds, added up afresh, and its spare bytes
    /// likewise, for the tests to hold against what it counted.
    #[cfg(test)]
    fn recount(&self) -> [(usize, usize); 2] {
        let mut inner = self.lock();
        let kept = (inner.bytes, inner.spare);
        for p in inner.projects.values() {
            assert_eq!(p.sketch_bytes, p.sketch_cost(), "sketch bytes");
        }
        inner.tally();
        [kept, (inner.bytes, inner.spare)]
    }
}

#[cfg(test)]
#[path = "cap_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cap_edge_tests.rs"]
mod edge_tests;
