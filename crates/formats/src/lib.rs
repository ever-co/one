//! Files from elsewhere, read into typed documents with every key accounted for: what a reader
//! maps into its document, or lists as a [`Finding`]. Nothing is dropped silently.
//!
//! Spec 026 / H05 decision 17 created the crate with the Compose reader ([`compose`]); spec H37
//! (import and export) extends it with more formats and the Compose Specification's extensions.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod compose;

/// The file's text (a key, a name, a word it writes) as a refusal or a finding shows it: escaped,
/// at most 64 characters, then `…`. A caller that shows a document's text in its own words shows it
/// so too (the deploy flow's `stack.*` findings). `holds_hidden` says whether a text holds a
/// character `shown` escapes: the deploy flow keeps none of the file's text that does.
pub use ever_one_yaml::{holds_hidden, shown};

use serde::Serialize;

/// Something a reader did not map, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// Where, as a key path (`services.web.healthcheck.start_interval`).
    pub path: String,
    /// What happened to it.
    pub kind: FindingKind,
    /// Why, for a person.
    pub message: String,
}

/// What happened to a key a reader did not map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// The format allows it; nothing here takes it.
    Unsupported,
    /// Read and deliberately left out (a container name, an extension field).
    Ignored,
}

impl Finding {
    /// An unsupported key.
    #[must_use]
    pub fn unsupported(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: FindingKind::Unsupported,
            message: message.into(),
        }
    }

    /// A key deliberately left out.
    #[must_use]
    pub fn ignored(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: FindingKind::Ignored,
            message: message.into(),
        }
    }
}

/// Why a file could not be read at all.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// Not the format's syntax.
    #[error("not readable: {0}")]
    Syntax(String),
    /// The format's syntax, but not its shape.
    #[error("{path}: {message}")]
    Shape {
        /// Where.
        path: String,
        /// What is wrong.
        message: String,
    },
}

impl ReadError {
    pub(crate) fn shape(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Shape {
            path: path.into(),
            message: message.into(),
        }
    }
}
