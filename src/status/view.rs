//! What the public sees of a page, built from the store and the folds:
//! the state of each component and of the page, 90 day bars with their
//! uptime, and the published notices. Drafts never reach it. The
//! renderers of the page, the JSON and the feed read only this, so a
//! field that is not here cannot leak through a status route.

mod days;
mod notices;

pub use days::{Bar, DAYS, Letter, Parts, letter, uptime};
pub use notices::{FeedEntry, Notice, Said};

use super::{ComponentState, Day, Effect, NoticeState, rollup::Folds, store};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// A page as the public sees it at one time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub page: i64,
    pub slug: String,
    pub title: String,
    pub host: Option<String>,
    pub feed_tag: String,
    /// The page's state: the worst of its components.
    pub state: ComponentState,
    /// When what the page shows last changed, never after the time of the
    /// view.
    pub updated: i64,
    /// The first day of every component's bars.
    pub first: Day,
    pub components: Vec<Shown>,
    /// At most [`notices::SHOWN`] notices: open ones first, then those
    /// closed in the last 14 days, newest first.
    pub notices: Vec<Notice>,
    /// The newest [`notices::FEED`] published updates, newest first.
    pub feed: Vec<FeedEntry>,
}

/// A component as the public sees it. The monitor's name, id, URL and
/// incident reasons are not here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub id: i64,
    pub name: String,
    pub group: Option<String>,
    pub description: Option<String>,
    pub state: ComponentState,
    /// [`DAYS`] bars, oldest first, from the view's `first` day to today.
    pub bars: Vec<Bar>,
    /// Hundredths of a percent over the days shown, `None` when nothing
    /// was seen.
    pub uptime: Option<i64>,
}

/// What the view reads of a component's monitor.
struct Monitor {
    state: String,
    /// It takes check-ins from a DSN, which ships inside browser bundles,
    /// so a stranger could paint it.
    open: bool,
    /// Its project is marked for removal, so its checks stopped.
    removing: bool,
    first_check_at: Option<i64>,
    changed_at: Option<i64>,
}

/// Page `page` as the public sees it at `now`, or `None` when no such
/// page exists.
pub fn view(c: &Connection, page: i64, now: i64) -> Result<Option<View>> {
    view_with(c, page, now, &mut Folds::default())
}

/// [`view`] through `folds`, which the status cache keeps between
/// rebuilds and has fed for this one.
pub fn view_with(c: &Connection, page: i64, now: i64, folds: &mut Folds) -> Result<Option<View>> {
    let Some(p) = store::pages(c)?.into_iter().find(|p| p.id == page) else {
        return Ok(None);
    };
    // Each write that changes what the page shows, or takes away a time
    // it showed, moves `changed_at`, so `updated` never goes back. The
    // times read here are those that pass without a write: a check, a
    // window that begins or ends.
    let (changed, passed): (i64, Option<i64>) = c.query_row(
        "SELECT changed_at, (SELECT max(CASE WHEN ends_at<=?2 THEN ends_at
         WHEN starts_at<=?2 THEN starts_at END) FROM status_notices
         WHERE page_id=?1 AND published_at IS NOT NULL) FROM status_pages WHERE id=?1",
        params![page, now],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let first = Day(Day::of(now).0 - (DAYS - 1));
    let declared = notices::declared(c, page, first, now)?;
    let mut updated = changed.max(passed.unwrap_or(changed));
    let mut components = Vec::new();
    for comp in store::components(c, page)? {
        let m = monitor(c, comp.monitor)?;
        let mine: Vec<_> = declared.iter().filter(|d| d.component == comp.id).collect();
        let bars = if m.open {
            days::nothing(first)
        } else {
            days::bars(c, &comp, first, now, &mine, folds, m.removing)?
        };
        if !(m.open || m.removing) {
            updated = [m.first_check_at, m.changed_at]
                .into_iter()
                .flatten()
                .fold(updated, i64::max);
        }
        components.push(Shown {
            id: comp.id,
            state: state(&m, &mine, now),
            uptime: if m.open { None } else { uptime(&bars) },
            name: comp.name.as_str().to_owned(),
            group: comp.group.map(|g| g.as_str().to_owned()),
            description: comp.description.map(|d| d.as_str().to_owned()),
            bars,
        });
    }
    let shown = notices::shown(c, page, now)?;
    let feed = notices::feed(c, page)?;
    let said = feed.first().map(FeedEntry::at);
    updated = said.into_iter().fold(updated, i64::max).min(now);
    Ok(Some(View {
        page,
        slug: p.slug.as_str().to_owned(),
        title: p.title.as_str().to_owned(),
        host: p.host.map(|h| h.as_str().to_owned()),
        feed_tag: p.feed_tag,
        state: page_state(components.iter().map(|c| c.state)),
        updated,
        first,
        components,
        notices: shown,
        feed,
    }))
}

