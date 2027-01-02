//! Who may call which MCP tool, and what a person may change in the web
//! UI. [`need`] is the one table of what each tool needs, mirrored in
//! "Agent tokens" in docs/design.md; the MCP server asks it when it lists
//! the tools and before every call, and nothing else decides. [`page_need`]
//! and [`token_need`] are the table of "Roles" for people. See
//! src/tokens.rs for the tokens themselves.

use crate::tokens::Change;
use serde::{Deserialize, Serialize};

/// How far an agent token or a person reaches, lowest first. Each level holds every
/// right of the ones below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// The tools that only read.
    Read,
    /// Changes a person undoes in a click: resolve an issue, stage or
    /// remove a shadow drop rule, send feedback.
    Triage,
    /// Configuration that loses nothing: keep data longer.
    Full,
}

impl Level {
    pub const ALL: [Self; 3] = [Self::Read, Self::Triage, Self::Full];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Triage => "triage",
            Self::Full => "full",
        }
    }

    /// A level by its name, as the CLI and the database write it.
    pub fn parse(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|l| l.as_str() == s)
            .ok_or_else(|| format!("unknown level {s:?}: give read, triage or full"))
    }
}

/// What one call needs: a level, and for a change that deletes data or
/// stops keeping it, the destructive unlock on top. Publishing to a status
/// page needs the publish unlock instead, a separate one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Need {
    pub level: Level,
    pub destructive: bool,
    pub publish: bool,
}

impl Need {
    pub const fn at(level: Level) -> Self {
        Self {
            level,
            destructive: false,
            publish: false,
        }
    }

    /// Words for a refusal: `triage`, `full with destructive changes
    /// unlocked`, `full with publishing unlocked`, or both unlocks.
    pub fn words(self) -> String {
        let level = self.level.as_str();
        match (self.destructive, self.publish) {
            (false, false) => level.to_owned(),
            (true, false) => format!("{level} with destructive changes unlocked"),
            (false, true) => format!("{level} with publishing unlocked"),
            (true, true) => format!("{level} with destructive changes and publishing unlocked"),
        }
    }
}

/// A destructive change needs a full token that a person unlocked. Only
/// a full token can be unlocked, see src/tokens.rs.
pub const DESTRUCTIVE: Need = Need {
    level: Level::Full,
    destructive: true,
    publish: false,
};

/// Publishing to a status page needs a full token that a person unlocked
/// for publishing, apart from the destructive unlock: published text
/// reaches feeds and caches and cannot be taken back.
pub const PUBLISH: Need = Need {
    level: Level::Full,
    destructive: false,
    publish: true,
};

/// The need of every MCP tool, the classification table of docs/design.md.
/// `None` for a name no tool has. `set_retention` needs [`DESTRUCTIVE`]
/// when its change would delete data, which only the stored settings tell,
/// see `mcp::access`.
pub fn need(tool: &str) -> Option<Need> {
    Some(match tool {
        "schema" | "sql" | "search_logs" | "count_logs" | "log_patterns" | "connect_project"
        | "project_status" | "usage" | "drop_rules" | "release_health" | "issue_context"
        | "ledger" | "get_trace" | "search_spans" | "span_stats" | "status_pages" | "monitors"
        | "compare_cohorts" | "rules" | "rule_test" | "metric_names" | "metric_stats" => {
            Need::at(Level::Read)
        }
        "mark_fixed" | "submit_feedback" | "drop_rule_shadow" | "drop_rule_remove"
        | "status_draft" | "status_discard" | "rule_draft" | "rule_remove" => {
            Need::at(Level::Triage)
        }
        "set_retention" => Need::at(Level::Full),
        "drop_rule_live" => DESTRUCTIVE,
        "status_publish" => PUBLISH,
        _ => return None,
    })
}

/// What a person needs for a request to the web UI, the table of "Roles"
/// in docs/design.md. `safe` says the method only reads, and `route` is
/// the pattern the request matched, such as `/ui/api/rules/{id}/state`. A
/// write the table does not name needs `full`, so a new route fails closed.
pub fn page_need(safe: bool, route: &str) -> Need {
    if safe {
        return Need::at(Level::Read);
    }
    match route {
        // A person's own account, and the answer to a route that is not.
        "/ui/api/account/password" | "/ui/api/account/logout-others" | "/ui/api/{*rest}" => {
            Need::at(Level::Read)
        }
        "/ui/api/issues/status" | "/ui/api/status/drafts/{id}/discard" | "/ui/api/tokens" => {
            Need::at(Level::Triage)
        }
        "/ui/api/status/drafts/{id}/publish" => PUBLISH,
        _ => Need::at(Level::Full),
    }
}

/// What a person needs to make `change` to an agent token, on top of the
/// route's [`page_need`]: a level no higher than their own, and `full` to
/// unlock or revoke.
pub fn token_need(change: &Change) -> Need {
    match change {
        Change::Level { level, .. } => Need::at((*level).max(Level::Triage)),
        Change::Lock { .. } | Change::LockPublish { .. } => Need::at(Level::Triage),
        Change::Unlock { .. } => DESTRUCTIVE,
        Change::UnlockPublish { .. } => PUBLISH,
        Change::Revoke { .. } | Change::Used { .. } => Need::at(Level::Full),
    }
}

