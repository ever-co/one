//! What a builder reports while it builds (decisions 19, 22): log lines, steps (with cache hits),
//! each pushed digest, and one final [`Outcome`].

use ever_one_image_registry_api::{Digest, Platform};
use serde::{Deserialize, Serialize};

/// Where a log line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    /// A step's standard output.
    Stdout,
    /// A step's standard error.
    Stderr,
    /// The engine's own progress (shown with "debug", decision 22).
    Progress,
}

/// How far a step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    /// It started.
    Started,
    /// It was answered from the cache.
    Cached,
    /// It finished.
    Done,
    /// It failed.
    Failed,
}

/// One image the build produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltImage {
    /// The repository it went to.
    pub repository: String,
    /// The manifest's (or index's) digest.
    pub digest: Digest,
    /// The platforms it holds.
    pub platforms: Vec<Platform>,
    /// The tags written besides the digest.
    pub tags: Vec<String>,
    /// Its SBOM in brief, when the job asked for one (decision 32).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbom: Option<crate::SbomSummary>,
}

/// Why a build failed, for the person and for the retry decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    /// A step of the build failed (the source's fault: fix and push again).
    Build,
    /// The source could not be checked out.
    Checkout,
    /// An image could not be pushed.
    Push,
    /// A build secret's value was found in the image (decision 15).
    SecretLeak,
    /// A limit was exceeded (memory, disk).
    Limits,
    /// The builder itself failed (the platform's fault: asking again may work).
    Builder,
}

/// How a build ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    /// Every image pushed.
    Succeeded {
        /// One per output.
        images: Vec<BuiltImage>,
    },
    /// It failed.
    Failed {
        /// Why, as a kind.
        reason: FailureReason,
        /// Why, in words for a person (never a secret value; a secret is named).
        message: String,
    },
    /// Someone canceled it.
    Canceled,
    /// It ran past its timeout.
    TimedOut,
}

impl Outcome {
    /// Whether it succeeded.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        matches!(self, Self::Succeeded { .. })
    }
}

/// One thing a builder reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BuildEvent {
    /// A log line (already through the redactor on the builder, decision 22).
    Log {
        /// Its stream.
        stream: LogStream,
        /// The line, without its newline.
        line: String,
    },
    /// A step's progress.
    Step {
        /// The step's id within the build.
        id: String,
        /// What it does (`RUN pnpm install`).
        name: String,
        /// Where it is.
        status: StepStatus,
        /// How long it took, once done.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// A digest was pushed (one per platform image, then one for the index).
    Pushed {
        /// The repository.
        repository: String,
        /// The digest.
        digest: Digest,
        /// The platform, for a platform image; none for an index or a single-platform image.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        platform: Option<Platform>,
    },
    /// The build ended; nothing follows.
    Finished {
        /// How.
        outcome: Outcome,
    },
}

/// An event with its place in the build's sequence (1, 2, …; never reused).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sequenced {
    /// Its sequence number.
    pub seq: u64,
    /// The event.
    pub event: BuildEvent,
}

/// The events after a cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPage {
    /// The events, in order.
    pub events: Vec<Sequenced>,
    /// The cursor for the next read (the last `seq` returned, or the one given).
    pub next: u64,
    /// The outcome, once the build has ended (also the last event).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<Outcome>,
}