/// The published notice `id` of page `page` as its own page shows it at
/// `now`, with every published update the store keeps, or `None` when
/// the page has no such published notice. A draft and a notice of another
/// page are both `None`.
pub fn notice(c: &Connection, page: i64, id: i64, now: i64) -> Result<Option<Notice>> {
    notices::one(c, page, id, now)
}

/// What the view reads of monitor `id`.
fn monitor(c: &Connection, id: i64) -> Result<Monitor> {
    let row = c
        .query_row(
            "SELECT state, source='sdk' OR slug IS NOT NULL,
             EXISTS(SELECT 1 FROM removed_projects r WHERE r.id=m.project_id), first_check_at,
             (SELECT max(max(started_at, coalesce(resolved_at, started_at))) FROM incidents
              WHERE monitor_id=m.id)
             FROM monitors m WHERE id=?1",
            [id],
            |r| {
                Ok(Monitor {
                    state: r.get(0)?,
                    open: r.get(1)?,
                    removing: r.get(2)?,
                    first_check_at: r.get(3)?,
                    changed_at: r.get(4)?,
                })
            },
        )
        .optional()?;
    row.ok_or_else(|| anyhow::anyhow!("component's monitor {id} is gone"))
}

/// A component's state at `now`. Its monitor gives it, `no_data` when the
/// monitor cannot be trusted or its project is going. A running
/// maintenance that names it takes the monitor's place, and an open
/// incident that names it makes it at least as bad as its effect.
fn state(m: &Monitor, declared: &[&notices::Declared], now: i64) -> ComponentState {
    use ComponentState as S;
    let measured = match m.state.as_str() {
        _ if m.open || m.removing => S::NoData,
        "up" | "failing" => S::Operational,
        "down" => S::MajorOutage,
        _ => S::NoData,
    };
    let live = |d: &&&notices::Declared| d.from <= now && d.until.is_none_or(|t| t > now);
    let base = if declared
        .iter()
        .filter(live)
        .any(|d| d.effect == Effect::UnderMaintenance)
    {
        S::UnderMaintenance
    } else {
        measured
    };
    declared
        .iter()
        .filter(live)
        .map(|d| from_effect(d.effect))
        .fold(base, worse)
}

fn from_effect(e: Effect) -> ComponentState {
    match e {
        Effect::DegradedPerformance => ComponentState::DegradedPerformance,
        Effect::PartialOutage => ComponentState::PartialOutage,
        Effect::MajorOutage => ComponentState::MajorOutage,
        Effect::UnderMaintenance => ComponentState::UnderMaintenance,
    }
}

/// The rank of a state, worst highest. `no_data` ranks below
/// `operational`, so it counts only when every component has it.
fn rank(s: ComponentState) -> u8 {
    match s {
        ComponentState::NoData => 0,
        ComponentState::Operational => 1,
        ComponentState::UnderMaintenance => 2,
        ComponentState::DegradedPerformance => 3,
        ComponentState::PartialOutage => 4,
        ComponentState::MajorOutage => 5,
    }
}

fn worse(a: ComponentState, b: ComponentState) -> ComponentState {
    if rank(b) > rank(a) { b } else { a }
}

/// The page's state: the worst of its components, `no_data` only when
/// every component has it or there is none.
pub fn page_state(components: impl IntoIterator<Item = ComponentState>) -> ComponentState {
    components.into_iter().fold(ComponentState::NoData, worse)
}

impl ComponentState {
    /// The words a page in this state shows.
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::MajorOutage => "Major outage",
            Self::PartialOutage => "Partial outage",
            Self::DegradedPerformance => "Degraded performance",
            Self::UnderMaintenance => "Under maintenance",
            Self::Operational => "All systems operational",
            Self::NoData => "No data yet",
        }
    }

    /// The `indicator` of a page in this state, as the widely read status
    /// JSON formats name it.
    #[must_use]
    pub fn indicator(self) -> &'static str {
        match self {
            Self::MajorOutage => "critical",
            Self::PartialOutage => "major",
            Self::DegradedPerformance => "minor",
            Self::UnderMaintenance => "maintenance",
            Self::Operational | Self::NoData => "none",
        }
    }
}

impl NoticeState {
    /// The words of the state on a page and in the feed.
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::Investigating => "Investigating",
            Self::Identified => "Identified",
            Self::Monitoring => "Monitoring",
            Self::Resolved => "Resolved",
            Self::Scheduled => "Scheduled",
            Self::InProgress => "In progress",
            Self::Completed => "Completed",
        }
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "view_days_tests.rs"]
mod days_tests;