/// The error of a person's request that `need` does not admit at `level`.
pub fn page_refusal(level: Level, need: Need) -> String {
    format!(
        "This needs {}; you have {}",
        need.level.as_str(),
        level.as_str()
    )
}

/// What a caller holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub level: Level,
    /// A person unlocked destructive changes for this token.
    pub destructive: bool,
    /// A person unlocked publishing to status pages for this token.
    pub publish: bool,
}

impl Grant {
    /// The admin token reaches every level and, as before agent tokens,
    /// no destructive change and no publish: it sits in every agent config
    /// made before them, and an agent's prompt can carry text someone else
    /// wrote.
    pub const ADMIN: Self = Self {
        level: Level::Full,
        destructive: false,
        publish: false,
    };

    /// What a person of `level` holds. A `full` person holds both unlocks
    /// too, as the web UI asks them to confirm such a change.
    pub const fn person(level: Level) -> Self {
        let full = matches!(level, Level::Full);
        Self {
            level,
            destructive: full,
            publish: full,
        }
    }

    pub fn admits(self, need: Need) -> bool {
        self.level >= need.level
            && (self.destructive || !need.destructive)
            && (self.publish || !need.publish)
    }
}

/// Proof that an agent token a person unlocked asked for a destructive
/// change. Only [`Caller::unlocked`] makes one, so a writer job without it
/// is refused. It names the token, as the writer reads the unlock again
/// before it applies the change: a person may lock or revoke the token
/// while the call waits for the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unlocked {
    token: i64,
}

impl Unlocked {
    /// The row of the token in `agent_tokens`.
    pub fn token(self) -> i64 {
        self.token
    }
}

/// Proof that an agent token a person unlocked for publishing asked to
/// publish a status draft. Only [`Caller::publisher`] makes one, and it
/// names the token, as [`Unlocked`] does: the writer reads the unlock
/// again in the transaction that publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Publisher {
    token: i64,
}

impl Publisher {
    /// The row of the token in `agent_tokens`.
    pub fn token(self) -> i64 {
        self.token
    }
}

/// Who called.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    /// The admin token of `DAVY_TOKEN`, `DAVY_TOKEN_FILE` or `DATA/token`.
    Admin,
    /// An agent token, by its row and name.
    Token { id: i64, name: String },
}

impl Actor {
    /// The name a refusal and the ledger give.
    pub fn name(&self) -> &str {
        match self {
            Self::Admin => "admin token",
            Self::Token { name, .. } => name,
        }
    }
}

/// The caller of one `/mcp` request. The token check puts it in the
/// request's extensions, and the tools read it there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub actor: Actor,
    pub grant: Grant,
}

impl Caller {
    pub const fn admin() -> Self {
        Self {
            actor: Actor::Admin,
            grant: Grant::ADMIN,
        }
    }

    /// The proof a destructive job carries, when the caller is an agent
    /// token whose grant reaches one. The admin token never does.
    pub fn unlocked(&self) -> Option<Unlocked> {
        match self.actor {
            Actor::Token { id, .. } if self.grant.admits(DESTRUCTIVE) => {
                Some(Unlocked { token: id })
            }
            _ => None,
        }
    }

    /// The proof a publish job carries, when the caller is an agent token
    /// a person unlocked for publishing. The admin token never does.
    pub fn publisher(&self) -> Option<Publisher> {
        match self.actor {
            Actor::Token { id, .. } if self.grant.admits(PUBLISH) => Some(Publisher { token: id }),
            _ => None,
        }
    }

    /// Words for what the caller holds: `read`, or `full with destructive
    /// changes unlocked`.
    pub fn held(&self) -> String {
        Need {
            level: self.grant.level,
            destructive: self.grant.destructive,
            publish: self.grant.publish,
        }
        .words()
    }

    /// The tool error for a call `need` does not admit. It names the level
    /// the call needs and the one the caller holds, and who can raise it.
    pub fn refusal(&self, tool: &str, need: Need) -> String {
        let held = self.held();
        let who = match (&self.actor, need.publish) {
            (Actor::Admin, false) => {
                "The admin token never makes a destructive change: a person makes it with the CLI or the web UI, or unlocks it for an agent token of level full"
            }
            (Actor::Admin, true) => {
                "The admin token never publishes: a person publishes with the CLI or the web UI, or unlocks publishing for an agent token of level full"
            }
            (Actor::Token { .. }, false) => {
                "A person changes a token's level, and unlocks destructive changes, on the Tokens page of the web UI or with davy token"
            }
            (Actor::Token { .. }, true) => {
                "A person changes a token's level, and unlocks publishing, on the Tokens page of the web UI or with davy token unlock --publish"
            }
        };
        format!(
            "{tool} needs level {}, and {} holds {held}. {who}.",
            need.words(),
            describe(&self.actor)
        )
    }
}

fn describe(actor: &Actor) -> String {
    match actor {
        Actor::Admin => "the admin token".to_owned(),
        Actor::Token { name, .. } => format!("the token {name:?}"),
    }
}

#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;
