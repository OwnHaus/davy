//! A public status page ("A public status page" in `docs/design.md`): the
//! shapes of pages, components, notices and their updates, the parsers that
//! hold their limits, and migration 34. The store, the rollup and the view
//! build on these, and every part stays behind `--unstable-status` until the
//! page is opened.

pub mod atom;
pub mod cache;
pub mod cli;
#[cfg(test)]
mod fixture;
pub mod html;
pub mod job;
pub mod json;
mod model;
pub mod report;
pub mod rollup;
pub mod store;
pub mod view;

pub use model::{Author, ComponentState, Effect, Impact, Kind, NoticeState};

use crate::ledger::Who;

/// Pages per data directory.
pub const MAX_PAGES: i64 = 20;
/// Components per page.
pub const MAX_COMPONENTS: i64 = 100;
/// Published updates per notice. Drafts have their own limits.
pub const MAX_UPDATES: i64 = 50;
/// Published notices kept per page.
pub const MAX_NOTICES: i64 = 1_000;
/// Drafts per page by tokens, the admin token's included, and apart from
/// them the drafts per page by people, so an agent cannot fill a page and
/// block a person's draft.
pub const MAX_DRAFTS: i64 = 20;
/// Components one notice names.
pub const MAX_NOTICE_COMPONENTS: usize = 100;
/// Characters of a page or notice title.
pub const MAX_TITLE: usize = 120;
/// Characters of a component's name and of its group.
pub const MAX_NAME: usize = 60;
/// Characters of a component's description.
pub const MAX_DESCRIPTION: usize = 200;
/// Characters of an update's body.
pub const MAX_BODY: usize = 2_000;
/// Characters of a page slug.
pub const MAX_SLUG: usize = 40;
/// Characters of a status host, the DNS limit.
pub const MAX_HOST: usize = 253;
/// Milliseconds in a UTC day.
pub const DAY_MS: i64 = 86_400_000;
/// How far back a person may date an incident's start or a maintenance
/// window, one day less than the 30 days check rows are kept, so the
/// rows the dated time covers are still there to roll.
pub const MAX_BACK_MS: i64 = 29 * DAY_MS;

/// A page's name in its path, `/status/<slug>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slug(String);

