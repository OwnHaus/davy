//! Comparing cohorts: 2 to 6 values of one dimension side by side over one
//! window, with their errors, sessions, users and spans. This module holds
//! the question as a caller asks it, checked. See "Comparing cohorts" in
//! docs/design.md.

pub mod bins;
pub mod cli;
pub mod errors;
pub mod rollup;
pub mod sessions;
pub mod spans;
pub mod sqlite;
pub mod values;
pub mod view;
pub mod window;

pub use window::Window;

use crate::{
    event::{MAX_ENVIRONMENT, MAX_RELEASE},
    logs::store::aggregate::{MAX_PATH_BYTES, MAX_PATH_PARTS, MAX_VALUE_CHARS},
    traces::view::MAX_QUERY,
};
use std::{collections::HashSet, fmt};

/// The fewest cohorts a comparison holds.
pub const MIN_COHORTS: usize = 2;
/// The most cohorts a comparison holds.
pub const MAX_COHORTS: usize = 6;
/// What a span query takes in a field name only escaped, so an attribute
/// path holding one could not be written as `attributes.<path>:"value"`.
/// The rest of tantivy's grammar takes any character there. A backslash
/// escapes the character after it, so one is refused too.
pub const PATH_REFUSED: &[char] = &[
    '+', '^', '`', ':', '{', '}', '"', '\'', '[', ']', '(', ')', '!', '\\', '*', ' ',
];

/// A comparison refused for what its caller asked, such as releases to
/// pick when the project has fewer than two: the caller's mistake and not
/// a fault of the server, so the web UI answers it with `400`.
#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// What the cohorts of a comparison differ by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dimension {
    Release,
    Environment,
    /// Values are project slugs.
    Project,
    Service,
    /// The path of a span attribute, as span stats group by it.
    Attribute(String),
}

impl Dimension {
    /// `release`, `environment`, `project`, `service` or
    /// `attributes.<path>`, the path as span stats take it: at most
    /// [`MAX_PATH_PARTS`] parts and [`MAX_PATH_BYTES`]. A path holds no
    /// character of [`PATH_REFUSED`], so a cohort can be asked of
    /// `search_spans` as `attributes.<path>:"value"`, and no control
    /// character, so a refusal or a table that names the dimension prints
    /// it as given.
    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s {
            "release" => Self::Release,
            "environment" => Self::Environment,
            "project" => Self::Project,
            "service" => Self::Service,
            _ => match s.strip_prefix("attributes.").map(|p| p.replace("\\.", ".")) {
                Some(path) if path.split('.').all(|p| !p.is_empty()) => {
                    let parts = path.split('.').count();
                    if parts > MAX_PATH_PARTS || path.len() > MAX_PATH_BYTES {
                        return Err(format!(
                            "cannot compare by an attribute path of {parts} parts and {} bytes: a path has at most {MAX_PATH_PARTS} parts and {MAX_PATH_BYTES} bytes",
                            path.len()
                        ));
                    }
                    if let Some(c) = path.chars().find(|c| c.is_control()) {
                        return Err(format!(
                            "cannot compare by an attribute path holding {c:?}: a path holds no control character"
                        ));
                    }
                    if let Some(c) = path.chars().find(|c| PATH_REFUSED.contains(c)) {
                        return Err(format!(
                            "cannot compare by an attribute path holding {c:?}: a span query takes none of + ^ ` : {{ }} \" ' [ ] ( ) ! \\ * or a space in a field name"
                        ));
                    }
                    Self::Attribute(path)
                }
                _ => {
                    return Err(format!(
                        "cannot compare by {s:?}: dimension takes release, environment, project, service or attributes.<path>, such as attributes.resource.cloud.region"
                    ));
                }
            },
        })
    }

    /// Refuses a project for the dimension `project`, whose values are the
    /// slugs, and its absence for every other dimension.
    pub fn takes_project(&self, given: bool) -> Result<(), String> {
        match (self, given) {
            (Self::Project, true) => Err(
                "the dimension project takes the projects as values, so leave project out"
                    .to_owned(),
            ),
            (Self::Project, false) | (_, true) => Ok(()),
            (_, false) => Err(format!(
                "project is required for the dimension {self}: give the project's slug, or compare projects with dimension project"
            )),
        }
    }

    /// Whether the cohorts are also counted in errors, sessions and users,
    /// and not by their spans alone.
    pub fn has_sessions(&self) -> bool {
        matches!(self, Self::Release | Self::Environment | Self::Project)
    }

    /// The most characters a value of this dimension has, and what the
    /// refusal calls it. Ingest drops a longer release or environment, and
    /// span stats cut a service or an attribute to [`MAX_VALUE_CHARS`], so
    /// a longer one could match nothing. A slug keeps the cap of every
    /// text a span tool takes, as an unknown one is refused by name.
    fn max_chars(&self) -> (usize, &'static str) {
        match self {
            Self::Release => (MAX_RELEASE, "a release"),
            Self::Environment => (MAX_ENVIRONMENT, "an environment"),
            Self::Project => (MAX_QUERY, "a project's slug"),
            Self::Service => (MAX_VALUE_CHARS, "a service"),
            Self::Attribute(_) => (MAX_VALUE_CHARS, "an attribute value"),
        }
    }
}

