//! The named values of a status page. Each is stored and shown as the
//! snake case word the widely read status JSON formats use, so a reader
//! written for those understands Davy's values without a table.

/// An enum whose variants each have one stored name, with `as_str` and
/// `parse`.
macro_rules! named {
    ($(#[$m:meta])* $name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant),+];

            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            #[must_use]
            pub fn parse(s: &str) -> Option<Self> {
                match s { $($text => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

named!(
    /// What a notice is about.
    Kind { Incident = "incident", Maintenance = "maintenance" }
);
named!(
    /// A label on an incident. It changes no state, which only effects do.
    Impact { None = "none", Minor = "minor", Major = "major", Critical = "critical" }
);
named!(
    /// What a notice declares about one of its components.
    Effect {
        DegradedPerformance = "degraded_performance",
        PartialOutage = "partial_outage",
        MajorOutage = "major_outage",
        UnderMaintenance = "under_maintenance",
    }
);
named!(
    /// The state an update gives its notice. The first four are an
    /// incident's, the last three a maintenance's.
    NoticeState {
        Investigating = "investigating",
        Identified = "identified",
        Monitoring = "monitoring",
        Resolved = "resolved",
        Scheduled = "scheduled",
        InProgress = "in_progress",
        Completed = "completed",
    }
);
named!(
    /// What the public sees of a component now.
    ComponentState {
        Operational = "operational",
        DegradedPerformance = "degraded_performance",
        PartialOutage = "partial_outage",
        MajorOutage = "major_outage",
        UnderMaintenance = "under_maintenance",
        NoData = "no_data",
    }
);

impl Kind {
    /// Whether a notice of this kind can be in `state`.
    #[must_use]
    pub fn takes(self, state: NoticeState) -> bool {
        use NoticeState as S;
        match self {
            Self::Incident => {
                matches!(
                    state,
                    S::Investigating | S::Identified | S::Monitoring | S::Resolved
                )
            }
            Self::Maintenance => matches!(state, S::Scheduled | S::InProgress | S::Completed),
        }
    }

    /// Whether a notice of this kind can declare `effect`: an incident
    /// the first three, a maintenance only `under_maintenance`.
    #[must_use]
    pub fn allows(self, effect: Effect) -> bool {
        (self == Self::Maintenance) == (effect == Effect::UnderMaintenance)
    }

    /// The kind with its article, for messages.
    #[must_use]
    pub fn a(self) -> &'static str {
        match self {
            Self::Incident => "an incident",
            Self::Maintenance => "a maintenance",
        }
    }
}

impl Impact {
    /// The effect an incident of this impact gives a component named
    /// without one: none and minor degraded performance, major a partial
    /// outage, critical a major outage.
    #[must_use]
    pub fn effect(self) -> Effect {
        match self {
            Self::None | Self::Minor => Effect::DegradedPerformance,
            Self::Major => Effect::PartialOutage,
            Self::Critical => Effect::MajorOutage,
        }
    }
}

impl NoticeState {
    /// The state a maintenance window starts in: by the clock at `now`,
    /// as the view reads it.
    #[must_use]
    pub fn planned(window: (i64, i64), now: i64) -> Self {
        if window.0 > now {
            Self::Scheduled
        } else if window.1 <= now {
            Self::Completed
        } else {
            Self::InProgress
        }
    }
}

/// Who wrote an update. The name is copied at draft time, as a revoked
/// token's row goes after 180 days.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Author {
    /// A person signed in to the web UI, by e-mail.
    Person { name: String },
    /// Whoever ran `davy` on the host.
    Cli,
    /// The admin token, never shown as a person.
    Admin,
    /// An agent token, by name.
    Token { name: String },
}

impl Author {
    /// The stored `author_kind`, as the ledger names actors.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Person { .. } => "person",
            Self::Cli => "cli",
            Self::Admin => "admin",
            Self::Token { .. } => "token",
        }
    }

    /// The stored `author`, also what the page shows.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Person { name } | Self::Token { name } => name,
            Self::Cli => "cli",
            Self::Admin => "admin token",
        }
    }

    /// The author from its stored columns. An unknown kind reads as the
    /// CLI, as the ledger reads one.
    #[must_use]
    pub fn from_row(kind: &str, name: &str) -> Self {
        match kind {
            "person" => Self::Person {
                name: name.to_owned(),
            },
            "token" => Self::Token {
                name: name.to_owned(),
            },
            "admin" => Self::Admin,
            _ => Self::Cli,
        }
    }

    /// Whether the author is a person, at the CLI or in the web UI. A
    /// person may date a start back, discard any draft and push out a
    /// page's oldest notice; a token, the admin token included, may not.
    #[must_use]
    pub fn is_person(&self) -> bool {
        matches!(self, Self::Person { .. } | Self::Cli)
    }
}
