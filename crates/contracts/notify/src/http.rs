//! How an HTTP provider's answer maps to [`NotifyError`], the same for every provider (A-H17-2):
//! `429` and `5xx` are transient (honouring `Retry-After`), `401`/`403` unauthorized, `404`/`410`
//! gone, any other `4xx` permanent.

use std::time::Duration;

use crate::NotifyError;

/// The longest `Retry-After` honoured: a provider asking for more is retried by the schedule.
pub const RETRY_AFTER_MAX: Duration = Duration::from_hours(6);

/// `Retry-After` in seconds (an HTTP date is not honoured: the retry schedule applies).
#[must_use]
pub fn retry_after(header: Option<&str>) -> Option<Duration> {
    header
        .and_then(|h| h.trim().parse::<u64>().ok())
        .map(|s| Duration::from_secs(s).min(RETRY_AFTER_MAX))
}

/// Maps a response's status (and `Retry-After`) to success or a [`NotifyError`].
///
/// # Errors
/// The status's [`NotifyError`].
pub fn classify(status: u16, retry_after_header: Option<&str>) -> Result<(), NotifyError> {
    match status {
        200..=299 => Ok(()),
        401 | 403 => Err(NotifyError::Unauthorized),
        404 | 410 => Err(NotifyError::Gone),
        429 | 500..=599 | 408 => Err(NotifyError::Transient {
            reason: format!("the provider answered {status}"),
            retry_after: retry_after(retry_after_header),
        }),
        _ => Err(NotifyError::Permanent(format!(
            "the provider refused it ({status})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{RETRY_AFTER_MAX, classify, retry_after};
    use crate::NotifyError;

    #[test]
    fn statuses_map_to_outcomes() {
        assert_eq!(classify(204, None), Ok(()));
        assert_eq!(classify(401, None), Err(NotifyError::Unauthorized));
        assert_eq!(classify(403, None), Err(NotifyError::Unauthorized));
        assert_eq!(classify(404, None), Err(NotifyError::Gone));
        assert_eq!(classify(410, None), Err(NotifyError::Gone));
        assert_eq!(
            classify(429, Some("7")),
            Err(NotifyError::Transient {
                reason: "the provider answered 429".into(),
                retry_after: Some(Duration::from_secs(7))
            })
        );
        assert!(matches!(
            classify(503, None),
            Err(NotifyError::Transient {
                retry_after: None,
                ..
            })
        ));
        assert!(matches!(
            classify(400, None),
            Err(NotifyError::Permanent(_))
        ));
        assert_eq!(retry_after(Some("999999")), Some(RETRY_AFTER_MAX));
        assert_eq!(retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")), None);
    }
}
