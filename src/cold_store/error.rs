//! What went wrong with a request to the store. The text names the
//! request's outcome only, never its URL, a header or the key, so it can go
//! to a log, a warning or the doctor's output as it is.

use std::fmt;

/// How a caller treats a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The store did not answer, refused, or failed: try again later.
    Unavailable,
    /// The object is not there.
    NotFound,
    /// The store answered something other than what was asked.
    Bad,
}

#[derive(Debug, Clone)]
pub struct StoreError {
    kind: Kind,
    text: String,
}

impl StoreError {
    pub fn new(kind: Kind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for StoreError {}
