//! The HTTP request the running code serves (spec 044 / H23 decision 22).
//!
//! The server names each request it serves (`req_…`, answered as `x-request-id`) and the network
//! it came from (an IPv4 /24 or IPv6 /48, never the address), and runs the request's handler
//! within that ([`within`]). Whatever the handler audits records both ([`current`]), so an entry
//! leads to the request's logs, and a reader sees where a change came from without the log
//! keeping anyone's address. Work a handler spawns, jobs and programs run outside any request.

use std::future::Future;

/// One request, as the audit log records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestMeta {
    /// The request's id (`req_` and a lowercase ULID).
    pub id: String,
    /// The caller's network (`203.0.113.0/24`, `2001:db8:1::/48`), when its address is known.
    pub client_net: Option<String>,
}

tokio::task_local! {
    static REQUEST: RequestMeta;
}

/// The request the running code serves, `None` outside one.
#[must_use]
pub fn current() -> Option<RequestMeta> {
    REQUEST.try_with(Clone::clone).ok()
}

/// Runs `run` (a request's handling) as serving `meta`.
pub async fn within<F: Future>(meta: RequestMeta, run: F) -> F::Output {
    REQUEST.scope(meta, run).await
}

#[cfg(test)]
mod tests {
    use super::{RequestMeta, current, within};

    #[tokio::test]
    async fn the_request_is_known_inside_and_not_outside() {
        assert_eq!(current(), None);
        let meta = RequestMeta {
            id: "req_1".into(),
            client_net: Some("203.0.113.0/24".into()),
        };
        let seen = within(meta.clone(), async { current() }).await;
        assert_eq!(seen, Some(meta));
        assert_eq!(current(), None);
    }
}
