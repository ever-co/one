//! Background work a plugin contributes: job handlers and schedules.
//!
//! The worker claims due jobs from the queue (`FOR UPDATE SKIP LOCKED`) and routes each to the
//! handler whose [`JobHandler::kind`] matches. A schedule is a recurring job the worker enqueues on
//! an interval — the data-repo reconciler every 15 minutes, a metering roll-up every hour.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;

/// What a handler's run decided.
#[derive(Debug)]
pub enum JobOutcome {
    /// Done; mark the job completed.
    Done,
    /// Failed in a way that may succeed later; release with backoff.
    Retry(String),
    /// Failed permanently; park it for a human.
    Park(String),
}

impl From<OneError> for JobOutcome {
    fn from(error: OneError) -> Self {
        if error.is_retryable() {
            Self::Retry(error.to_string())
        } else {
            Self::Park(error.to_string())
        }
    }
}

/// Runs one kind of job.
#[async_trait]
pub trait JobHandler: Send + Sync {
    /// The job kind this handler runs, namespaced by plugin id (`vcs-github.reconcile`).
    fn kind(&self) -> &'static str;

    /// How many attempts before a retryable failure is parked instead.
    fn max_attempts(&self) -> i32 {
        8
    }

    /// What the queue keeps of a job's payload once it is done; `None` keeps it whole. A handler
    /// whose payload must not outlive the work (a message carrying sign-in links) keeps less.
    fn done_payload(&self, _payload: &serde_json::Value) -> Option<serde_json::Value> {
        None
    }

    /// Runs the job.
    async fn run(&self, payload: serde_json::Value) -> JobOutcome;
}

/// A recurring job.
#[derive(Debug, Clone)]
pub struct Schedule {
    /// The job kind to enqueue.
    pub kind: &'static str,
    /// How often.
    pub every: Duration,
    /// The payload each run gets.
    pub payload: serde_json::Value,
}

/// How late an occurrence of a [`CronSchedule`] may still be enqueued by default: a worker that
/// was down or busy for less than this catches up on the newest occurrence it missed.
pub const CRON_STARTING_DEADLINE: Duration = Duration::from_secs(600);

/// A job enqueued on a cron schedule (spec 040 decision 6), beside the interval [`Schedule`].
///
/// The expression and the time zone follow the schedule contract (`ever-one-schedule-api`: five
/// fields or `@daily` and the other nicknames; an IANA zone, UTC when none). The worker enqueues
/// each occurrence once across every worker (the queue's dedupe key is the occurrence key
/// `cron:<kind>:<RFC 3339 UTC>`), and only while it is at most `starting_deadline` old: after a
/// longer pause, the newest occurrence still within it runs and the older ones are skipped.
///
/// When the payload is a JSON object, each job's payload also carries `occurrence`: the instant
/// it was due (RFC 3339 UTC), so a handler can de-duplicate its own work by it.
#[derive(Debug, Clone)]
pub struct CronSchedule {
    /// The job kind to enqueue.
    pub kind: &'static str,
    /// The cron expression (`30 2 * * *`, `@hourly`).
    pub cron: String,
    /// The IANA time zone it is read in; `None` is UTC.
    pub timezone: Option<String>,
    /// The payload each run gets.
    pub payload: serde_json::Value,
    /// How late an occurrence may still be enqueued ([`CRON_STARTING_DEADLINE`] by default).
    pub starting_deadline: Duration,
}

impl CronSchedule {
    /// `kind` on `cron` in UTC, with `payload` and the default starting deadline.
    #[must_use]
    pub fn new(kind: &'static str, cron: impl Into<String>, payload: serde_json::Value) -> Self {
        Self {
            kind,
            cron: cron.into(),
            timezone: None,
            payload,
            starting_deadline: CRON_STARTING_DEADLINE,
        }
    }

    /// The same schedule read in the IANA zone `timezone`.
    #[must_use]
    pub fn in_zone(mut self, timezone: impl Into<String>) -> Self {
        self.timezone = Some(timezone.into());
        self
    }

    /// The same schedule with another starting deadline.
    #[must_use]
    pub fn starting_deadline(mut self, deadline: Duration) -> Self {
        self.starting_deadline = deadline;
        self
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::OneError;

    use super::JobOutcome;

    #[test]
    fn retryable_errors_retry_and_the_rest_park() {
        assert!(matches!(
            JobOutcome::from(OneError::conflict("locked")),
            JobOutcome::Retry(_)
        ));
        assert!(matches!(
            JobOutcome::from(OneError::invalid("bad payload")),
            JobOutcome::Park(_)
        ));
    }
}
