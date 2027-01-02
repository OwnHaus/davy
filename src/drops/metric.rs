//! The metric rules as the HTTP layer runs them on points: compiled with
//! the log rules into one [`Set`] but kept apart, so the log judge never
//! sees them. As for lines, the first live rule that names a point drops
//! it, and each shadow rule counts on its own the points no live rule
//! dropped. A metric rule keeps no share: it drops every point it names.
//! See "Drop rules for metrics" in docs/design.md.

use super::{Live, Match, Set, Stored};
use std::sync::{Arc, Mutex, PoisonError};

/// A metric rule, compiled.
pub(super) struct MetricRule {
    id: i64,
    service: Option<Box<str>>,
    /// The name, or with `prefix` what a name begins with.
    name: Box<str>,
    prefix: bool,
}

impl MetricRule {
    /// The metric rule of `s`, none for a log rule.
    pub(super) fn new(s: &Stored) -> Option<Self> {
        let Match::Metric(m) = &s.spec.matches else {
            return None;
        };
        let (name, prefix) = match m.strip_suffix('*') {
            Some(stem) => (stem, true),
            None => (m.as_str(), false),
        };
        Some(Self {
            id: s.id,
            service: s.spec.service.as_deref().map(Into::into),
            name: name.into(),
            prefix,
        })
    }

    fn matches(&self, name: &str, service: Option<&str>) -> bool {
        if let Some(want) = &self.service
            && service != Some(&**want)
        {
            return false;
        }
        if self.prefix {
            name.starts_with(&*self.name)
        } else {
            name == &*self.name
        }
    }
}

/// The metric rules of one project.
#[derive(Default)]
pub(super) struct MetricRules {
    pub(super) live: Vec<MetricRule>,
    pub(super) shadow: Vec<MetricRule>,
}

/// The HTTP layer's side: the set it last took from the shared [`Live`],
/// which it checks for a newer one once per request.
pub struct MetricJudge {
    live: Live,
    taken: Mutex<(u64, Arc<Set>)>,
}

impl MetricJudge {
    pub fn new(live: Live) -> Self {
        Self {
            live,
            taken: Mutex::new((0, Arc::default())),
        }
    }

    /// The metric rules of `project` in force now, none when it has none.
    pub fn rules(&self, project: i64) -> Option<ProjectMetricRules> {
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(newer) = self.live.newer(taken.0) {
            *taken = newer;
        }
        let set = Arc::clone(&taken.1);
        drop(taken);
        set.metrics
            .contains_key(&project)
            .then_some(ProjectMetricRules { set, project })
    }
}

/// The metric rules of one project, as one request runs them.
pub struct ProjectMetricRules {
    set: Arc<Set>,
    project: i64,
}

impl ProjectMetricRules {
    /// The live rule that drops a point of metric `name` from `service`,
    /// if any; if none, calls `shadow` with each shadow rule that would.
    pub fn judge(
        &self,
        name: &str,
        service: Option<&str>,
        mut shadow: impl FnMut(i64),
    ) -> Option<i64> {
        let rules = self.set.metrics.get(&self.project)?;
        if let Some(rule) = rules.live.iter().find(|r| r.matches(name, service)) {
            return Some(rule.id);
        }
        for rule in rules.shadow.iter().filter(|r| r.matches(name, service)) {
            shadow(rule.id);
        }
        None
    }
}

#[cfg(test)]
#[path = "metric_tests.rs"]
mod tests;