impl Slug {
    /// 1 to [`MAX_SLUG`] characters of `a-z`, `0-9` and `-`, not starting
    /// with `-`. Upper case is refused rather than folded, as the slug a
    /// person typed is the one they will find in the URL.
    pub fn parse(s: &str) -> Result<Self, String> {
        let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if s.is_empty() || s.len() > MAX_SLUG || !s.bytes().all(ok) || s.starts_with('-') {
            return Err(format!(
                "a slug holds 1 to {MAX_SLUG} characters of a-z, 0-9 and -, \
                 and does not start with -"
            ));
        }
        Ok(Self(s.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Trimmed text of 1 to `N` characters with no control character other
/// than a line break and no character [`crate::text::deceptive`] names,
/// so a person reads it in the order of its bytes. Longer text is refused
/// rather than cut, as a cut sentence in public reads as a mistake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text<const N: usize>(String);

impl<const N: usize> Text<N> {
    /// A carriage return before a line break is dropped, as a browser's
    /// form sends one with every line, and a lone one is refused.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim().replace("\r\n", "\n");
        let count = s.chars().count();
        if count == 0 || count > N {
            return Err(format!("the text holds {count} characters, not 1 to {N}"));
        }
        if s.chars().any(|c| c.is_control() && c != '\n') {
            return Err("the text holds a control character".to_owned());
        }
        if let Some(c) = s.chars().find(|c| crate::text::deceptive(*c)) {
            return Err(format!(
                "the text holds U+{:04X}, which reorders text or cannot be seen",
                u32::from(c)
            ));
        }
        Ok(Self(s))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Days since 1970-01-01 UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Day(pub i64);

impl Day {
    /// The day of a time in Unix milliseconds.
    #[must_use]
    pub fn of(ms: i64) -> Self {
        Self(ms.div_euclid(DAY_MS))
    }

    /// Midnight UTC at the start of the day, in Unix milliseconds.
    #[must_use]
    pub fn start(self) -> i64 {
        self.0.saturating_mul(DAY_MS)
    }

    /// Midnight UTC at the end of the day.
    #[must_use]
    pub fn end(self) -> i64 {
        self.0.saturating_add(1).saturating_mul(DAY_MS)
    }

    /// The day as `YYYY-MM-DD`.
    #[must_use]
    pub fn date(self) -> String {
        let ms = self.start();
        crate::time::rfc3339_ms(ms).chars().take(10).collect()
    }
}

/// The host name a page answers on when a request names it, as
/// `status.acme.com`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusHost(String);

impl StatusHost {
    /// A DNS name of 1 to [`MAX_HOST`] characters, lowercased, without a
    /// port or a trailing dot. It refuses an IP address, `localhost` and
    /// every name under it, and every host the web UI guard and `/mcp`
    /// allow (`localhost`, `127.0.0.1`, `::1` and `public_host`, see
    /// `src/ui/mod.rs` and `src/mcp.rs`), so a status host never shadows
    /// the web UI, MCP or `/healthz` for a caller that reaches them.
    pub fn parse(s: &str, public_host: &str) -> Result<Self, String> {
        let host = s.trim().to_ascii_lowercase();
        if host.is_empty() || host.len() > MAX_HOST {
            return Err(format!("a host holds 1 to {MAX_HOST} characters"));
        }
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if bare.parse::<std::net::IpAddr>().is_ok() {
            return Err("a host is a name, not an IP address".to_owned());
        }
        if host.contains(':') {
            return Err("a host has no port".to_owned());
        }
        if host.ends_with('.') {
            return Err("a host has no trailing dot".to_owned());
        }
        // The URL parser reads `127.1` and `0x7f.1` as addresses too.
        if !matches!(url::Host::parse(&host), Ok(url::Host::Domain(_))) {
            return Err("a host is a name, not an IP address".to_owned());
        }
        if !host.split('.').all(label) {
            return Err(
                "each part of a host holds 1 to 63 characters of a-z, 0-9 and -, \
                 and does not start or end with -"
                    .to_owned(),
            );
        }
        if host == "localhost" || host.ends_with(".localhost") {
            return Err("a host is not localhost".to_owned());
        }
        if host == public_host.to_ascii_lowercase() {
            return Err(format!(
                "{host} is the host of the public URL, which serves the web UI and MCP"
            ));
        }
        Ok(Self(host))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One label of a DNS name, ASCII only: a person gives an international
/// name in its `xn--` form.
fn label(l: &str) -> bool {
    let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    (1..=63).contains(&l.len()) && l.bytes().all(ok) && !l.starts_with('-') && !l.ends_with('-')
}

/// A page's feed tag, set once when the page is made, as
/// `status.acme.com,2026-12-01`. Later changes of the host keep every feed
/// id the same.
#[must_use]
pub fn feed_tag(host: &str, now: i64) -> String {
    format!("{host},{}", Day::of(now).date())
}

pub struct Page {
    pub id: i64,
    pub slug: Slug,
    pub title: Text<MAX_TITLE>,
    pub host: Option<StatusHost>,
    pub feed_tag: String,
    /// Bumped by every write that touches the page, in its transaction.
    pub version: i64,
}

pub struct Component {
    pub id: i64,
    pub page: i64,
    pub monitor: i64,
    pub name: Text<MAX_NAME>,
    pub group: Option<Text<MAX_NAME>>,
    pub description: Option<Text<MAX_DESCRIPTION>>,
    pub position: i64,
    pub history_from: Day,
}

pub struct Notice {
    pub id: i64,
    pub page: i64,
    pub kind: Kind,
    pub title: Text<MAX_TITLE>,
    pub impact: Impact,
    pub starts_at: i64,
    pub ends_at: Option<i64>,
    pub published_at: Option<i64>,
    pub components: Vec<(i64, Effect)>,
}

pub struct Update {
    pub id: i64,
    pub notice: i64,
    pub state: NoticeState,
    pub body: Text<MAX_BODY>,
    pub author: Author,
    pub change: Option<Change>,
    pub created_at: i64,
    pub published_at: Option<i64>,
}

/// What an update changes of its notice when it is published.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub impact: Option<Impact>,
    pub components: Option<Vec<(i64, Effect)>>,
    /// A maintenance's new window, start and end in Unix milliseconds.
    pub window: Option<(i64, i64)>,
}

/// The components of a notice of `kind`: 1 to [`MAX_NOTICE_COMPONENTS`],
/// each once, with effects the kind takes. That they belong to the
/// notice's page is the store's to check, as only it knows the page.
pub fn check_components(kind: Kind, components: &[(i64, Effect)]) -> Result<(), String> {
    if components.is_empty() || components.len() > MAX_NOTICE_COMPONENTS {
        return Err(format!(
            "a notice names 1 to {MAX_NOTICE_COMPONENTS} components, not {}",
            components.len()
        ));
    }
    let mut ids: Vec<i64> = components.iter().map(|(id, _)| *id).collect();
    ids.sort_unstable();
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return Err("a notice names each component once".to_owned());
    }
    match components.iter().find(|(_, e)| !kind.allows(*e)) {
        Some((_, e)) => Err(format!(
            "{} cannot have the effect {}",
            kind.a(),
            e.as_str()
        )),
        None => Ok(()),
    }
}

/// A notice's state against its kind.
pub fn check_state(kind: Kind, state: NoticeState) -> Result<(), String> {
    if kind.takes(state) {
        Ok(())
    } else {
        Err(format!("{} cannot be {}", kind.a(), state.as_str()))
    }
}

/// A maintenance window: it ends after it starts.
pub fn check_window(starts_at: i64, ends_at: i64) -> Result<(), String> {
    if ends_at > starts_at {
        Ok(())
    } else {
        Err("a maintenance window ends after it starts".to_owned())
    }
}

impl From<&Who> for Author {
    fn from(who: &Who) -> Self {
        match who {
            Who::Admin => Self::Admin,
            Who::Cli => Self::Cli,
            Who::Person(name) => Self::Person { name: name.clone() },
            Who::Token(name) => Self::Token { name: name.clone() },
        }
    }
}

/// Migration 34 ("Migration 34" in `docs/design.md`). The tables are new
/// and the token columns are added empty, so nothing is rewritten. Pages
/// belong to the server, not a project: removing a project removes its
/// monitors, and the cascades their components and history. Ids use
/// `AUTOINCREMENT`, so a discarded draft's id is never given to another
/// and a preview's digest names one update for good. `monitor_every`
/// starts with the interval each HTTP and heartbeat monitor has now, as
/// no older one is known; an SDK monitor gets none, as a new one does
/// not. `first_check_at` is the oldest check kept, or the last check
/// when none is kept, so the rollup tells a monitor never seen from one
/// whose checks expired. A page's `changed_at` is the last time a write
/// changed what it shows or took away a time it showed, so the `updated`
/// of the page never goes back.
pub const MIGRATION: &str = "CREATE TABLE status_pages(id INTEGER PRIMARY KEY AUTOINCREMENT, slug TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
  host TEXT UNIQUE, feed_tag TEXT NOT NULL, version INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  changed_at INTEGER NOT NULL);
CREATE TABLE status_components(id INTEGER PRIMARY KEY AUTOINCREMENT,
  page_id INTEGER NOT NULL REFERENCES status_pages(id) ON DELETE CASCADE,
  monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  name TEXT NOT NULL, grp TEXT, description TEXT, position INTEGER NOT NULL,
  history_from INTEGER NOT NULL, created_at INTEGER NOT NULL, UNIQUE(page_id, monitor_id));
CREATE INDEX status_components_monitor ON status_components(monitor_id);
CREATE TABLE status_notices(id INTEGER PRIMARY KEY AUTOINCREMENT,
  page_id INTEGER NOT NULL REFERENCES status_pages(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK(kind IN ('incident','maintenance')), title TEXT NOT NULL,
  impact TEXT NOT NULL CHECK(impact IN ('none','minor','major','critical')),
  starts_at INTEGER NOT NULL, ends_at INTEGER, published_at INTEGER, created_at INTEGER NOT NULL);
CREATE INDEX status_notices_page ON status_notices(page_id, published_at);
CREATE TABLE status_notice_components(
  notice_id INTEGER NOT NULL REFERENCES status_notices(id) ON DELETE CASCADE,
  component_id INTEGER NOT NULL REFERENCES status_components(id) ON DELETE CASCADE,
  effect TEXT NOT NULL CHECK(effect IN ('degraded_performance','partial_outage','major_outage','under_maintenance')),
  PRIMARY KEY(notice_id, component_id)) WITHOUT ROWID;
CREATE INDEX status_notice_components_component ON status_notice_components(component_id);
CREATE TABLE status_updates(id INTEGER PRIMARY KEY AUTOINCREMENT,
  notice_id INTEGER NOT NULL REFERENCES status_notices(id) ON DELETE CASCADE,
  state TEXT NOT NULL CHECK(state IN ('investigating','identified','monitoring','resolved','scheduled','in_progress','completed')),
  body TEXT NOT NULL,
  author_kind TEXT NOT NULL CHECK(author_kind IN ('person','cli','admin','token')), author TEXT NOT NULL,
  impact TEXT CHECK(impact IN ('none','minor','major','critical')), starts_at INTEGER, ends_at INTEGER,
  created_at INTEGER NOT NULL, published_at INTEGER);
CREATE INDEX status_updates_notice ON status_updates(notice_id, published_at);
CREATE TABLE status_update_components(
  update_id INTEGER NOT NULL REFERENCES status_updates(id) ON DELETE CASCADE,
  component_id INTEGER NOT NULL REFERENCES status_components(id) ON DELETE CASCADE,
  effect TEXT NOT NULL CHECK(effect IN ('degraded_performance','partial_outage','major_outage','under_maintenance')),
  PRIMARY KEY(update_id, component_id)) WITHOUT ROWID;
CREATE TABLE status_daily(monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  day INTEGER NOT NULL, unseen_ms INTEGER NOT NULL, down_ms INTEGER NOT NULL,
  PRIMARY KEY(monitor_id, day)) WITHOUT ROWID;
CREATE TABLE status_component_daily(
  component_id INTEGER NOT NULL REFERENCES status_components(id) ON DELETE CASCADE,
  day INTEGER NOT NULL, maint_ms INTEGER NOT NULL, maint_down_ms INTEGER NOT NULL,
  PRIMARY KEY(component_id, day)) WITHOUT ROWID;
CREATE TABLE status_reroll(monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  day INTEGER NOT NULL, PRIMARY KEY(monitor_id, day)) WITHOUT ROWID;
CREATE TABLE monitor_every(monitor_id INTEGER NOT NULL REFERENCES monitors(id) ON DELETE CASCADE,
  since INTEGER NOT NULL, every_s INTEGER NOT NULL, PRIMARY KEY(monitor_id, since)) WITHOUT ROWID;
INSERT INTO monitor_every SELECT id, 0, every_s FROM monitors WHERE source<>'sdk';
ALTER TABLE monitors ADD COLUMN first_check_at INTEGER;
UPDATE monitors SET first_check_at=coalesce((SELECT min(at) FROM checks WHERE monitor_id=monitors.id), last_check_at);
ALTER TABLE agent_tokens ADD COLUMN publish_unlocked_at INTEGER CHECK(publish_unlocked_at IS NULL OR level='full');
ALTER TABLE agent_tokens ADD COLUMN publish_unlocked_by TEXT;";
/// Undoes [`MIGRATION`], for tests that run the migrations again.
pub const UNDO: &str = "ALTER TABLE agent_tokens DROP COLUMN publish_unlocked_by; ALTER TABLE monitors DROP COLUMN first_check_at; ALTER TABLE agent_tokens DROP COLUMN publish_unlocked_at; DROP TABLE monitor_every; DROP TABLE status_reroll; DROP TABLE status_component_daily; DROP TABLE status_daily; DROP TABLE status_update_components; DROP TABLE status_updates; DROP TABLE status_notice_components; DROP TABLE status_notices; DROP TABLE status_components; DROP TABLE status_pages;";

#[cfg(test)]
mod tests;
