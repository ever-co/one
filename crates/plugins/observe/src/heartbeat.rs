//! One's own dead-man switch (spec 037 / H16 decision 33): when `ONE_HEARTBEAT_URL` (or the
//! plugin's `heartbeat_url` setting) is set, the worker calls it every minute while it is healthy
//! (it reaches its database). An external monitor that stops hearing it alerts the operator.
//!
//! - The call is a `GET` within [`TIMEOUT`], through the outbound client allowed that one host.
//! - A failed call is logged (by the host, never the URL, whose path often holds a token) and
//!   not retried: the next minute calls again.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde_json::Value;
use sqlx::PgPool;

/// The job that calls the URL.
pub(crate) const JOB: &str = "observe.heartbeat";
/// How long a call waits.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// What a heartbeat URL must look like: `http` or `https`, a host, no user name or password.
///
/// # Errors
/// What is wrong with it.
pub fn check(url: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(url).map_err(|_| "the heartbeat URL is not a URL".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("the heartbeat URL is http(s) with a host and no credentials".into());
    }
    Ok(parsed)
}

/// The job: one call, when the worker is healthy.
pub(crate) struct Beat {
    pub(crate) pool: PgPool,
    pub(crate) url: url::Url,
    pub(crate) client: reqwest::Client,
}

impl Beat {
    /// The job for `url`, its client allowed that one host.
    ///
    /// # Errors
    /// When the client cannot be built.
    pub(crate) fn new(pool: PgPool, url: url::Url) -> Result<Self, String> {
        let client = ever_one_outbound::builder(&crate::MANIFEST, [url.as_str()])
            .timeout(TIMEOUT)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { pool, url, client })
    }
}

#[async_trait]
impl JobHandler for Beat {
    fn kind(&self) -> &'static str {
        JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let host = self.url.host_str().unwrap_or_default().to_owned();
        // Healthy: the worker reaches its database (it is running this job).
        if let Err(e) = sqlx::query("SELECT 1").execute(&self.pool).await {
            tracing::warn!(error = %e, "observe: no heartbeat, the database is not reachable");
            return JobOutcome::Done;
        }
        match self.client.get(self.url.clone()).send().await {
            Ok(answer) if answer.status().is_success() => {}
            Ok(answer) => {
                tracing::warn!(%host, status = %answer.status(), "observe: the heartbeat URL refused the call");
            }
            Err(e) => {
                tracing::warn!(%host, error = %e.without_url(), "observe: the heartbeat URL could not be called");
            }
        }
        JobOutcome::Done
    }
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn a_heartbeat_url_is_http_with_a_host_and_no_credentials() {
        assert!(check("https://hc.example/ping/abc").is_ok());
        assert!(check("http://127.0.0.1:9/beat").is_ok());
        for bad in [
            "ftp://hc.example/",
            "https://user:pw@hc.example/",
            "nope",
            "file:///tmp/x",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }
}