impl fmt::Display for Dimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Release => f.write_str("release"),
            Self::Environment => f.write_str("environment"),
            Self::Project => f.write_str("project"),
            Self::Service => f.write_str("service"),
            Self::Attribute(path) => write!(f, "attributes.{path}"),
        }
    }
}

/// The values compared, each one cohort, in the order given: 2 to 6,
/// distinct byte for byte, none empty, none longer than its dimension
/// takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cohorts(Vec<String>);

impl Cohorts {
    pub fn parse(dimension: &Dimension, values: Vec<String>) -> Result<Self, String> {
        if !(MIN_COHORTS..=MAX_COHORTS).contains(&values.len()) {
            return Err(format!(
                "compare_cohorts takes {MIN_COHORTS} to {MAX_COHORTS} values and got {}",
                values.len()
            ));
        }
        let (max, what) = dimension.max_chars();
        let mut seen = HashSet::new();
        for v in &values {
            let chars = v.chars().count();
            if chars == 0 {
                return Err("a value has at least 1 character, and one is empty".to_owned());
            }
            if chars > max {
                return Err(format!(
                    "{what} has at most {max} characters, and this one has {chars}"
                ));
            }
            if !seen.insert(v.as_str()) {
                return Err(format!("the value {v:?} is given twice"));
            }
        }
        Ok(Self(values))
    }

    pub fn values(&self) -> &[String] {
        &self.0
    }
}

/// What a comparison asks, checked: the dimension, the project it reads
/// and the cohorts. The window is apart, as it needs the clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    dimension: Dimension,
    project: Option<String>,
    cohorts: Option<Cohorts>,
}

impl Question {
    /// `project` is a slug, required for every dimension but `project`,
    /// which refuses it. `values` may be left out for `release` only.
    pub fn parse(
        dimension: &str,
        project: Option<String>,
        values: Option<Vec<String>>,
    ) -> Result<Self, String> {
        let dimension = Dimension::parse(dimension)?;
        dimension.takes_project(project.is_some())?;
        let cohorts = match values {
            Some(values) => Some(Cohorts::parse(&dimension, values)?),
            None if dimension == Dimension::Release => None,
            None => {
                return Err(format!(
                    "compare_cohorts takes {MIN_COHORTS} to {MAX_COHORTS} values for the dimension {dimension}: only release may leave them out, and release_health and span_stats list the values to compare"
                ));
            }
        };
        Ok(Self {
            dimension,
            project,
            cohorts,
        })
    }

    pub fn dimension(&self) -> &Dimension {
        &self.dimension
    }

    /// The project's slug, none for the dimension `project`.
    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// The values given, none when the call compares the project's two
    /// newest releases.
    pub fn cohorts(&self) -> Option<&Cohorts> {
        self.cohorts.as_ref()
    }
}

#[cfg(test)]
mod tests;
