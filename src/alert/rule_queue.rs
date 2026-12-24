//! Where the notices of an event that opened or reopened an issue go once
//! rules decide on it: a rule's notice to its targets, and the built-in
//! notice to every other channel of the scope but one that hears of
//! issues through rules only. See "Never twice" and "Issue notices" in
//! docs/design.md.

use super::{Kind, Notice, store::queue};
use crate::event::Timestamp;
use anyhow::Result;
use rusqlite::Connection;

/// The confirmed channels of one project and of all projects, read once
/// for every rule an event sets off and for its built-in notice, with the
/// channels a rule's notice was stored for.
pub struct Scope {
    project: i64,
    slug: Option<String>,
    /// Each channel with its kind and whether it hears of issues through
    /// rules only.
    channels: Vec<(i64, Kind, bool)>,
    told: Vec<i64>,
}

impl Scope {
    /// The channels of `project`, whose slug is `slug` when the caller has
    /// read it. The caller has checked that the project is not being
    /// removed, see [`crate::removal::accepts`].
    pub fn read(c: &Connection, project: i64, slug: Option<String>) -> Result<Self> {
        let channels = c
            .prepare_cached(
                "SELECT id, kind, issues='rules' FROM channels
                 WHERE (project_id=?1 OR project_id IS NULL) AND confirmed_at IS NOT NULL ORDER BY id",
            )?
            .query_map([project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            project,
            slug,
            channels,
            told: Vec::new(),
        })
    }

    /// Whether any of `targets` is a channel of the scope, so a rule's
    /// notice to them would reach someone.
    #[must_use]
    pub fn reaches(&self, targets: &[i64]) -> bool {
        self.channels.iter().any(|(id, ..)| targets.contains(id))
    }

    /// Queues `notice`, a rule's, for each of `targets` in the scope. A
    /// channel whose rule notices fill their class drops it, and so still
    /// gets the built-in notice. A tracker gets a ticket for the issue of a
    /// firing instead, once per issue, see [`super::tracker::open`].
    pub fn fired(
        &mut self,
        c: &Connection,
        targets: &[i64],
        notice: &Notice,
        at: Timestamp,
    ) -> Result<()> {
        let slug = self.slug(c)?;
        for &(id, kind, _) in &self.channels {
            if !targets.contains(&id) {
                continue;
            }
            let about = (self.project, slug.as_str());
            let queued = if kind.tracker() {
                super::tracker::open(c, id, kind, about, notice, at)?
            } else {
                queue(c, id, kind, Some(about), notice, at)?
            };
            if queued && !self.told.contains(&id) {
                self.told.push(id);
            }
        }
        Ok(())
    }

    /// Queues the bare resolve of `firing`, a rule's, for each PagerDuty
    /// channel of `targets` in the scope: the close of a firing whose issue
    /// is gone, which no other kind can name, still closes the incident it
    /// opened. A full outbox drops it and counts it in `dropped`. Davy
    /// deletes an issue's firings with the issue, so only a store edited by
    /// hand with foreign keys off has such a firing.
    pub fn closed(
        &mut self,
        c: &Connection,
        targets: &[i64],
        firing: i64,
        at: Timestamp,
    ) -> Result<()> {
        let notice = Notice::RuleClosed { firing };
        let slug = self.slug(c)?;
        for &(id, kind, _) in &self.channels {
            if kind == Kind::PagerDuty && targets.contains(&id) {
                queue(c, id, kind, Some((self.project, &slug)), &notice, at)?;
            }
        }
        Ok(())
    }

    /// Queues the built-in `notice` of an issue for every channel of the
    /// scope but those a rule's notice of the same event was stored for,
    /// and those set with `davy channel issues ID rules`.
    pub fn issue(mut self, c: &Connection, notice: &Notice, at: Timestamp) -> Result<()> {
        for (id, kind, rules_only) in std::mem::take(&mut self.channels) {
            if rules_only || self.told.contains(&id) {
                continue;
            }
            let slug = self.slug(c)?;
            queue(c, id, kind, Some((self.project, &slug)), notice, at)?;
        }
        Ok(())
    }

    /// The project's slug, read once.
    fn slug(&mut self, c: &Connection) -> Result<String> {
        if let Some(slug) = &self.slug {
            return Ok(slug.clone());
        }
        let slug: String = c
            .prepare_cached("SELECT slug FROM projects WHERE id=?1")?
            .query_row([self.project], |r| r.get(0))?;
        self.slug = Some(slug.clone());
        Ok(slug)
    }
}
