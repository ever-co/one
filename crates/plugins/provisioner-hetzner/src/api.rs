//! The Hetzner Cloud API client of one target: bearer auth, the PS §3.4 error mapping, retries for the
//! retryable errors (PS §3.4: 2 s × 2ⁿ, cap 60 s, 6 attempts, at least the reset header), pagination,
//! and waiting on actions.

use std::time::Duration;

use ever_one_provisioner_api::ProvisionError;
use reqwest::Method;
use serde_json::Value;

/// Retry policy (`provisioner-hetzner.retry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retry {
    /// Attempts per call, the first included.
    pub attempts: u32,
    /// The first backoff.
    pub base_ms: u64,
    /// The largest backoff.
    pub cap_ms: u64,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 6,
            base_ms: 2000,
            cap_ms: 60_000,
        }
    }
}

impl Retry {
    fn backoff(&self, attempt: u32) -> Duration {
        let ms = self
            .base_ms
            .saturating_mul(1_u64 << attempt.min(20))
            .min(self.cap_ms);
        Duration::from_millis(ms)
    }
}

/// One target's API.
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
    token_env: String,
    retry: Retry,
    /// How often actions are polled.
    pub poll: Duration,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("base", &self.base)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

/// The PS §3.4 mapping of a Hetzner error body (`{"error": {"code", "message"}}`) and status.
#[must_use]
pub fn map_error(status: u16, body: &Value, reset: Option<Duration>) -> ProvisionError {
    let code = body["error"]["code"].as_str().unwrap_or_default();
    let message = body["error"]["message"]
        .as_str()
        .unwrap_or("request failed")
        .to_owned();
    match code {
        "not_found" => ProvisionError::NotFound(message),
        "locked" | "conflict" | "server_not_stopped" => {
            ProvisionError::Conflict(format!("{code}: {message}"))
        }
        "resource_limit_exceeded" => ProvisionError::QuotaExceeded { resource: message },
        "resource_unavailable" | "placement_error" => ProvisionError::CapacityUnavailable {
            location: String::new(),
            size: message,
        },
        "rate_limit_exceeded" => ProvisionError::RateLimited {
            retry_after: reset.unwrap_or(Duration::from_secs(1)),
        },
        "unavailable" | "timeout" => ProvisionError::ProviderUnavailable(message),
        "invalid_input" | "uniqueness_error" | "json_error" => {
            ProvisionError::InvalidRequest(format!("{code}: {message}"))
        }
        "unauthorized" | "forbidden" | "token_readonly" => ProvisionError::Unauthorized,
        "protected" => ProvisionError::protected("delete_protection", &message),
        _ => match status {
            404 => ProvisionError::NotFound(message),
            401 | 403 => ProvisionError::Unauthorized,
            409 | 423 => ProvisionError::Conflict(message),
            429 => ProvisionError::RateLimited {
                retry_after: reset.unwrap_or(Duration::from_secs(1)),
            },
            400 | 412 | 422 => ProvisionError::InvalidRequest(message),
            s if s >= 500 => ProvisionError::ProviderUnavailable(format!("{s}: {message}")),
            _ => ProvisionError::Internal(format!("{status}: {message}")),
        },
    }
}

fn reset_of(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let at: i64 = headers
        .get("ratelimit-reset")?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    Some(Duration::from_secs(
        u64::try_from((at - now).max(1)).unwrap_or(1),
    ))
}

