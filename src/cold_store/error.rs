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
    /// Whether the same request may work at once: a `5xx`, or a
    /// connection that failed.
    again: bool,
    /// The status the store answered, when it answered.
    status: Option<u16>,
}

impl StoreError {
    pub fn new(kind: Kind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            again: false,
            status: None,
        }
    }

    /// The same error, of an answer with the status `status`.
    #[must_use]
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// The status the store answered, `None` when it did not answer.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The same error, marked as one worth trying again at once.
    #[must_use]
    pub fn transient(mut self) -> Self {
        self.again = true;
        self
    }

    /// Whether the request may work if sent again at once.
    pub fn again(&self) -> bool {
        self.again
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