impl Api {
    /// A client for `base` (`https://api.hetzner.cloud/v1`).
    #[must_use]
    pub fn new(
        http: reqwest::Client,
        base: &str,
        token: Option<String>,
        token_env: &str,
        retry: Retry,
        poll: Duration,
    ) -> Self {
        Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
            token,
            token_env: token_env.to_owned(),
            retry,
            poll,
        }
    }

    /// One call, retried on the PS §3.4 retryable errors. `Ok(None)` is a `204`.
    ///
    /// # Errors
    /// The mapped [`ProvisionError`].
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ProvisionError> {
        let Some(token) = self.token.as_deref() else {
            tracing::warn!(
                variable = %self.token_env,
                "provisioner-hetzner: the target has no token (set the variable its config names)"
            );
            return Err(ProvisionError::Unauthorized);
        };
        let mut attempt = 0;
        loop {
            let mut request = self
                .http
                .request(method.clone(), format!("{}{path}", self.base))
                .bearer_auth(token);
            if let Some(body) = body {
                request = request.json(body);
            }
            let outcome = match request.send().await {
                Err(e) => Err(ProvisionError::ProviderUnavailable(format!(
                    "unreachable: {}",
                    e.without_url()
                ))),
                Ok(response) => {
                    let status = response.status().as_u16();
                    let reset = reset_of(response.headers());
                    if status == 204 {
                        Ok(Value::Null)
                    } else {
                        let value = response.json::<Value>().await.unwrap_or(Value::Null);
                        if (200..300).contains(&status) {
                            Ok(value)
                        } else {
                            Err(map_error(status, &value, reset))
                        }
                    }
                }
            };
            match outcome {
                Err(e) if e.retryable() && attempt + 1 < self.retry.attempts => {
                    let mut wait = self.retry.backoff(attempt);
                    if let ProvisionError::RateLimited { retry_after } = &e {
                        // At least the reset, never beyond the cap: a far-future reset is the caller's to wait.
                        wait = wait
                            .max(*retry_after)
                            .min(Duration::from_millis(self.retry.cap_ms));
                    }
                    tracing::debug!(error = %e, attempt, ?wait, path, "provisioner-hetzner: retrying");
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    /// `GET`.
    ///
    /// # Errors
    /// As [`Api::call`].
    pub async fn get(&self, path: &str) -> Result<Value, ProvisionError> {
        self.call(Method::GET, path, None).await
    }

    /// `POST`.
    ///
    /// # Errors
    /// As [`Api::call`].
    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, ProvisionError> {
        self.call(Method::POST, path, Some(body)).await
    }

    /// Every item of a paginated list (`GET /servers?label_selector=…`), following `next_page`.
    ///
    /// # Errors
    /// As [`Api::call`].
    pub async fn list(
        &self,
        path: &str,
        key: &str,
        query: &[(&str, String)],
    ) -> Result<Vec<Value>, ProvisionError> {
        let mut items = Vec::new();
        let mut page = 1_u64;
        loop {
            let mut q: Vec<String> = query
                .iter()
                .map(|(k, v)| format!("{k}={}", urlencode(v)))
                .collect();
            q.push(format!("page={page}"));
            q.push("per_page=50".to_owned());
            let body = self.get(&format!("{path}?{}", q.join("&"))).await?;
            if let Some(list) = body[key].as_array() {
                items.extend(list.iter().cloned());
            }
            match body["meta"]["pagination"]["next_page"].as_u64() {
                Some(next) if next > page => page = next,
                _ => return Ok(items),
            }
        }
    }

    /// Polls `/actions/{id}` until it ends (PS §3.5 `wait`).
    ///
    /// # Errors
    /// [`ProvisionError::Timeout`] past `timeout`; the action's own error when it failed.
    pub async fn wait_action(&self, id: u64, timeout: Duration) -> Result<(), ProvisionError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let body = self.get(&format!("/actions/{id}")).await?;
            match body["action"]["status"].as_str() {
                Some("success") => return Ok(()),
                Some("error") => {
                    let err = &body["action"]["error"];
                    return Err(map_error(500, &serde_json::json!({ "error": err }), None));
                }
                _ => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(ProvisionError::Timeout(format!("action {id}")));
            }
            tokio::time::sleep(self.poll).await;
        }
    }
}

/// Percent-encodes a query value (label selectors carry `/`, `=`, `!`, `,`).
#[must_use]
pub(crate) fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ever_one_provisioner_api::ProvisionError;
    use serde_json::json;

    use super::{map_error, urlencode};

    fn err(status: u16, code: &str) -> ProvisionError {
        map_error(
            status,
            &json!({ "error": { "code": code, "message": "m" } }),
            Some(Duration::from_secs(7)),
        )
    }

    /// PS §3.4: the Hetzner column of the mapping table, row by row.
    #[test]
    fn hetzner_errors_map_to_the_ps_3_4_table() {
        assert!(matches!(err(404, "not_found"), ProvisionError::NotFound(_)));
        for code in ["locked", "conflict", "server_not_stopped"] {
            assert!(
                matches!(err(409, code), ProvisionError::Conflict(_)),
                "{code}"
            );
        }
        assert!(matches!(
            err(403, "resource_limit_exceeded"),
            ProvisionError::QuotaExceeded { .. }
        ));
        for code in ["resource_unavailable", "placement_error"] {
            assert!(
                matches!(err(412, code), ProvisionError::CapacityUnavailable { .. }),
                "{code}"
            );
        }
        assert_eq!(
            err(429, "rate_limit_exceeded"),
            ProvisionError::RateLimited {
                retry_after: Duration::from_secs(7)
            }
        );
        for code in ["unavailable", "timeout"] {
            assert!(
                matches!(err(503, code), ProvisionError::ProviderUnavailable(_)),
                "{code}"
            );
        }
        assert!(matches!(
            err(500, "something_else"),
            ProvisionError::ProviderUnavailable(_)
        ));
        for code in ["invalid_input", "uniqueness_error"] {
            assert!(
                matches!(err(400, code), ProvisionError::InvalidRequest(_)),
                "{code}"
            );
        }
        for code in ["unauthorized", "forbidden"] {
            assert_eq!(err(401, code), ProvisionError::Unauthorized, "{code}");
        }
        assert_eq!(
            err(403, "protected").protected_reason(),
            Some("delete_protection")
        );
    }

    #[test]
    fn selectors_are_encoded() {
        assert_eq!(
            urlencode("one.ever.co/role=agent-image,a!=b"),
            "one.ever.co%2Frole%3Dagent-image%2Ca%21%3Db"
        );
    }
}
